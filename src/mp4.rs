mod first;
mod mux;
mod packets;

pub(crate) use first::discard as discard_first;
pub(crate) use mux::{recover, remove_stage};

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{io::Read, mem::ManuallyDrop, path::PathBuf, sync::Mutex, time::Duration};
use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::{Com::*, LibraryLoader::*, Variant::*};
use windows::core::{GUID, Interface, w};

const CLSID_CMSH264_ENC: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

const BITS_PER_PIXEL: [f64; 3] = [0.05, 0.10, 0.20];

const TICKS_PER_SEC: u64 = 10_000_000;

const MIN_SIDE: u32 = 34;

const ENCODER_THREADS: usize = 32;

fn encoder_threads() -> u32 {
    std::thread::available_parallelism().map_or(ENCODER_THREADS, |n| n.get()).clamp(1, ENCODER_THREADS) as u32
}

fn pack(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

fn start_of(n: u64, fps: u32) -> i64 {
    (n as u128 * TICKS_PER_SEC as u128 / fps as u128) as i64
}

fn valid_sample_span(start: i64, duration: i64) -> bool {
    duration > 0 && duration != i64::MAX && start.checked_add(duration).is_some()
}

pub fn too_small(size: (u32, u32)) -> Option<String> {
    (size.0.min(size.1) < MIN_SIDE)
        .then(|| format!("an MP4 video must be at least {MIN_SIDE} x {MIN_SIDE} pixels, and this one would be {} x {}. Choose a larger region or scale, or GIF or WebP.", size.0, size.1))
}

pub struct Mp4Writer {
    path: PathBuf,
    in_size: (u32, u32),
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    in_sample: Option<IMFSample>,
    inner: Option<Inner>,
    frame: Option<u64>,
}

struct Inner {
    backend: Backend,
    _mf: MfStarted,
}

enum Backend {
    Direct { encoder: DirectEncoder, log: packets::Log },
}

struct MfStarted;

impl MfStarted {
    fn new() -> Result<Self> {
        static MTA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.is_ok()) {
            bail!("MP4: COM could not be initialized");
        }
        let mut init = crate::par::lock(&MF_STARTED);
        if !*init {
            for dll in [w!("mfplat.dll"), w!("mfreadwrite.dll"), w!("mf.dll")] {
                unsafe { LoadLibraryExW(dll, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.map_err(|e| anyhow!("MP4: Media Foundation is not available: {e}"))?;
            }
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| anyhow!("MP4: Media Foundation is not available: {e}"))?;
            *init = true;
        }
        Ok(Self)
    }
}

static MF_STARTED: Mutex<bool> = Mutex::new(false);

unsafe impl Send for Mp4Writer {}

impl Mp4Writer {
    pub fn new(path: PathBuf, size: (u32, u32), fps: u32, quality: u8) -> Result<Self> {
        if let Some(why) = too_small(size) {
            bail!(why);
        }
        let (w, h) = (size.0 & !1, size.1 & !1);
        let bpp = BITS_PER_PIXEL[quality.min(2) as usize];
        let bitrate = (w as f64 * h as f64 * fps as f64 * bpp).clamp(500_000.0, 100_000_000.0) as u32;
        Ok(Self {
            path, in_size: size, size: (w, h), fps: fps.max(1), bitrate, in_sample: None, inner: None, frame: None,
        })
    }

    fn open(&self) -> Result<Inner> {
        let mf = MfStarted::new()?;
        let direct = || -> Result<Backend> {
            let (encoder, sequence) = DirectEncoder::open(self.size, self.fps, self.bitrate).and_then(|e| e.sequence().map(|seq| (e, seq)))?;
            Ok(Backend::Direct { log: packets::Log::create(&self.path, self.size, self.fps, sequence)?, encoder })
        };
        let backend = direct()?;
        Ok(Inner { backend, _mf: mf })
    }

    fn picture(&mut self, frame: u64, bgra: &[u8]) -> Result<IMFSample> {
        let (w, h) = self.size;
        let bytes = w as usize * h as usize * 3 / 2;
        let length = u32::try_from(bytes)?;
        let start = start_of(frame, self.fps);
        let duration = start_of(frame + 1, self.fps) - start;
        let fill_nv12 = |nv12: &mut [u8]| {
            to_nv12(bgra, self.in_size.0 as usize, (w as usize, h as usize), nv12);
            if self.frame.is_none() {
                let _ = first::save(&self.path, self.size, self.fps, self.bitrate, (start, duration), nv12);
            }
            Ok(())
        };
        if let Some(sample) = self.in_sample.take()
            && unsafe { com_refcount(&sample) == 1 && sample.GetBufferCount().ok() == Some(1) }
            && let Ok(buffer) = unsafe { sample.GetBufferByIndex(0) }
            && unsafe { com_refcount(&buffer) == 2 && buffer.GetMaxLength().ok().is_some_and(|cap| cap >= length) }
        {
            with_locked_buffer(&buffer, |data, capacity, _| {
                ensure!(!data.is_null() && length <= capacity, "MP4: media buffer too small");
                fill_nv12(unsafe { std::slice::from_raw_parts_mut(data, bytes) })
            })?;
            unsafe {
                buffer.SetCurrentLength(length)?;
                sample.DeleteAllItems()?;
            }
            set_sample_time(&sample, start, duration, i64::MIN)?;
            return Ok(sample);
        }
        let (sample, ()) = media_sample(bytes, encoder_room(self.size), "MP4: media buffer too small", fill_nv12)?;
        set_sample_time(&sample, start, duration, i64::MIN)?;
        Ok(sample)
    }

    pub fn write(&mut self, at: Duration, bgra: &[u8]) -> Result<()> {
        let (iw, ih) = self.in_size;
        ensure!(bgra.len() == iw as usize * ih as usize * 4, "a picture of the wrong size");
        if self.inner.is_none() {
            self.inner = Some(self.open()?);
        }
        let nearest = ((at.as_nanos() * self.fps as u128 + 500_000_000) / 1_000_000_000) as u64;
        let frame = self.frame.map_or(nearest, |p| nearest.max(p + 1));
        let sample = self.picture(frame, bgra)?;
        match &mut self.inner.as_mut().unwrap().backend {
            Backend::Direct { encoder, log } => encoder.push(&sample, &mut |out| log.write_sample(out))?,
        }
        if unsafe { com_refcount(&sample) == 1 } {
            self.in_sample = Some(sample);
        }
        self.frame = Some(frame);
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.in_sample = None;
        let Some(inner) = self.inner.take() else { bail!("nothing was recorded") };
        match inner.backend {
            Backend::Direct { mut encoder, mut log } => {
                encoder.finish(&mut |out| log.write_sample(out))?;
                log.check()?;
            }
        }
        ensure!(recover(&self.path, true)?, "MP4: no complete video pictures");
        Ok(())
    }
}

pub(super) struct DirectEncoder {
    mft: IMFTransform,
    out_sample: IMFSample,
    out_buf: IMFMediaBuffer,
    output_size: u32,
}

fn out_sample(size: u32) -> Result<(IMFSample, IMFMediaBuffer)> {
    unsafe {
        let buf = MFCreateMemoryBuffer(size)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        Ok((sample, buf))
    }
}

impl DirectEncoder {
    pub(super) fn open(size: (u32, u32), fps: u32, bitrate: u32) -> Result<Self> {
        let variant = |vt, value| VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: value }),
            },
        };
        let bool_v = |v: bool| variant(VT_BOOL, VARIANT_0_0_0 { boolVal: if v { VARIANT_TRUE } else { VARIANT_FALSE } });
        let u32_v = |v: u32| variant(VT_UI4, VARIANT_0_0_0 { ulVal: v });
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_CMSH264_ENC, None, CLSCTX_INPROC_SERVER)?;
            let codec = mft.cast::<ICodecAPI>().ok();
            if let Some(codec) = &codec {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &bool_v(true));
                let _ = codec.SetValue(&CODECAPI_AVEncNumWorkerThreads, &u32_v(encoder_threads()));
                let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &u32_v(0));
                let _ = codec.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &u32_v(70));
            }
            let output = |profile: Option<u32>| -> Result<IMFMediaType> {
                let ty = video_type(size, fps, &MFVideoFormat_H264)?;
                ty.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                if let Some(profile) = profile {
                    ty.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                }
                Ok(ty)
            };
            let configured = [Some(eAVEncH264VProfile_High.0 as u32), Some(eAVEncH264VProfile_Main.0 as u32), None]
                .into_iter()
                .find_map(|profile| output(profile).ok().filter(|ty| mft.SetOutputType(0, ty, 0).is_ok()));
            ensure!(configured.is_some(), "MP4: the H.264 encoder can't configure output");
            let input = video_type(size, fps, &MFVideoFormat_NV12)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.0)?;
            mft.SetInputType(0, &input, 0).map_err(|e| anyhow!("MP4: the H.264 encoder can't take these pictures: {e}"))?;
            if let Some(codec) = &codec {
                let _ = codec.SetValue(&CODECAPI_AVEncH264CABACEnable, &bool_v(true));
            }
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let info: MFT_OUTPUT_STREAM_INFO = mft.GetOutputStreamInfo(0)?;
            let output_size = info.cbSize.max(size.0.saturating_mul(size.1).saturating_mul(2)).max(65_536);
            let (out_sample, out_buf) = out_sample(output_size)?;
            Ok(Self { mft, out_sample, out_buf, output_size })
        }
    }

    pub(super) fn sequence(&self) -> Result<Vec<u8>> {
        let format = unsafe { self.mft.GetOutputCurrentType(0)? };
        let sequence = mux::media_header(&format)?;
        mux::parameters(&sequence)?;
        Ok(sequence)
    }

    pub(super) fn push(&mut self, sample: &IMFSample, on_sample: &mut impl FnMut(&IMFSample) -> Result<()>) -> Result<()> {
        match unsafe { self.mft.ProcessInput(0, sample, 0) } {
            Ok(()) => self.drain(on_sample),
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(on_sample)?;
                unsafe { self.mft.ProcessInput(0, sample, 0) }.map_err(|e| anyhow!("MP4: {e}"))?;
                self.drain(on_sample)
            }
            Err(e) => Err(anyhow!("MP4: {e}")),
        }
    }

    pub(super) fn finish(&mut self, on_sample: &mut impl FnMut(&IMFSample) -> Result<()>) -> Result<()> {
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        self.drain(on_sample)
    }

    fn drain(&mut self, on_sample: &mut impl FnMut(&IMFSample) -> Result<()>) -> Result<()> {
        loop {
            unsafe {
                self.out_buf.SetCurrentLength(0)?;
                let _ = self.out_sample.DeleteAllItems();
            }
            let mut odb = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(self.out_sample.clone())),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0;
            let res = unsafe { self.mft.ProcessOutput(0, std::slice::from_mut(&mut odb), &mut status) };
            let out = unsafe { ManuallyDrop::take(&mut odb.pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut odb.pEvents) };
            match res {
                Ok(()) => {
                    if let Some(sample) = out {
                        on_sample(&sample)?;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                    let ty = self.mft.GetOutputAvailableType(0, 0)?;
                    self.mft.SetOutputType(0, &ty, 0)?;
                    let info: MFT_OUTPUT_STREAM_INFO = self.mft.GetOutputStreamInfo(0)?;
                    if info.cbSize > self.output_size {
                        self.output_size = info.cbSize;
                        (self.out_sample, self.out_buf) = out_sample(self.output_size)?;
                    }
                },
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

impl Drop for DirectEncoder {
    fn drop(&mut self) {
        let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    }
}

fn read_fields<T, const WIDTH: usize, const COUNT: usize>(
    bytes: &[u8], decode: impl Fn([u8; WIDTH]) -> T,
) -> [T; COUNT] {
    let fields: &[[u8; WIDTH]; COUNT] = bytes.as_chunks::<WIDTH>().0.try_into().unwrap();
    fields.map(decode)
}

fn recorded_pixels(w: u32, h: u32, fps: u32) -> Option<u64> {
    let pixels = u64::from(w) * u64::from(h);
    (w > 0 && h > 0 && w <= 4096 && h <= 4096 && pixels <= 8 * 1024 * 1024
        && (1..=mux::MAX_FPS).contains(&u64::from(fps))).then_some(pixels)
}

fn media_attributes(capacity: u32, missing: &'static str) -> Result<IMFAttributes> {
    let mut attrs = None;
    unsafe { MFCreateAttributes(&mut attrs, capacity)?; }
    attrs.context(missing)
}

unsafe fn com_refcount<T: Interface>(obj: &T) -> u32 {
    let raw = obj.as_raw();
    let vtbl = unsafe { *(raw as *const *const windows::core::IUnknown_Vtbl) };
    unsafe {
        ((*vtbl).AddRef)(raw);
        ((*vtbl).Release)(raw)
    }
}

fn with_locked_buffer<T>(buffer: &IMFMediaBuffer, use_data: impl FnOnce(*mut u8, u32, u32) -> Result<T>) -> Result<T> {
    struct Unlock<'a>(&'a IMFMediaBuffer);
    impl Drop for Unlock<'_> {
        fn drop(&mut self) {
            let _ = unsafe { self.0.Unlock() };
        }
    }

    let (mut data, mut capacity, mut length) = (std::ptr::null_mut(), 0, 0);
    unsafe { buffer.Lock(&mut data, Some(&mut capacity), Some(&mut length))?; }
    let guard = Unlock(buffer);
    let result = use_data(data, capacity, length);
    let unlocked = unsafe { buffer.Unlock() };
    std::mem::forget(guard);
    unlocked?;
    result
}

fn encoder_room((w, h): (u32, u32)) -> usize {
    w.next_multiple_of(16) as usize * h.next_multiple_of(16) as usize * 3 / 2 + 65_536
}

fn media_sample<T>(
    bytes: usize, room: usize, capacity_error: &str, fill: impl FnOnce(&mut [u8]) -> Result<T>,
) -> Result<(IMFSample, T)> {
    let length = u32::try_from(bytes)?;
    let room = room.max(bytes);
    let buffer = unsafe { MFCreateMemoryBuffer(u32::try_from(room)?)? };
    let value = with_locked_buffer(&buffer, |data, capacity, _| {
        ensure!(!data.is_null() && room <= capacity as usize, "{capacity_error}");
        unsafe {
            data.write_bytes(0, room);
            fill(std::slice::from_raw_parts_mut(data, bytes))
        }
    })?;
    unsafe {
        buffer.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok((sample, value))
    }
}

fn read_checked_sample(file: &mut impl Read, bytes: usize, room: usize, checksum: &[u8], capacity_error: &str) -> Result<Option<IMFSample>> {
    let (sample, valid) = media_sample(bytes, room, capacity_error, |data| {
        file.read_exact(data)?;
        Ok(checksum == mux::sha256(data)?)
    })?;
    Ok(valid.then_some(sample))
}

fn set_sample_time(sample: &IMFSample, pts: i64, duration: i64, dts: i64) -> Result<()> {
    unsafe {
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        if dts != i64::MIN {
            sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, dts as u64)?;
        }
    }
    Ok(())
}

