use anyhow::{Context, Result, ensure};
use std::mem::ManuallyDrop;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::Foundation::{HANDLE, HWND, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::Interface;

pub const MAX_DIM: u32 = D3D12_REQ_TEXTURE2D_U_OR_V_DIMENSION;
pub const BGRA: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
pub const RGBA: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
pub const GRAY: DXGI_FORMAT = DXGI_FORMAT_R8_UNORM;

const TEXTURES: usize = 6;
const FRAMES: usize = 2;
const CONSTANTS_MAX: usize = 512;
const STAGING_MIN: u64 = 64 << 10;
const STAGING_LARGE: u64 = 8 << 20;
const PRESENT_WAIT_MS: u32 = 1000;
const CHAIN_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

const VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_vs.dxbc"));
const FS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_fs.dxbc"));
const ROOT_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_root.dxbc"));

pub struct Texture {
    resource: ID3D12Resource,
    state: D3D12_RESOURCE_STATES,
    format: DXGI_FORMAT,
    pub w: u32,
    pub h: u32,
}

struct FrameSlot {
    allocator: ID3D12CommandAllocator,
    constants: ID3D12Resource,
    staging: Option<(ID3D12Resource, u64)>,
    used: u64,
    fence: u64,
}

pub struct Renderer {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    signaled: u64,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    list: ID3D12GraphicsCommandList,
    recording: bool,
    views: ID3D12DescriptorHeap,
    view_step: usize,
    slots: [FrameSlot; FRAMES],
    turn: usize,
    retired: Vec<(u64, ID3D12Resource)>,
}

fn borrowed<T: Interface>(object: &T) -> ManuallyDrop<Option<T>> {
    ManuallyDrop::new(Some(unsafe { std::ptr::read(object) }))
}

fn transition(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER { pResource: borrowed(resource), Subresource: 0, StateBefore: before, StateAfter: after }),
        },
    }
}

fn single_sample() -> DXGI_SAMPLE_DESC {
    DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }
}

fn committed(device: &ID3D12Device, heap: D3D12_HEAP_TYPE, desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource> {
    let mut resource = None;
    let heap = D3D12_HEAP_PROPERTIES { Type: heap, CreationNodeMask: 1, VisibleNodeMask: 1, ..Default::default() };
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut resource)? };
    resource.context("Direct3D returned no resource")
}

fn upload_buffer(device: &ID3D12Device, size: u64) -> Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: single_sample(),
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    committed(device, D3D12_HEAP_TYPE_UPLOAD, &desc, D3D12_RESOURCE_STATE_GENERIC_READ)
}

fn mapped(buffer: &ID3D12Resource, fill: impl FnOnce(*mut u8)) -> Result<()> {
    let mut memory = std::ptr::null_mut();
    unsafe {
        buffer.Map(0, Some(&D3D12_RANGE::default()), Some(&mut memory))?;
        fill(memory.cast());
        buffer.Unmap(0, None);
    }
    Ok(())
}

fn bytecode(code: &'static [u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() }
}

fn make_pipeline(device: &ID3D12Device, root: &ID3D12RootSignature) -> Result<ID3D12PipelineState> {
    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: borrowed(root),
        VS: bytecode(VS_DXBC),
        PS: bytecode(FS_DXBC),
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, DepthClipEnable: true.into(), ..Default::default() },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: single_sample(),
        ..Default::default()
    };
    desc.RTVFormats[0] = BGRA;
    desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
    Ok(unsafe { device.CreateGraphicsPipelineState(&desc)? })
}

pub fn adapters(factory: &IDXGIFactory4) -> Vec<IDXGIAdapter1> {
    let software = |a: &IDXGIAdapter1| unsafe { a.GetDesc1() }.is_ok_and(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0);
    let mut found: Vec<IDXGIAdapter1> = (0..).map_while(|i| unsafe { factory.EnumAdapters1(i) }.ok()).collect();
    found.sort_by_key(software);
    found.extend(unsafe { factory.EnumWarpAdapter::<IDXGIAdapter1>() });
    found
}

