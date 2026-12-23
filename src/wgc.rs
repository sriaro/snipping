use crate::privacy::{Layer, Scanner, Step};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, Once, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::core::Interface;

const RETRY: Duration = Duration::from_secs(1);

const ACCESS_WAIT: Duration = Duration::from_secs(1);

const SHOT_SPARE: Duration = Duration::from_millis(2500);
const MAX_WGC_WATCHES: usize = 32;
const MAX_WGC_BYTES: usize = 256 << 20;
const MAX_WGC_TOTAL: usize = 1 << 30;
const WGC_SCREENS: usize = 16;
const BORDER_NOTICE: &str = "Windows draws a yellow border around each window while Snipping hides private areas.\n\nTo turn the border off, open Settings > Privacy & security > Screenshot borders and allow apps to turn it off.";

fn total_budget(width: i32, height: i32) -> usize {
    let screen = (width.max(0) as usize).saturating_mul(height.max(0) as usize).saturating_mul(4);
    screen.saturating_mul(WGC_SCREENS).clamp(MAX_WGC_BYTES, MAX_WGC_TOTAL)
}

pub(crate) struct Pixels {
    pub origin: (i32, i32),
    pub w: usize,
    pub h: usize,
    pub bgra: Vec<u8>,
}

pub(crate) fn paint(out: &mut [u8], area: [i32; 4], fill: [u8; 3], layers: &[(RECT, Option<&Pixels>)]) {
    let (ax, ay, aw, ah) = (area[0], area[1], area[2].max(0) as usize, area[3].max(0) as usize);
    let out = &mut out[..aw * ah * 4];
    let fill = [fill[2], fill[1], fill[0], 255];
    out.as_chunks_mut::<4>().0.fill(fill);
    let span = |lo: i32, hi: i32, start: i32, len: usize| -> Option<(usize, usize)> {
        let end = start.saturating_add(len.min(i32::MAX as usize) as i32);
        let (a, b) = (lo.max(start), hi.min(end));
        (a < b).then(|| ((a as i64 - start as i64) as usize, (b as i64 - start as i64) as usize))
    };
    for &(rect, pixels) in layers {
        let Some((x0, x1)) = span(rect.left, rect.right, ax, aw) else { continue };
        let Some((y0, y1)) = span(rect.top, rect.bottom, ay, ah) else { continue };
        let Some(px) = pixels else {
            for y in y0..y1 {
                out[(y * aw + x0) * 4..(y * aw + x1) * 4].as_chunks_mut::<4>().0.fill(fill);
            }
            continue;
        };
        let to_px = |v: usize, a: i32, o: i32| v as i64 + a as i64 - o as i64;
        for y in y0..y1 {
            let sy = to_px(y, ay, px.origin.1);
            if sy < 0 || sy >= px.h as i64 {
                continue;
            }
            for x in x0..x1 {
                let sx = to_px(x, ax, px.origin.0);
                if sx < 0 || sx >= px.w as i64 {
                    continue;
                }
                let s = (sy as usize * px.w + sx as usize) * 4;
                let d = (y * aw + x) * 4;
                let a = px.bgra[s + 3];
                if a == 255 {
                    out[d..d + 3].copy_from_slice(&px.bgra[s..s + 3]);
                } else if a != 0 {
                    let keep = 255 - u32::from(a);
                    for c in 0..3 {
                        let mixed = u32::from(px.bgra[s + c]) + (u32::from(out[d + c]) * keep + 127) / 255;
                        out[d + c] = mixed.min(255) as u8;
                    }
                }
            }
        }
    }
}

static ACCESS: Mutex<Option<bool>> = Mutex::new(None);
static ANSWERED: Condvar = Condvar::new();

fn answer(allowed: bool) {
    *ACCESS.lock().unwrap_or_else(PoisonError::into_inner) = Some(allowed);
    ANSWERED.notify_all();
}

fn borderless() -> Option<bool> {
    static ASKED: Once = Once::new();
    static WAITED: AtomicBool = AtomicBool::new(false);
    ASKED.call_once(|| {
        let asking = std::thread::Builder::new().name("snipping-capture-access".into()).spawn(|| {
            answer(
                keep_winrt()
                    && GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
                        .and_then(|op| op.join())
                        .is_ok_and(|status| status == AppCapabilityAccessStatus::Allowed),
            )
        });
        if asking.is_err() {
            answer(false);
        }
    });
    let wait = if WAITED.swap(true, Ordering::AcqRel) { Duration::ZERO } else { ACCESS_WAIT };
    let held = ACCESS.lock().unwrap_or_else(PoisonError::into_inner);
    *ANSWERED.wait_timeout_while(held, wait, |a| a.is_none()).unwrap_or_else(PoisonError::into_inner).0
}

