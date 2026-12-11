use crate::capture::Frame;
use crate::settings::{EASE_OUT, Tween, refresh_motion};
use crate::text::Text;
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use wgpu::*;
use winit::window::Window;

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    sel: [f32; 4],
    screen: [f32; 2],
    has_sel: f32,
    handle: f32,
    pill: [f32; 4],
    txt: [f32; 4],
    extra: [f32; 4],
    layer: [f32; 4],
    ui: [f32; 4],
    glass: [f32; 4],
    glass_extra: [f32; 4],
    glass2: [f32; 4],
    loupe: [f32; 4],
    loupe_src: [f32; 4],
    loupe_info: [f32; 4],
    theme: [f32; 4],
    fx: [f32; 4],
    fx2: [f32; 4],
    split: [f32; 4],
    ghost: [f32; 4],
    ghost_glass: [f32; 4],
    ghost_glass2: [f32; 4],
    ghost_fx: [f32; 4],
    ghost_r: [f32; 4],
}

const UI_IN_MS: f32 = 190.0;
const UI_OUT_MS: f32 = 140.0;
const UI_RISE: f32 = 7.0;
const UI_SLIDE: f32 = 12.0;
const SWAP_MS: f32 = 180.0;
const LABEL_MOVE_MS: f32 = 160.0;
const LABEL_SHADE_MS: f32 = 150.0;

#[derive(Default)]
struct LabelTransition {
    tween: Option<Tween>,
    drawn: f32,
}

impl LabelTransition {
    fn update(&mut self, target: f32, now: Instant, duration: f32) -> f32 {
        let tween = self.tween.get_or_insert_with(|| Tween::at(target));
        if tween.target_differs(target) {
            tween.retarget(target, now, duration, EASE_OUT);
        }
        self.drawn = tween.value(now, duration, EASE_OUT).clamp(0.0, 1.0);
        self.drawn
    }

    fn pending(&self, now: Instant, duration: f32) -> bool {
        self.tween.is_some_and(|tween| {
            !tween.done(now, duration) || tween.value(now, duration, EASE_OUT).clamp(0.0, 1.0) != self.drawn
        })
    }

    fn shade(&mut self, luminance: f32, now: Instant) -> f32 {
        let threshold = self.tween.map_or(0.5, |tween| if tween.target_differs(1.0) { 0.52 } else { 0.48 });
        self.update(u8::from(luminance >= threshold) as f32, now, LABEL_SHADE_MS)
    }
}

struct UiFade {
    level: Tween,
    ms: f32,
    leaving: bool,
}

impl UiFade {
    fn at(level: f32) -> Self {
        Self { level: Tween::at(level), ms: UI_IN_MS, leaving: false }
    }

    fn transition(level: f32, to: f32, from_ms: f32, duration: f32, now: Instant) -> Self {
        let mut fade = Self::at(level);
        fade.ms = from_ms;
        fade.retarget(to, duration, now);
        fade
    }

    fn retarget(&mut self, to: f32, duration: f32, now: Instant) {
        self.level.retarget(to, now, self.ms, EASE_OUT);
        self.ms = duration;
        self.leaving = to == 0.0;
    }

    fn show(&mut self, shown: bool, now: Instant) {
        if !shown {
            self.level = Tween::at(0.0);
        }
        if !shown || self.leaving {
            self.retarget(1.0, UI_IN_MS, now);
        }
    }

    fn level(&self, now: Instant) -> f32 {
        self.level.value(now, self.ms, EASE_OUT).clamp(0.0, 1.0)
    }

    fn moving(&self, now: Instant) -> bool {
        !self.level.done(now, self.ms)
    }

    fn pending(&self, drawn: f32, now: Instant) -> bool {
        self.moving(now) || self.level(now) != drawn
    }

    fn gone(&self, now: Instant) -> bool {
        self.leaving && !self.moving(now)
    }
}

impl Default for UiFade {
    fn default() -> Self {
        Self::at(0.0)
    }
}

fn screen_rect(o: [f32; 2], p: [f32; 4]) -> [f32; 4] {
    [o[0] + p[0], o[1] + p[1], p[2], p[3]]
}