impl Renderer {
    pub fn new(adapter: &IDXGIAdapter1) -> Result<Self> {
        let mut device: Option<ID3D12Device> = None;
        unsafe {
            D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
            let device = device.context("Direct3D returned no device")?;
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32)?;
            ensure!(options.ResourceBindingTier.0 >= D3D12_RESOURCE_BINDING_TIER_2.0, "the adapter only has early Direct3D 12 support");
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let root: ID3D12RootSignature = device.CreateRootSignature(0, ROOT_DXBC)?;
            let pipeline = make_pipeline(&device, &root)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: (TEXTURES * FRAMES) as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            let slot = || -> Result<FrameSlot> {
                let allocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                Ok(FrameSlot { allocator, constants: upload_buffer(&device, CONSTANTS_MAX as u64)?, staging: None, used: 0, fence: 0 })
            };
            let slots = [slot()?, slot()?];
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &slots[0].allocator, &pipeline)?;
            list.Close()?;
            let view_step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            Ok(Self { device, queue, fence, signaled: 0, root, pipeline, list, recording: false, views, view_step, slots, turn: 0, retired: Vec::new() })
        }
    }

    pub fn removed(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    pub fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT) -> Result<Texture> {
        let (w, h) = (w.max(1), h.max(1));
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: w.into(),
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: single_sample(),
            ..Default::default()
        };
        let state = D3D12_RESOURCE_STATE_COPY_DEST;
        Ok(Texture { resource: committed(&self.device, D3D12_HEAP_TYPE_DEFAULT, &desc, state)?, state, format, w, h })
    }

    pub fn retire(&mut self, texture: Texture) {
        self.retired.push((self.signaled + 1, texture.resource));
    }

    pub fn renew(&mut self, texture: &mut Texture, w: u32, h: u32) -> Result<()> {
        let new = self.texture(w, h, texture.format)?;
        self.retire(std::mem::replace(texture, new));
        Ok(())
    }

    fn wait(&self, value: u64) -> Result<()> {
        if unsafe { self.fence.GetCompletedValue() } < value {
            unsafe { self.fence.SetEventOnCompletion(value, HANDLE::default())? };
        }
        Ok(())
    }

    fn collect(&mut self) {
        let done = unsafe { self.fence.GetCompletedValue() };
        self.retired.retain(|(value, _)| *value > done);
    }

    fn record(&mut self) -> Result<()> {
        if self.recording {
            return Ok(());
        }
        self.wait(self.slots[self.turn].fence)?;
        self.collect();
        let slot = &mut self.slots[self.turn];
        slot.used = 0;
        unsafe {
            slot.allocator.Reset()?;
            self.list.Reset(&slot.allocator, &self.pipeline)?;
        }
        self.recording = true;
        Ok(())
    }

    fn signal(&mut self) -> Result<u64> {
        self.signaled += 1;
        unsafe { self.queue.Signal(&self.fence, self.signaled)? };
        Ok(self.signaled)
    }

    fn submit(&mut self) -> Result<()> {
        self.recording = false;
        unsafe {
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
        }
        self.slots[self.turn].fence = self.signal()?;
        self.turn = (self.turn + 1) % FRAMES;
        Ok(())
    }

    pub fn idle(&mut self) -> Result<()> {
        if self.recording {
            self.submit()?;
        }
        let value = self.signal()?;
        self.wait(value)?;
        self.collect();
        Ok(())
    }

    pub fn rest(&mut self) -> Result<()> {
        self.idle()?;
        self.turn = 0;
        Ok(())
    }

    fn staging(&mut self, size: u64) -> Result<(ID3D12Resource, u64)> {
        let slot = &mut self.slots[self.turn];
        let offset = slot.used.next_multiple_of(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT.into());
        let kept = slot.staging.as_ref().map_or(0, |(_, capacity)| *capacity);
        if let Some((buffer, _)) = slot.staging.as_ref().filter(|_| offset + size <= kept) {
            slot.used = offset + size;
            return Ok((buffer.clone(), offset));
        }
        let capacity = if offset + size > STAGING_LARGE { size + STAGING_MIN } else { (offset + size).next_power_of_two().max(STAGING_MIN) };
        let buffer = upload_buffer(&self.device, capacity)?;
        let spent = if capacity > kept {
            slot.used = size;
            slot.staging.replace((buffer.clone(), capacity)).map(|(old, _)| old)
        } else {
            Some(buffer.clone())
        };
        self.retired.extend(spent.map(|old| (self.signaled + 1, old)));
        Ok((buffer, 0))
    }

    pub fn write(&mut self, texture: &mut Texture, [x, y, w, h]: [u32; 4], data: &[u8], source_width: u32) -> Result<()> {
        let pixel = if texture.format == GRAY { 1 } else { 4 };
        let (row, stride) = (w as usize * pixel, source_width as usize * pixel);
        let inside = |at: u32, size: u32, all: u32| size > 0 && at.checked_add(size).is_some_and(|end| end <= all);
        if !inside(x, w, texture.w) || !inside(y, h, texture.h) || row > stride || data.len() < stride * (h as usize - 1) + row {
            return Ok(());
        }
        let pitch = row.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT as usize);
        self.record()?;
        let (staging, offset) = self.staging(pitch as u64 * u64::from(h))?;
        mapped(&staging, |memory| {
            let out = unsafe { std::slice::from_raw_parts_mut(memory.add(offset as usize), pitch * h as usize) };
            let copy = |y: usize, line: &mut [u8]| line[..row].copy_from_slice(&data[y * stride..][..row]);
            if out.len() as u64 > STAGING_LARGE {
                crate::par::rows(out, pitch, copy);
            } else {
                out.chunks_exact_mut(pitch).enumerate().for_each(|(y, line)| copy(y, line));
            }
        })?;
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: borrowed(&staging),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: texture.format, Width: w, Height: h, Depth: 1, RowPitch: pitch as u32 },
                },
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: borrowed(&texture.resource),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        self.enter(&mut [texture], D3D12_RESOURCE_STATE_COPY_DEST);
        unsafe { self.list.CopyTextureRegion(&to, x, y, 0, &from, None) };
        Ok(())
    }

    fn enter(&self, textures: &mut [&mut Texture], state: D3D12_RESOURCE_STATES) {
        let mut barriers = Vec::new();
        for texture in textures.iter_mut().filter(|t| t.state != state) {
            barriers.push(transition(&texture.resource, texture.state, state));
            texture.state = state;
        }
        if !barriers.is_empty() {
            unsafe { self.list.ResourceBarrier(&barriers) };
        }
    }

    pub fn draw(&mut self, target: &Target, constants: &[u8], textures: &mut [&mut Texture; TEXTURES]) -> Result<()> {
        assert!(constants.len() <= CONSTANTS_MAX);
        self.record()?;
        let slot = &self.slots[self.turn];
        mapped(&slot.constants, |memory| unsafe { std::ptr::copy_nonoverlapping(constants.as_ptr(), memory, constants.len()) })?;
        let first = self.turn * TEXTURES * self.view_step;
        self.enter(textures, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        let list = &self.list;
        unsafe {
            let cpu = self.views.GetCPUDescriptorHandleForHeapStart().ptr + first;
            for (i, texture) in textures.iter().enumerate() {
                self.device.CreateShaderResourceView(&texture.resource, None, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + i * self.view_step });
            }
            let gpu = self.views.GetGPUDescriptorHandleForHeapStart().ptr + first as u64;
            list.ResourceBarrier(&[transition(&target.resource, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetGraphicsRootConstantBufferView(0, slot.constants.GetGPUVirtualAddress());
            list.SetGraphicsRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu });
            list.OMSetRenderTargets(1, Some(&target.view), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: target.w as f32, Height: target.h as f32, MaxDepth: 1.0, ..Default::default() }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: target.w as i32, bottom: target.h as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.DrawInstanced(3, 1, 0, 0);
            list.ResourceBarrier(&[transition(&target.resource, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
        }
        self.submit()
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.idle();
    }
}

pub struct Target {
    resource: ID3D12Resource,
    view: D3D12_CPU_DESCRIPTOR_HANDLE,
    w: u32,
    h: u32,
}

pub struct Surface {
    chain: IDXGISwapChain3,
    latency: OwnedHandle,
    ready: bool,
    heap: ID3D12DescriptorHeap,
    targets: Vec<Target>,
    pub w: u32,
    pub h: u32,
}

impl Surface {
    pub fn new(factory: &IDXGIFactory4, gpu: &Renderer, hwnd: HWND) -> Result<Self> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 1,
            Height: 1,
            Format: BGRA,
            SampleDesc: single_sample(),
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: FRAMES as u32,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: CHAIN_FLAGS.0 as u32,
            ..Default::default()
        };
        unsafe {
            let chain: IDXGISwapChain3 = factory.CreateSwapChainForHwnd(&gpu.queue, hwnd, &desc, None, None)?.cast()?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_WINDOW_CHANGES | DXGI_MWA_NO_ALT_ENTER)?;
            chain.SetMaximumFrameLatency(1)?;
            let latency = OwnedHandle::from_raw_handle(chain.GetFrameLatencyWaitableObject().0);
            let heap = gpu.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: FRAMES as u32, ..Default::default() })?;
            let mut surface = Self { chain, latency, ready: false, heap, targets: Vec::new(), w: 1, h: 1 };
            surface.attach(gpu)?;
            Ok(surface)
        }
    }

    fn attach(&mut self, gpu: &Renderer) -> Result<()> {
        let step = unsafe { gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) } as usize;
        let start = unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        for i in 0..FRAMES {
            let resource: ID3D12Resource = unsafe { self.chain.GetBuffer(i as u32)? };
            let view = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + i * step };
            unsafe { gpu.device.CreateRenderTargetView(&resource, None, view) };
            self.targets.push(Target { resource, view, w: self.w, h: self.h });
        }
        Ok(())
    }

    pub fn resize(&mut self, gpu: &mut Renderer, w: u32, h: u32) -> Result<()> {
        gpu.idle()?;
        self.targets.clear();
        unsafe { self.chain.ResizeBuffers(FRAMES as u32, w, h, BGRA, CHAIN_FLAGS)? };
        (self.w, self.h) = (w, h);
        self.attach(gpu)
    }

    pub fn ready(&mut self) -> bool {
        self.ready = self.ready || unsafe { WaitForSingleObject(HANDLE(self.latency.as_raw_handle()), PRESENT_WAIT_MS) } == WAIT_OBJECT_0;
        self.ready
    }

    pub fn target(&self) -> Result<&Target> {
        self.targets.get(unsafe { self.chain.GetCurrentBackBufferIndex() } as usize).context("the swap chain has no buffer")
    }

    pub fn present(&mut self) -> Result<()> {
        unsafe { self.chain.Present(1, DXGI_PRESENT(0)) }.ok()?;
        self.ready = false;
        Ok(())
    }
}