fn video_type((w, h): (u32, u32), fps: u32, subtype: &GUID) -> Result<IMFMediaType> {
    unsafe {
        let format = MFCreateMediaType()?;
        format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        format.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        format.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        format.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        format.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        format.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        format.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        format.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        format.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        format.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        Ok(format)
    }
}

fn h264_type(size: (u32, u32), fps: u32, sequence: &[u8]) -> Result<IMFMediaType> {
    let format = video_type(size, fps, &MFVideoFormat_H264)?;
    unsafe { format.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, sequence)?; }
    Ok(format)
}

const TO_Y: [i32; 3] = [11966, 40254, 4064];
const TO_CB: [i32; 3] = [-6596, -22188, 28784];
const TO_CR: [i32; 3] = [28784, -26145, -2639];

const _: () = assert!(TO_Y[0] % 2 == 0 && TO_Y[1] % 2 == 0 && TO_Y[2] % 2 == 0);

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn nv12_avx2(top: &[u8], bottom: &[u8], top_y: &mut [u8], bottom_y: &mut [u8], cbcr: &mut [u8]) -> usize {
    use std::arch::x86_64::*;

    let [yr, yg, yb] = TO_Y.map(|weight| (weight / 2) as i16);
    let [ur, ug, ub] = TO_CB.map(|weight| weight as i16);
    let [vr, vg, vb] = TO_CR.map(|weight| weight as i16);
    let y_weights = _mm256_broadcastsi128_si256(_mm_setr_epi16(yb, yg, yr, 0, yb, yg, yr, 0));
    let uv_weights = _mm256_broadcastsi128_si256(_mm_setr_epi16(ub, ug, ur, 0, vb, vg, vr, 0));
    let y_offset = _mm256_set1_epi32((16 << 15) + (1 << 14));
    let uv_offset = _mm256_set1_epi32((128 << 18) + (1 << 17));
    let zero = _mm256_setzero_si256();

    let luma = |lo, hi| {
        let sum = _mm256_hadd_epi32(_mm256_madd_epi16(lo, y_weights), _mm256_madd_epi16(hi, y_weights));
        _mm256_srli_epi32::<15>(_mm256_add_epi32(sum, y_offset))
    };
    let chroma = |top, bottom| {
        let columns = _mm256_add_epi16(top, bottom);
        let square = _mm256_add_epi16(columns, _mm256_srli_si256::<8>(columns));
        _mm256_madd_epi16(_mm256_unpacklo_epi64(square, square), uv_weights)
    };

    let (top, _) = top.as_chunks::<32>();
    let (bottom, _) = bottom.as_chunks::<32>();
    let (top_y, _) = top_y.as_chunks_mut::<8>();
    let (bottom_y, _) = bottom_y.as_chunks_mut::<8>();
    let (cbcr, _) = cbcr.as_chunks_mut::<8>();
    for (((top, bottom), (top_y, bottom_y)), cbcr) in top.iter().zip(bottom).zip(top_y.iter_mut().zip(bottom_y)).zip(cbcr) {
        let top = unsafe { _mm256_loadu_si256(top.as_ptr().cast()) };
        let bottom = unsafe { _mm256_loadu_si256(bottom.as_ptr().cast()) };
        let (top_lo, top_hi) = (_mm256_unpacklo_epi8(top, zero), _mm256_unpackhi_epi8(top, zero));
        let (bottom_lo, bottom_hi) = (_mm256_unpacklo_epi8(bottom, zero), _mm256_unpackhi_epi8(bottom, zero));

        let y = _mm256_packus_epi32(luma(top_lo, top_hi), luma(bottom_lo, bottom_hi));
        let rows = _mm256_permute4x64_epi64::<0xd8>(y);
        let y = _mm256_packus_epi16(rows, rows);
        *top_y = _mm_cvtsi128_si64(_mm256_castsi256_si128(y)).to_le_bytes();
        *bottom_y = _mm_cvtsi128_si64(_mm256_extracti128_si256::<1>(y)).to_le_bytes();

        let uv = _mm256_hadd_epi32(chroma(top_lo, bottom_lo), chroma(top_hi, bottom_hi));
        let uv = _mm256_srli_epi32::<18>(_mm256_add_epi32(uv, uv_offset));
        let uv = _mm_packus_epi32(_mm256_castsi256_si128(uv), _mm256_extracti128_si256::<1>(uv));
        *cbcr = _mm_cvtsi128_si64(_mm_packus_epi16(uv, uv)).to_le_bytes();
    }
    top.len() * 8
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vnni")]
unsafe fn nv12_avx512(top: &[u8], bottom: &[u8], top_y: &mut [u8], bottom_y: &mut [u8], cbcr: &mut [u8]) -> usize {
    use std::arch::x86_64::*;
    let [yr, yg, yb] = TO_Y.map(|weight| weight / 2);
    let y_weights = [yb, yg, yr, 0];
    let high_y = _mm512_set1_epi32(i32::from_le_bytes(y_weights.map(|weight| ((weight + 128) >> 8) as u8)));
    let low_y = _mm512_set1_epi32(i32::from_le_bytes(y_weights.map(|weight| weight as u8)));
    let y_offset = _mm512_set1_epi32((16 << 15) + (1 << 14));
    let uv_offset = _mm512_set1_epi32((128 << 18) + (1 << 17));
    let [ur, ug, ub] = TO_CB.map(|weight| weight as i16);
    let [vr, vg, vb] = TO_CR.map(|weight| weight as i16);
    let uv_weights = _mm512_broadcast_i32x4(_mm_setr_epi16(ub, ug, ur, 0, vb, vg, vr, 0));
    let uv_order = _mm512_setr_epi32(0, 2, 16, 18, 4, 6, 20, 22, 8, 10, 24, 26, 12, 14, 28, 30);
    let zero = _mm512_setzero_si512();

    let luma = |src| {
        let high = _mm512_slli_epi32::<8>(_mm512_dpbusd_epi32(zero, src, high_y));
        let low = _mm512_dpbusd_epi32(y_offset, src, low_y);
        _mm512_cvtepi32_epi8(_mm512_srli_epi32::<15>(_mm512_add_epi32(high, low)))
    };
    let chroma = |columns| {
        let summed = _mm512_add_epi16(columns, _mm512_bsrli_epi128::<8>(columns));
        let partial = _mm512_madd_epi16(_mm512_unpacklo_epi64(summed, summed), uv_weights);
        _mm512_add_epi32(partial, _mm512_bsrli_epi128::<4>(partial))
    };

    let (top, _) = top.as_chunks::<64>();
    let (bottom, _) = bottom.as_chunks::<64>();
    let (top_y, _) = top_y.as_chunks_mut::<16>();
    let (bottom_y, _) = bottom_y.as_chunks_mut::<16>();
    let (cbcr, _) = cbcr.as_chunks_mut::<16>();
    for (((top, bottom), (top_y, bottom_y)), cbcr) in top.iter().zip(bottom).zip(top_y.iter_mut().zip(bottom_y)).zip(cbcr) {
        let top = unsafe { _mm512_loadu_si512(top.as_ptr().cast()) };
        let bottom = unsafe { _mm512_loadu_si512(bottom.as_ptr().cast()) };
        let lo = _mm512_add_epi16(_mm512_unpacklo_epi8(top, zero), _mm512_unpacklo_epi8(bottom, zero));
        let hi = _mm512_add_epi16(_mm512_unpackhi_epi8(top, zero), _mm512_unpackhi_epi8(bottom, zero));
        let uv = _mm512_permutex2var_epi32(chroma(lo), uv_order, chroma(hi));
        let uv = _mm512_cvtepi32_epi8(_mm512_srli_epi32::<18>(_mm512_add_epi32(uv, uv_offset)));
        unsafe {
            _mm_storeu_si128(top_y.as_mut_ptr().cast(), luma(top));
            _mm_storeu_si128(bottom_y.as_mut_ptr().cast(), luma(bottom));
            _mm_storeu_si128(cbcr.as_mut_ptr().cast(), uv);
        }
    }
    top.len() * 16
}

fn to_nv12(bgra: &[u8], width: usize, (w, h): (usize, usize), out: &mut [u8]) {
    let weighted = |[cr, cg, cb]: [i32; 3], [r, g, b]: [i32; 3]| cr * r + cg * g + cb * b;
    let y_of = |&[b, g, r, _]: &[u8; 4]| ((weighted(TO_Y, [r.into(), g.into(), b.into()]) + (16 << 16) + (1 << 15)) >> 16) as u8;
    let row = |y: usize| &bgra[y * width * 4..][..w * 4];
    #[cfg(target_arch = "x86_64")]
    let avx2 = w >= 8 && std::arch::is_x86_feature_detected!("avx2");
    #[cfg(target_arch = "x86_64")]
    let wide = w >= 16 && std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw") && std::arch::is_x86_feature_detected!("avx512vnni");
    let (threads, row_pairs) = crate::par::row_bands(h / 2, out.len());
    let (luma, chroma) = out.split_at_mut(w * h);
    let blocks = luma.chunks_mut(2 * w * row_pairs).zip(chroma.chunks_mut(w * row_pairs));
    crate::par::each_band(blocks, threads, |block, (luma, chroma)| {
        for (pair, (y, cbcr)) in luma.chunks_exact_mut(2 * w).zip(chroma.chunks_exact_mut(w)).enumerate() {
            let at = 2 * (block * row_pairs + pair);
            let (top, bottom) = (row(at), row(at + 1));
            let (top_y, bottom_y) = y.split_at_mut(w);
            #[cfg(target_arch = "x86_64")]
            let start = unsafe {
                let wide_end = if wide { nv12_avx512(top, bottom, top_y, bottom_y, cbcr) } else { 0 };
                if avx2 && w - wide_end >= 8 {
                    wide_end + nv12_avx2(&top[wide_end * 4..], &bottom[wide_end * 4..], &mut top_y[wide_end..], &mut bottom_y[wide_end..], &mut cbcr[wide_end..])
                } else {
                    wide_end
                }
            };
            #[cfg(not(target_arch = "x86_64"))]
            let start = 0;
            let (top, bottom) = (&top[start * 4..], &bottom[start * 4..]);
            for (dst, src) in [(&mut top_y[start..], top), (&mut bottom_y[start..], bottom)] {
                for (d, p) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *d = y_of(p);
                }
            }
            for ((d, t), b) in cbcr[start..].as_chunks_mut::<2>().0.iter_mut().zip(top.as_chunks::<8>().0).zip(bottom.as_chunks::<8>().0) {
                let sum = |i: usize| t[i] as i32 + t[i + 4] as i32 + b[i] as i32 + b[i + 4] as i32;
                let rgb = [sum(2), sum(1), sum(0)];
                *d = [TO_CB, TO_CR].map(|coefficients| ((weighted(coefficients, rgb) + (128 << 18) + (1 << 17)) >> 18) as u8);
            }
        }
    });
}