fn toolbar_fx(level: f32, scale: f32) -> [f32; 4] {
    [level, (1.0 - level) * UI_RISE * scale, 0.0, 0.0]
}

fn panel_side(pill: [f32; 4], pill2: [f32; 4]) -> f32 {
    if pill2[2] <= 0.0 {
        0.0
    } else if pill2[1] > pill[1] {
        1.0
    } else {
        -1.0
    }
}

fn panel_split(origin_y: f32, pill: [f32; 4], pill2: [f32; 4]) -> f32 {
    origin_y + if pill2[1] > pill[1] { (pill[1] + pill[3] + pill2[1]) / 2.0 } else { (pill2[1] + pill2[3] + pill[1]) / 2.0 }
}

struct Ghost {
    origin: [f32; 2],
    pill: [f32; 4],
    pill2: [f32; 4],
    fade: UiFade,
    whole: bool,
    split: f32,
    side: f32,
    slide: f32,
}

#[derive(Default)]
struct ToolbarFx {
    origin: Option<[f32; 2]>,
    pill: [f32; 4],
    pill2: [f32; 4],
    fade: UiFade,
    drawn: f32,
    panel: UiFade,
    panel_drawn: f32,
    panel_slide: f32,
    swap: bool,
    ghost: Option<Ghost>,
    ghost_drawn: f32,
}

impl ToolbarFx {
    fn new() -> Self {
        Self { panel: UiFade::at(1.0), panel_drawn: 1.0, panel_slide: UI_SLIDE, ..Default::default() }
    }

    fn place(&mut self, origin: [f32; 2], pill: [f32; 4], pill2: [f32; 4], drawn: bool, now: Instant) -> bool {
        let mut keep = false;
        self.swap = false;
        match self.origin {
            Some(old) if !self.fade.leaving => {
                let moved = screen_rect(old, self.pill).iter().zip(screen_rect(origin, pill)).any(|(a, b)| (a - b).abs() >= 0.5);
                let (had, has) = (self.pill2[2] > 0.0, pill2[2] > 0.0);
                let transition = if moved {
                    let fade = UiFade::transition(self.fade.level(now), 0.0, UI_IN_MS, UI_OUT_MS, now);
                    self.fade.show(false, now);
                    Some((fade, UiFade::at(1.0), 0.0, 0.0))
                } else if had || has {
                    self.swap = had && has;
                    let g = self.ghost.as_ref().filter(|g| !had && has && !g.whole && g.pill2[2] > 0.0);
                    let seen = g.map_or(0.0, |g| g.fade.level(now));
                    let (from_ms, out_ms, in_ms) = if self.swap { (SWAP_MS, SWAP_MS, SWAP_MS) } else { (UI_IN_MS, UI_OUT_MS, UI_IN_MS) };
                    let fade = UiFade::transition(self.panel.level(now), 0.0, from_ms, out_ms, now);
                    let panel = UiFade::transition(seen, 1.0, from_ms, in_ms, now);
                    let (y, primary, secondary) = if has { (origin[1], pill, pill2) } else { (old[1], self.pill, self.pill2) };
                    Some((fade, panel, panel_side(primary, secondary), panel_split(y, primary, secondary)))
                } else {
                    None
                };
                if let Some((fade, panel, side, split)) = transition {
                    let slide = if self.swap { 0.0 } else { UI_SLIDE };
                    let g = Ghost { origin: old, pill: self.pill, pill2: self.pill2, fade, whole: moved, split, side, slide };
                    self.ghost = drawn.then_some(g);
                    self.panel = panel;
                    self.panel_slide = slide;
                    keep = drawn;
                }
            }
            _ => {
                self.ghost = None;
                self.fade.show(self.origin.is_some(), now);
                self.panel = UiFade::at(1.0);
                self.panel_slide = UI_SLIDE;
            }
        }
        self.origin = Some(origin);
        self.pill = pill;
        self.pill2 = pill2;
        keep
    }

    fn clear(&mut self) {
        *self = Self::new();
    }