pub(crate) fn shot(privacy: &crate::privacy::Settings, area: [i32; 4], skip: Option<HWND>, wait: Duration) -> Option<Vec<u8>> {
    let privacy = privacy.clone();
    let skip = skip.map(|h| h.0 as isize);
    let (done, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("snipping-shot".into())
        .spawn(move || {
            let (Some(mut scan), Some(mut wgc)) = (Scanner::new(&privacy), Compositor::new()) else {
                return;
            };
            let Some(len) = (area[2].max(0) as usize).checked_mul(area[3].max(0) as usize).and_then(|n| n.checked_mul(4)) else {
                return;
            };
            let Ok(mut out) = crate::convert::pixel_buffer(len, 0u8) else {
                return;
            };
            if wgc.compose(&mut scan, area, skip.map(|h| HWND(h as *mut _)), wait, &mut out) {
                let _ = done.send(out);
            }
        })
        .ok()?;
    result.recv_timeout(wait + SHOT_SPARE).ok()
}

fn border_notice() {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if !SHOWN.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new().name("border-notice".into()).spawn(|| crate::convert::message_box(BORDER_NOTICE));
    }
}

struct Watch {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    size: SizeInt32,
    staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    pixels: Option<Pixels>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub(crate) struct Compositor {
    watches: HashMap<isize, Watch>,
    interop: IGraphicsCaptureItemInterop,
    rt: IDirect3DDevice,
    ctx: ID3D11DeviceContext,
    d3d: ID3D11Device,
    failed: HashMap<isize, Instant>,
    over_budget: Option<Instant>,
    borderless: Option<bool>,
}

fn keep_winrt() -> bool {
    static KEPT: OnceLock<bool> = OnceLock::new();
    *KEPT.get_or_init(|| unsafe { CoIncrementMTAUsage() }.is_ok())
}

impl Compositor {
    pub(crate) fn new() -> Option<Self> {
        if !keep_winrt() {
            return None;
        }
        let made = (|| -> windows::core::Result<Self> {
            if !GraphicsCaptureSession::IsSupported()? {
                return Err(windows::core::Error::empty());
            }
            let (mut d3d, mut ctx) = (None, None);
            unsafe { D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut d3d), None, Some(&mut ctx))? };
            let (d3d, ctx) = (d3d.ok_or_else(windows::core::Error::empty)?, ctx.ok_or_else(windows::core::Error::empty)?);
            let rt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&d3d.cast::<IDXGIDevice>()?)? }.cast()?;
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            Ok(Self { watches: HashMap::new(), interop, rt, ctx, d3d, failed: HashMap::new(), over_budget: None, borderless: borderless() })
        })();
        made.ok()
    }

    fn start(&self, hwnd: isize) -> windows::core::Result<Watch> {
        let item: GraphicsCaptureItem = unsafe { self.interop.CreateForWindow(HWND(hwnd as *mut _))? };
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.rt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        if self.borderless == Some(true) {
            let _ = session.SetIsBorderRequired(false);
        }
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 0 });
        session.StartCapture()?;
        Ok(Watch { pool, session, item, size, staging: None, pixels: None })
    }

    fn read(&self, w: &mut Watch) -> windows::core::Result<bool> {
        let mut latest = None;
        while let Ok(frame) = w.pool.TryGetNextFrame() {
            latest = Some(frame);
        }
        let Some(frame) = latest else {
            return Ok(false);
        };
        let content = frame.ContentSize()?;
        let tex: ID3D11Texture2D = unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let cw = (content.Width.max(0) as u32).min(desc.Width);
        let ch = (content.Height.max(0) as u32).min(desc.Height);
        let copied = self.copy(w, &tex, &desc, cw, ch);
        let _ = frame.Close();
        if content.Width != w.size.Width || content.Height != w.size.Height {
            let size = w.item.Size()?;
            w.pool.Recreate(&self.rt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            w.size = size;
        }
        copied.map(|()| true)
    }

    fn copy(&self, w: &mut Watch, tex: &ID3D11Texture2D, desc: &D3D11_TEXTURE2D_DESC, cw: u32, ch: u32) -> windows::core::Result<()> {
        if cw == 0 || ch == 0 {
            w.pixels = Some(Pixels { origin: (0, 0), w: 0, h: 0, bgra: Vec::new() });
            return Ok(());
        }
        if !matches!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB) || desc.SampleDesc.Count != 1 {
            return Err(E_INVALIDARG.into());
        }
        let row = (cw as usize).checked_mul(4).ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
        let len = row.checked_mul(ch as usize).ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
        if len > MAX_WGC_BYTES {
            return Err(E_OUTOFMEMORY.into());
        }
        let staging = match &w.staging {
            Some((t, sw, sh, sf)) if *sw == cw && *sh == ch && *sf == desc.Format => t.clone(),
            _ => {
                let sd = D3D11_TEXTURE2D_DESC {
                    Width: cw,
                    Height: ch,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: desc.SampleDesc,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut t = None;
                unsafe { self.d3d.CreateTexture2D(&sd, None, Some(&mut t))? };
                let t = t.ok_or_else(windows::core::Error::empty)?;
                w.staging = Some((t.clone(), cw, ch, desc.Format));
                t
            }
        };
        let src = D3D11_BOX { left: 0, top: 0, front: 0, right: cw, bottom: ch, back: 1 };
        unsafe { self.ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, tex, 0, Some(&src)) };
        struct UnmapGuard<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
        impl Drop for UnmapGuard<'_> {
            fn drop(&mut self) {
                unsafe { self.0.Unmap(self.1, 0) };
            }
        }
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))? };
        let _unmap = UnmapGuard(&self.ctx, &staging);
        let pitch = map.RowPitch as usize;
        if map.pData.is_null()
            || pitch < row
            || (ch as usize).checked_sub(1).and_then(|y| y.checked_mul(pitch)).and_then(|o| o.checked_add(row)).is_none()
        {
            return Err(E_INVALIDARG.into());
        }
        let mut px = match w.pixels.take().map(|p| p.bgra).filter(|b| b.len() == len) {
            Some(existing) => existing,
            None => crate::convert::pixel_buffer(len, 0u8).map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?,
        };
        for y in 0..ch as usize {
            let line = unsafe { std::slice::from_raw_parts((map.pData as *const u8).add(y * pitch), row) };
            px[y * row..][..row].copy_from_slice(line);
        }
        drop(_unmap);
        w.pixels = Some(Pixels { origin: (0, 0), w: cw as usize, h: ch as usize, bgra: px });
        Ok(())
    }

    fn exceeds(&mut self, budget: usize) -> bool {
        let total = self.watches.values().filter_map(|w| w.pixels.as_ref()).fold(0usize, |acc, p| acc.saturating_add(p.bgra.len()));
        if total <= budget {
            return false;
        }
        self.watches.clear();
        self.over_budget = Some(Instant::now());
        true
    }

    pub(crate) fn lost(&self) -> bool {
        unsafe { self.d3d.GetDeviceRemovedReason() }.is_err()
    }

    pub(crate) fn compose(&mut self, scan: &mut Scanner, area: [i32; 4], skip: Option<HWND>, wait: Duration, out: &mut [u8]) -> bool {
        if self.lost() || self.over_budget.is_some_and(|at| at.elapsed() < RETRY) {
            return false;
        }
        let Some(layers) = scan.layers(area, skip) else {
            return false;
        };
        let now = Instant::now();
        let wanted: Vec<&Layer> = layers.iter().filter(|l| l.step == Step::Capture).collect();
        if wanted.len() > MAX_WGC_WATCHES {
            return false;
        }
        self.watches.retain(|h, _| wanted.iter().any(|l| l.hwnd == *h));
        self.failed.retain(|_, at| now.duration_since(*at) < RETRY);
        for l in &wanted {
            if self.watches.contains_key(&l.hwnd) || self.failed.contains_key(&l.hwnd) {
                continue;
            }
            match self.start(l.hwnd) {
                Ok(w) => {
                    self.watches.insert(l.hwnd, w);
                }
                Err(_) => {
                    self.failed.insert(l.hwnd, now);
                }
            }
        }
        let (_, _, screen_w, screen_h) = crate::capture::virtual_screen();
        let budget = total_budget(screen_w, screen_h);
        let until = Instant::now() + wait;
        loop {
            let mut waiting = false;
            for l in &wanted {
                let Some(mut w) = self.watches.remove(&l.hwnd) else { continue };
                if self.read(&mut w).is_err() {
                    self.failed.insert(l.hwnd, now);
                    continue;
                }
                waiting |= w.pixels.is_none();
                self.watches.insert(l.hwnd, w);
            }
            if !waiting || Instant::now() >= until {
                break;
            }
            if self.exceeds(budget) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.exceeds(budget) {
            return false;
        }
        if self.borderless == Some(false) && !self.watches.is_empty() {
            border_notice();
        }
        if self.lost() || !wanted.iter().all(|l| self.watches.get(&l.hwnd).is_some_and(|w| w.pixels.is_some())) {
            return false;
        }
        for l in &wanted {
            if let Some(p) = self.watches.get_mut(&l.hwnd).and_then(|w| w.pixels.as_mut()) {
                p.origin = (l.rect.left, l.rect.top);
            }
        }
        let drawn: Vec<(RECT, Option<&Pixels>)> = layers
            .iter()
            .filter_map(|l| match l.step {
                Step::Fill => Some((l.rect, None)),
                Step::Capture => self.watches.get(&l.hwnd).and_then(|w| w.pixels.as_ref()).map(|p| (l.rect, Some(p))),
            })
            .collect();
        paint(out, area, scan.fill(), &drawn);
        true
    }
}