    fn frame(&mut self, now: Instant, scale: f32, ui_size: [f32; 2], ghost_size: [f32; 2], d: &mut Uniforms) {
        let level = self.fade.level(now);
        self.drawn = level;
        let panel = self.panel.level(now);
        self.panel_drawn = panel;
        if self.fade.gone(now) {
            self.clear();
        } else if self.ghost.as_ref().is_some_and(|g| g.fade.gone(now)) {
            self.ghost = None;
        }
        let ghost_level = self.ghost.as_ref().map(|g| g.fade.level(now));
        self.ghost_drawn = ghost_level.unwrap_or(0.0);
        d.fx = toolbar_fx(level, scale);
        d.glass_extra = [0.0, 14.0 * scale, self.pill2[3] / 2.0, 0.0];
        if let Some(o) = self.origin.filter(|_| level > 0.002) {
            d.ui = [o[0], o[1], ui_size[0], ui_size[1]];
            d.glass = screen_rect(o, self.pill);
            d.glass_extra[0] = self.pill[3] / 2.0;
            let own = panel_side(self.pill, self.pill2);
            if own != 0.0 {
                d.glass2 = screen_rect(o, self.pill2);
            }
            let same = |g: &&Ghost| !g.whole;
            let (side, split) = if own != 0.0 {
                (own, panel_split(o[1], self.pill, self.pill2))
            } else {
                self.ghost.as_ref().filter(same).map_or((0.0, 0.0), |g| (g.side, g.split))
            };
            d.split = [split, side, 0.0, 0.0];
            let swapping = self.swap && self.ghost.as_ref().is_some_and(|g| !g.whole);
            let slide = if own != 0.0 { (1.0 - panel) * self.panel_slide * scale } else { 0.0 };
            d.fx2 = [panel, slide, if swapping { 1.0 } else { 0.0 }, 0.0];
        }
        if let (Some(g), Some(gl)) = (&self.ghost, ghost_level.filter(|gl| *gl > 0.002)) {
            d.ghost = [g.origin[0], g.origin[1], ghost_size[0], ghost_size[1]];
            if g.whole {
                d.ghost_glass = screen_rect(g.origin, g.pill);
            }
            if g.pill2[2] > 0.0 {
                d.ghost_glass2 = screen_rect(g.origin, g.pill2);
            }
            d.ghost_fx = if g.whole { toolbar_fx(gl, scale) } else { [gl * level, (1.0 - level) * UI_RISE * scale, g.split, g.side] };
            let slide = if g.pill2[2] > 0.0 { (1.0 - gl) * g.slide * scale } else { 0.0 };
            d.ghost_r = [g.pill[3] / 2.0, g.pill2[3] / 2.0, slide, 0.0];
        }
    }
}

#[derive(Clone, Copy)]
pub struct LoupeGpu {
    pub area: [f32; 4],
    pub info: [f32; 4],
    pub src: (f32, f32),
    pub cell: f32,
    pub radius: f32,
}

const LABEL_W: u32 = 256;
const LABEL_H: u32 = 64;

static LOUPE_TEX_GEN: AtomicU64 = AtomicU64::new(0);

pub fn loupe_tex_gen() -> u64 {
    LOUPE_TEX_GEN.load(Ordering::Relaxed)
}

fn make_rgba(device: &Device, w: u32, h: u32) -> Tex {
    make_tex(device, w, h, TextureFormat::Rgba8Unorm)
}

fn blank_rgba(device: &Device) -> Tex {
    make_rgba(device, 1, 1)
}

fn blank_loupe_tex(device: &Device) -> Tex {
    LOUPE_TEX_GEN.fetch_add(1, Ordering::Relaxed);
    blank_rgba(device)
}

const SURFACE_RETRIES: u8 = 3;

struct Tex {
    tex: Texture,
    view: TextureView,
    w: u32,
    h: u32,
}

impl Tex {
    fn write(&self, queue: &Queue, r: [u32; 4], data: &[u8], source_width: u32) {
        let bpp = if self.tex.format() == TextureFormat::R8Unorm { 1 } else { 4 };
        queue.write_texture(
            TexelCopyTextureInfo { texture: &self.tex, mip_level: 0, origin: Origin3d { x: r[0], y: r[1], z: 0 }, aspect: TextureAspect::All },
            data,
            TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(source_width * bpp), rows_per_image: Some(r[3]) },
            Extent3d { width: r[2], height: r[3], depth_or_array_layers: 1 },
        );
    }
}

fn make_tex(device: &Device, w: u32, h: u32, format: TextureFormat) -> Tex {
    let tex = device.create_texture(&TextureDescriptor {
        label: None,
        size: Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    Tex { tex, view, w: w.max(1), h: h.max(1) }
}

fn label_luminance(bgra: &[u8], (width, height): (u32, u32), [x0, y0, x1, y1]: [f32; 4]) -> f32 {
    let pixels = bgra.as_chunks::<4>().0;
    let width = width as usize;
    let end_x = width.saturating_sub(1);
    let end_y = (height as usize).saturating_sub(1);
    let lo = [x0 + (x1 - x0) * 0.2, y0 + (y1 - y0) * 0.2];
    let hi = [x0 + (x1 - x0) * 0.8, y0 + (y1 - y0) * 0.8];
    let middle = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
    let total: u32 = [lo, hi, [lo[0], hi[1]], [hi[0], lo[1]], middle].into_iter().map(|[x, y]| {
        let i = (y as usize).min(end_y) * width + (x as usize).min(end_x);
        let [b, g, r, _] = pixels.get(i).copied().unwrap_or([0; 4]).map(u32::from);
        114 * b + 587 * g + 299 * r
    }).sum();
    total as f32 / (5.0 * 255_000.0)
}

fn tex_entry(binding: u32, filterable: bool) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::FRAGMENT,
        ty: BindingType::Texture { sample_type: TextureSampleType::Float { filterable }, view_dimension: TextureViewDimension::D2, multisampled: false },
        count: None,
    }
}

pub struct Gfx {
    instance: Instance,
    window: Arc<Window>,
    surface: Surface<'static>,
    surface_losses: u8,
    device: Device,
    queue: Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: RenderPipeline,
    layout: BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: Buffer,
    bind_group: Option<BindGroup>,
    swapped_bind_group: Option<BindGroup>,
    frame: Option<Tex>,
    frame_size: [f32; 2],
    max_dim: u32,
    label_tex: Tex,
    layer: Tex,
    layer_origin: Option<[f32; 2]>,
    ui: Tex,
    ghost_tex: Tex,
    ui_written: bool,
    fx: ToolbarFx,
    loupe_tex: Tex,
    loupe: Option<LoupeGpu>,
    handle: f32,
    light: bool,
    text: Option<Arc<Text>>,
    label: Option<(u32, u32, u32, u32, u32)>,
    label_side: LabelTransition,
    label_shade: LabelTransition,
    lost: Arc<AtomicBool>,
    scale: f32,
}

const VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_vs.dxbc"));

const FS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_fs.dxbc"));

fn precompiled_module(device: &Device, entry: &'static str, code: &'static [u8]) -> ShaderModule {
    use std::borrow::Cow;
    unsafe {
        device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
            label: Some(entry),
            entry_points: Cow::Owned(vec![wgpu::PassthroughShaderEntryPoint { name: Cow::Borrowed(entry), workgroup_size: (0, 0, 0) }]),
            dxil: Some(Cow::Borrowed(code)),
            ..Default::default()
        })
    }
}

fn make_pipeline(device: &Device, layout: &PipelineLayout, format: TextureFormat, vs: &ShaderModule, fs: &ShaderModule) -> RenderPipeline {
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: None,
        layout: Some(layout),
        vertex: VertexState { module: vs, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
        primitive: PrimitiveState::default(),
        depth_stencil: None,
        multisample: MultisampleState::default(),
        fragment: Some(FragmentState {
            module: fs,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(ColorTargetState { format, blend: None, write_mask: ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn open_device(instance: &Instance, surface: &Surface<'_>) -> Result<(Adapter, Device, Queue, u32)> {
    use DeviceType::*;
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut st = SYSTEM_POWER_STATUS::default();
    let laptop = unsafe { GetSystemPowerStatus(&mut st) }.is_ok() && st.BatteryFlag != 128 && st.BatteryFlag != 255;
    let found = pollster::block_on(instance.enumerate_adapters(Backends::DX12));
    let mut candidates: Vec<_> = found.into_iter().filter(|a| a.is_surface_supported(surface)).collect();
    let rank = |t: DeviceType| match (laptop, t) {
        (true, IntegratedGpu) | (false, DiscreteGpu) => 0,
        (true, DiscreteGpu) | (false, IntegratedGpu) => 1,
        (_, VirtualGpu) => 2,
        (_, Cpu) => 3,
        _ => 4,
    };
    candidates.sort_by_key(|a| rank(a.get_info().device_type));
    let fallback = std::iter::once_with(|| {
        let opt = RequestAdapterOptions { power_preference: PowerPreference::None, compatible_surface: Some(surface), force_fallback_adapter: true, apply_limit_buckets: false };
        pollster::block_on(instance.request_adapter(&opt)).ok()
    })
    .flatten();
    for adapter in candidates.into_iter().chain(fallback) {
        let required_limits = adapter.limits();
        let max_dim = required_limits.max_texture_dimension_2d;
        let required_features = adapter.features() & Features::PASSTHROUGH_SHADERS;
        let desc = DeviceDescriptor { label: Some("snipping"), required_features, required_limits, ..Default::default() };
        if let Ok((device, queue)) = pollster::block_on(adapter.request_device(&desc)) {
            return Ok((adapter, device, queue, max_dim));
        }
    }
    bail!("no usable Direct3D 12 adapter")
}

pub struct Start {
    instance: Instance,
    window: Arc<Window>,
    surface: Surface<'static>,
}

impl Gfx {
    pub fn new(window: Arc<Window>) -> Result<Self> {
        Self::finish(Self::begin(window)?)
    }

    pub fn begin(window: Arc<Window>) -> Result<Start> {
        let mut desc = InstanceDescriptor::new_without_display_handle();
        desc.backends = Backends::DX12;
        let instance = Instance::new(desc);
        let surface = instance.create_surface(window.clone()).context("create surface")?;
        Ok(Start { instance, window, surface })
    }

    pub fn finish(start: Start) -> Result<Self> {
        let Start { instance, window, surface } = start;
        let (adapter, device, queue, max_dim) = open_device(&instance, &surface)?;

        let lost = Arc::new(AtomicBool::new(false));
        let on_error = lost.clone();
        device.on_uncaptured_error(Arc::new(move |e: Error| {
            if !matches!(e, Error::Validation { .. }) {
                on_error.store(true, Ordering::Relaxed);
            }
        }));
        let on_lost = lost.clone();
        device.set_device_lost_callback(move |_, _| {
            on_lost.store(true, Ordering::Relaxed);
        });

        let caps = surface.get_capabilities(&adapter);
        let fmt = caps.formats.iter().copied().find(|f| !f.is_srgb()).or_else(|| caps.formats.first().copied());
        let (Some(format), Some(alpha_mode)) = (fmt, caps.alpha_modes.first().copied()) else {
            bail!("the display surface reports no usable format");
        };
        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: SurfaceColorSpace::Auto,
            width: 1,
            height: 1,
            present_mode: PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode,
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                BindGroupLayoutEntry { binding: 0, visibility: ShaderStages::FRAGMENT, ty: BindingType::Buffer { ty: BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }, count: None },
                tex_entry(1, true),
                BindGroupLayoutEntry { binding: 2, visibility: ShaderStages::FRAGMENT, ty: BindingType::Sampler(SamplerBindingType::Filtering), count: None },
                tex_entry(3, false),
                tex_entry(4, false),
                tex_entry(5, false),
                tex_entry(6, false),
                tex_entry(7, false),
            ],
        });
        let pl = device.create_pipeline_layout(&PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipeline = if device.features().contains(Features::PASSTHROUGH_SHADERS) {
            let internal = device.push_error_scope(ErrorFilter::Internal);
            let validation = device.push_error_scope(ErrorFilter::Validation);
            let (vs, fs) = (precompiled_module(&device, "vs", VS_DXBC), precompiled_module(&device, "fs", FS_DXBC));
            let candidate = make_pipeline(&device, &pl, format, &vs, &fs);
            if pollster::block_on(validation.pop()).or(pollster::block_on(internal.pop())).is_none() {
                Some(candidate)
            } else {
                None
            }
        } else {
            None
        }
        .unwrap_or_else(|| {
            let shader = device.create_shader_module(include_wgsl!("overlay.wgsl"));
            make_pipeline(&device, &pl, format, &shader, &shader)
        });
        let sampler = device.create_sampler(&SamplerDescriptor { mag_filter: FilterMode::Nearest, min_filter: FilterMode::Nearest, ..Default::default() });
        let uniform = device.create_buffer(&BufferDescriptor { label: None, size: size_of::<Uniforms>() as u64, usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST, mapped_at_creation: false });

        Ok(Self {
            label_tex: make_tex(&device, LABEL_W, LABEL_H, TextureFormat::R8Unorm),
            layer: blank_rgba(&device),
            ui: blank_rgba(&device),
            ghost_tex: blank_rgba(&device),
            ui_written: false,
            layer_origin: None,
            fx: ToolbarFx::new(),
            loupe_tex: blank_loupe_tex(&device),
            loupe: None,
            handle: 0.0,
            light: false,
            text: None,
            label: None,
            label_side: LabelTransition::default(),
            label_shade: LabelTransition::default(),
            lost,
            scale: 1.0,
            instance,
            window,
            surface,
            surface_losses: 0,
            device,
            queue,
            config,
            pipeline,
            layout,
            sampler,
            uniform,
            bind_group: None,
            swapped_bind_group: None,
            frame: None,
            frame_size: [1.0, 1.0],
            max_dim,
        })
    }

    pub fn set_text(&mut self, text: Option<Arc<Text>>) {
        self.text = text;
    }

    pub fn set_scale(&mut self, scale: f64) {
        self.scale = scale.clamp(1.0, 4.0) as f32;
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 || w > self.max_dim || h > self.max_dim || (w == self.config.width && h == self.config.height) {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.device, &self.config);
    }

    fn make_bind_group(&self) -> Option<BindGroup> {
        let frame = self.frame.as_ref()?;
        let tex = |binding, v| BindGroupEntry { binding, resource: BindingResource::TextureView(v) };
        Some(self.device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                BindGroupEntry { binding: 0, resource: self.uniform.as_entire_binding() },
                tex(1, &frame.view),
                BindGroupEntry { binding: 2, resource: BindingResource::Sampler(&self.sampler) },
                tex(3, &self.label_tex.view),
                tex(4, &self.layer.view),
                tex(5, &self.ui.view),
                tex(6, &self.loupe_tex.view),
                tex(7, &self.ghost_tex.view),
            ],
        }))
    }

    fn rebuild_bind_group(&mut self) {
        self.bind_group = self.make_bind_group();
        self.swapped_bind_group = None;
    }

    pub fn set_frame(&mut self, w: u32, h: u32, bgra: &[u8]) -> Result<()> {
        if w > self.max_dim || h > self.max_dim {
            bail!("screen {w}x{h} exceeds GPU texture limit {}", self.max_dim);
        }
        self.resize(w, h);
        let tex = make_tex(&self.device, w, h, TextureFormat::Bgra8Unorm);
        tex.write(&self.queue, [0, 0, w, h], bgra, w);
        self.frame = Some(tex);
        self.frame_size = [w as f32, h as f32];
        refresh_motion();
        self.reset_label_motion();
        self.rebuild_bind_group();
        Ok(())
    }

    pub fn set_layer(&mut self, w: u32, h: u32, origin: (f32, f32)) {
        self.layer = make_rgba(&self.device, w, h);
        self.layer_origin = Some([origin.0, origin.1]);
        self.rebuild_bind_group();
    }

    pub fn set_light(&mut self, light: bool) {
        self.light = light;
    }

    pub fn set_handles(&mut self, radius: f32) {
        self.handle = radius;
    }

    pub fn clear_layer(&mut self) {
        self.layer_origin = None;
    }

    pub fn update_layer(&mut self, r: [u32; 4], data: &[u8]) {
        if r[2] == 0 || r[3] == 0 {
            return;
        }
        self.layer.write(&self.queue, r, data, r[2]);
    }

    pub fn set_ui(&mut self, w: u32, h: u32, origin: (f32, f32), pill: [f32; 4], pill2: Option<[f32; 4]>) {
        let now = Instant::now();
        let drawn = std::mem::take(&mut self.ui_written);
        let keep = self.fx.place([origin.0, origin.1], pill, pill2.unwrap_or([0.0; 4]), drawn, now);
        let target = if keep { &mut self.ghost_tex } else { &mut self.ui };
        let changed = (target.w, target.h) != (w.max(1), h.max(1));
        if changed {
            *target = make_rgba(&self.device, w, h);
        }
        if keep {
            std::mem::swap(&mut self.ui, &mut self.ghost_tex);
        }
        if changed {
            self.swapped_bind_group = None;
            self.bind_group = self.make_bind_group();
        } else if keep {
            std::mem::swap(&mut self.bind_group, &mut self.swapped_bind_group);
            if self.bind_group.is_none() {
                self.bind_group = self.make_bind_group();
            }
        }
    }

    pub fn set_loupe(&mut self, loupe: Option<LoupeGpu>, info: Option<(&[u8], u32, u32)>) {
        self.loupe = loupe;
        let Some((data, w, h)) = info else { return };
        if self.loupe_tex.w != w || self.loupe_tex.h != h {
            self.loupe_tex = make_rgba(&self.device, w, h);
            self.rebuild_bind_group();
        }
        self.loupe_tex.write(&self.queue, [0, 0, w, h], data, w);
    }

    pub fn clear_ui(&mut self) {
        self.fx.clear();
    }

    pub fn hide_ui(&mut self) {
        if self.fx.origin.is_some() && !self.fx.fade.leaving {
            self.fx.fade.retarget(0.0, UI_OUT_MS, Instant::now());
        }
    }

    pub fn ui_animating(&self) -> bool {
        let now = Instant::now();
        let fx = &self.fx;
        let ghost = fx.ghost.as_ref().is_some_and(|g| g.fade.pending(fx.ghost_drawn, now));
        let fade = fx.fade.pending(fx.drawn, now) || fx.panel.pending(fx.panel_drawn, now) || ghost;
        (fx.origin.is_some() && fade) || self.label_side.pending(now, LABEL_MOVE_MS) || self.label_shade.pending(now, LABEL_SHADE_MS)
    }

    pub fn update_ui(&mut self, data: &[u8]) {
        let (w, h) = (self.ui.w, self.ui.h);
        self.ui.write(&self.queue, [0, 0, w, h], data, w);
        self.ui_written = true;
    }

    fn reset_label_motion(&mut self) {
        self.label_side = LabelTransition::default();
        self.label_shade = LabelTransition::default();
    }

    fn place_label(&mut self, selection: Option<([f32; 4], &Frame)>, now: Instant) -> ([f32; 4], [f32; 4], f32) {
        let (Some((r, frame)), Some(text)) = (selection, self.text.clone()) else {
            self.reset_label_motion();
            return ([0.0; 4], [0.0; 4], 0.0);
        };
        let (lw, lh) = ((r[2] - r[0]).round() as u32, (r[3] - r[1]).round() as u32);
        let key = self.scale.to_bits();
        let (bw, bh) = match self.label {
            Some((cw, ch, k, w, h)) if cw == lw && ch == lh && k == key => (w, h),
            _ => {
                let bm = text.render(&format!("{lw} × {lh}"), 13.0 * self.scale);
                let (tw, th) = (self.label_tex.w.max(bm.w).min(self.max_dim), self.label_tex.h.max(bm.h).min(self.max_dim));
                if (tw, th) != (self.label_tex.w, self.label_tex.h) {
                    self.label_tex = make_tex(&self.device, tw, th, TextureFormat::R8Unorm);
                    self.rebuild_bind_group();
                }
                let (w, h) = (bm.w.min(self.label_tex.w), bm.h.min(self.label_tex.h));
                self.label_tex.write(&self.queue, [0, 0, w, h], &bm.alpha, bm.w);
                self.label = Some((lw, lh, key, w, h));
                (w, h)
            }
        };
        let (left, top) = (r[0], r[1]);
        let monitor = crate::loupe::monitor_bounds((left, top), (self.frame_size[0], self.frame_size[1]));
        let (pad_x, pad_y, gap) = (8.0 * self.scale, 4.0 * self.scale, 8.0 * self.scale);
        let (pw, ph) = (bw as f32 + 2.0 * pad_x, bh as f32 + 2.0 * pad_y);
        let inset = gap.min(((monitor[2] - monitor[0] - pw) * 0.5).max(0.0));
        let x = (left + gap).min(monitor[2] - pw - inset).max(monitor[0] + inset);
        let above = top - gap - ph;
        let inside = self.label_side.update(u8::from(above < monitor[1]) as f32, now, LABEL_MOVE_MS);
        let y = (above * (1.0 - inside) + (top + gap) * inside).clamp(monitor[1], (monitor[3] - ph).max(monitor[1]));
        let (pill, txt) = ([x, y, x + pw, y + ph], [x + pad_x, y + pad_y, bw as f32, bh as f32]);
        let shade = self.label_shade.shade(label_luminance(frame.bgra(), (frame.w, frame.h), pill), now);
        (pill, txt, shade)
    }

    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    pub fn probe_lost(&self) -> bool {
        let _ = self.device.poll(wgpu::PollType::Poll);
        self.is_lost()
    }

    pub fn release(&mut self) {
        self.bind_group = None;
        self.swapped_bind_group = None;
        self.frame = None;
        self.layer_origin = None;
        self.clear_ui();
        self.label = None;
        self.reset_label_motion();
        self.layer = blank_rgba(&self.device);
        self.ui = blank_rgba(&self.device);
        self.ui_written = false;
        self.ghost_tex = blank_rgba(&self.device);
        self.loupe = None;
        self.loupe_tex = blank_loupe_tex(&self.device);
        self.config.width = 1;
        self.config.height = 1;
        self.surface.configure(&self.device, &self.config);
        let _ = self.device.poll(PollType::Wait { submission_index: None, timeout: None });
    }

    pub fn draw(&mut self, selection: Option<([f32; 4], &Frame)>) -> bool {
        if self.bind_group.is_none() {
            return false;
        }
        let now = Instant::now();
        let (pill, txt, shade) = self.place_label(selection, now);
        let sel = selection.map(|(rect, _)| rect);
        let layer = match (sel, self.layer_origin) {
            (Some(_), Some(o)) => [o[0], o[1], o[0] + self.layer.w as f32, o[1] + self.layer.h as f32],
            _ => [0.0; 4],
        };
        let mut u = Uniforms {
            sel: sel.unwrap_or([0.0; 4]),
            screen: self.frame_size,
            has_sel: if sel.is_some() { 1.0 } else { 0.0 },
            handle: self.handle,
            pill,
            txt,
            extra: [(pill[3] - pill[1]) / 2.0, shade, 0.0, 0.0],
            layer,
            loupe: self.loupe.map_or([0.0; 4], |l| l.area),
            loupe_src: self.loupe.map_or([0.0; 4], |l| [l.src.0, l.src.1, l.cell, l.radius]),
            loupe_info: self.loupe.map_or([0.0; 4], |l| l.info),
            theme: [if self.light { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0],
            ..Default::default()
        };
        let ui_size = if self.ui_written { [self.ui.w as f32, self.ui.h as f32] } else { [0.0; 2] };
        self.fx.frame(now, self.scale, ui_size, [self.ghost_tex.w as f32, self.ghost_tex.h as f32], &mut u);
        self.queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&u));

        let frame = match self.surface.get_current_texture() {
            CurrentSurfaceTexture::Success(t) | CurrentSurfaceTexture::Suboptimal(t) => t,
            CurrentSurfaceTexture::Lost => {
                self.surface_losses += 1;
                if self.surface_losses > SURFACE_RETRIES {
                    self.lost.store(true, Ordering::Relaxed);
                    return false;
                }
                match self.instance.create_surface(self.window.clone()) {
                    Ok(s) => {
                        self.surface = s;
                        self.surface.configure(&self.device, &self.config);
                        return true;
                    }
                    Err(_) => {
                        self.lost.store(true, Ordering::Relaxed);
                        return false;
                    }
                }
            }
            _ => {
                self.surface.configure(&self.device, &self.config);
                return true;
            }
        };
        self.surface_losses = 0;
        let view = frame.texture.create_view(&Default::default());
        let Some(bind_group) = &self.bind_group else {
            return false;
        };
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations { load: LoadOp::Clear(Color::BLACK), store: StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
        self.queue.present(frame);
        false
    }
}
