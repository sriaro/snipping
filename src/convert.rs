use crate::anim::Stop;
use anyhow::{Context, Result, anyhow, bail};
use image::{ExtendedColorType, ImageEncoder};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::ffi::{OsString, c_void};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Cursor, Error, ErrorKind, Read, Seek, Write};
use std::io::SeekFrom;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::panic::{self, AssertUnwindSafe};
use std::path::{self, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{iter, mem, thread};
use windows::Win32::Foundation::*;
use windows::Win32::Security::{Isolation::*, *};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::SystemInformation::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::core::{PCWSTR, PWSTR};

pub(crate) const MAX_DECODE_SIDE: u32 = 65_535;
pub(crate) const MAX_DECODE_PIXELS: u64 = 128 * 1024 * 1024;
pub(crate) const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const JXL_ALLOC_LIMIT: usize = 1024 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const PNG_DECODER_BYTES: usize = 32 << 20;
const PNG_WORKING_BYTES: usize = 3 * PNG_DECODER_BYTES;

pub(crate) fn check_size(w: u32, h: u32) -> Result<()> {
    if w == 0 || h == 0 {
        bail!("the image is empty");
    }
    if w > MAX_DECODE_SIDE || h > MAX_DECODE_SIDE || w as u64 * h as u64 > MAX_DECODE_PIXELS {
        bail!("the image is too large to open ({w} x {h})");
    }
    Ok(())
}

fn guarded<T>(what: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(anyhow!("{what} failed (internal error)")))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Png,
    Jpeg,
    Webp,
    Gif,
    Ico,
}

impl Kind {
    pub const IMAGES: [Kind; 4] = [Kind::Png, Kind::Jpeg, Kind::Webp, Kind::Ico];
    pub const ANIMATIONS: [Kind; 2] = [Kind::Gif, Kind::Webp];

    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Png => ("png", "PNG"),
            Self::Jpeg => ("jpg", "JPEG"),
            Self::Webp => ("webp", "WebP"),
            Self::Gif => ("gif", "GIF"),
            Self::Ico => ("ico", "ICO"),
        }
    }

    pub fn ext(self) -> &'static str {
        self.names().0
    }

    pub fn label(self) -> &'static str {
        self.names().1
    }

    pub fn has_lossless_switch(self) -> bool {
        matches!(self, Kind::Webp)
    }

    pub fn has_quality(self) -> bool {
        matches!(self, Kind::Jpeg | Kind::Webp)
    }

    pub fn from_extension(ext: &str) -> Option<Kind> {
        if ext.eq_ignore_ascii_case("jpeg") || ext.eq_ignore_ascii_case("jfif") {
            return Some(Self::Jpeg);
        }
        Self::IMAGES.into_iter().chain([Self::Gif]).find(|kind| ext.eq_ignore_ascii_case(kind.ext()))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum PngLevel {
    Fast,
    Default,
    Best,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ResizeFilter {
    Lanczos,
    CatmullRom,
    Bilinear,
    Nearest,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ResizeMode {
    Percent(f32),
    Fit(u32, u32),
    Exact(u32, u32),
}

#[derive(Clone, PartialEq)]
pub struct Params {
    pub kind: Kind,
    pub lossless: bool,
    pub quality: u8,
    pub effort: u8,
    pub png_level: PngLevel,
    pub deep: bool,
    pub keep_profile: bool,
    pub animation: bool,
    pub gif_speed: u8,
    pub resize: Option<(ResizeMode, ResizeFilter)>,
    pub background: [u8; 3],
}

impl Params {
    pub fn new(kind: Kind) -> Self {
        let quality = match kind {
            Kind::Jpeg => 85,
            Kind::Webp => 80,
            _ => 90,
        };
        Self { kind, lossless: false, quality, effort: 5, png_level: PngLevel::Best, deep: true, keep_profile: true, animation: false, gif_speed: 10, resize: None, background: [255, 255, 255] }
    }
}

fn is_opaque(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.chunks(256).all(|block| block.iter().fold(255, |alpha, p| alpha & p[3]) == 255)
}

pub(crate) fn pixel_capacity<T>(len: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| anyhow!("not enough memory for the picture ({} MB needed)", len.saturating_mul(size_of::<T>()) >> 20))?;
    Ok(v)
}

pub(crate) fn pixel_buffer<T: Copy>(len: usize, fill: T) -> Result<Vec<T>> {
    let mut v = pixel_capacity(len)?;
    v.resize(len, fill);
    Ok(v)
}

pub(crate) fn copied_pixels<T: Copy>(rgba: &[T]) -> Result<Vec<T>> {
    let mut v = pixel_capacity(rgba.len())?;
    v.extend_from_slice(rgba);
    Ok(v)
}

fn rgb_of(rgba: &[u8], bg: [u8; 3]) -> Result<Vec<u8>> {
    map_pixels(rgba.as_chunks::<4>().0, |p| {
        let a = u32::from(p[3]);
        std::array::from_fn::<_, 3, _>(|k| ((u32::from(p[k]) * a + u32::from(bg[k]) * (255 - a) + 127) / 255) as u8)
    })
}

pub(crate) fn packed_rgb<T: Copy>(rgba: &[T]) -> Result<Vec<T>> {
    map_pixels(rgba.as_chunks::<4>().0, |[r, g, b, _]| [r, g, b])
}

fn opaque_rgb(rgba: &[u8]) -> Result<Option<Vec<u8>>> {
    is_opaque(rgba).then(|| packed_rgb(rgba)).transpose()
}

pub(crate) fn webp_config(p: &Params, w: u32, h: u32) -> Result<zenwebp::EncoderConfig> {
    use zenwebp::{EncoderConfig, LosslessConfig, LossyConfig};
    let method = p.effort.min(6);
    if !p.lossless && w.max(h) > 16383 {
        bail!("lossy WebP can't be larger than 16383 px (lossless can be 16384)");
    }
    if w.max(h) > 16384 {
        bail!("WebP can't be larger than 16384 px");
    }
    Ok(if p.lossless {
        EncoderConfig::Lossless(LosslessConfig::new().with_quality(100.0).with_method(method))
    } else {
        EncoderConfig::Lossy(LossyConfig::new().with_quality(f32::from(p.quality)).with_method(method))
    })
}

pub(crate) fn webp_pixels(rgba: &[u8]) -> Result<(Cow<'_, [u8]>, zenwebp::PixelLayout)> {
    Ok(match opaque_rgb(rgba)? {
        Some(rgb) => (Cow::Owned(rgb), zenwebp::PixelLayout::Rgb8),
        None => (Cow::Borrowed(rgba), zenwebp::PixelLayout::Rgba8),
    })
}

pub(crate) fn check_buffer<T>(w: u32, h: u32, rgba: &[T]) -> Result<()> {
    if w == 0 || h == 0 || rgba.len() as u128 != w as u128 * h as u128 * 4 {
        bail!("not a {w} x {h} RGBA image");
    }
    if w as u64 * h as u64 > MAX_DECODE_PIXELS {
        bail!("{w} x {h} is too large");
    }
    Ok(())
}

fn fit_size(w: u32, h: u32, bw: u32, bh: u32) -> (u32, u32) {
    let [w, h, bw, bh] = [w, h, bw, bh].map(|n| u64::from(n.max(1)));
    if h * bw <= w * bh {
        (bw as u32, ((h * bw + w / 2) / w).max(1) as u32)
    } else {
        (((w * bh + h / 2) / h).max(1) as u32, bh as u32)
    }
}

pub(crate) fn resized_size(w: u32, h: u32, mode: ResizeMode) -> (u32, u32) {
    match mode {
        ResizeMode::Percent(p) => (((w as f32 * p / 100.0).round() as u32).max(1), ((h as f32 * p / 100.0).round() as u32).max(1)),
        ResizeMode::Fit(bw, bh) => fit_size(w, h, bw, bh),
        ResizeMode::Exact(ew, eh) => (ew.max(1), eh.max(1)),
    }
}

pub(crate) fn check_resized(nw: u32, nh: u32) -> Result<()> {
    if nw > MAX_DECODE_SIDE || nh > MAX_DECODE_SIDE || nw as u64 * nh as u64 > MAX_DECODE_PIXELS {
        bail!("{nw} x {nh} is too large");
    }
    Ok(())
}

fn resize_alg(filter: ResizeFilter) -> fast_image_resize::ResizeAlg {
    use fast_image_resize::{FilterType, ResizeAlg};
    match filter {
        ResizeFilter::Lanczos => ResizeAlg::Convolution(FilterType::Lanczos3),
        ResizeFilter::CatmullRom => ResizeAlg::Convolution(FilterType::CatmullRom),
        ResizeFilter::Bilinear => ResizeAlg::Convolution(FilterType::Bilinear),
        ResizeFilter::Nearest => ResizeAlg::Nearest,
    }
}

pub(crate) fn png_options(level: PngLevel) -> (image::codecs::png::CompressionType, image::codecs::png::FilterType) {
    use image::codecs::png::{CompressionType, FilterType};
    match level {
        PngLevel::Fast => (CompressionType::Fast, FilterType::Sub),
        PngLevel::Default => (CompressionType::Default, FilterType::Adaptive),
        PngLevel::Best => (CompressionType::Best, FilterType::Adaptive),
    }
}

fn resize_err<E: std::fmt::Display>(e: E) -> anyhow::Error {
    anyhow!("resize: {e}")
}

pub fn resize(mut rgba: Vec<u8>, w: u32, h: u32, mode: ResizeMode, filter: ResizeFilter) -> Result<(Vec<u8>, u32, u32)> {
    let (nw, nh) = resize_pixels::<fast_image_resize::pixels::U8x4>(&mut rgba, w, h, mode, filter, |px| !is_opaque(px))?;
    Ok((rgba, nw, nh))
}

pub(crate) fn resize_pixels<P: fast_image_resize::PixelTrait>(
    px: &mut Vec<P::Component>, w: u32, h: u32, mode: ResizeMode, filter: ResizeFilter, has_alpha: impl FnOnce(&[P::Component]) -> bool,
) -> Result<(u32, u32)>
where
    P::Component: bytemuck::Pod + Default,
{
    use fast_image_resize::{IntoImageView, IntoImageViewMut, MulDiv, ResizeOptions, Resizer, images::Image};
    check_buffer(w, h, px)?;
    let (nw, nh) = resized_size(w, h, mode);
    if (nw, nh) == (w, h) {
        return Ok((w, h));
    }
    check_resized(nw, nh)?;
    let premultiply = filter != ResizeFilter::Nearest && has_alpha(px);
    let pt = || anyhow!("resize: pixel type");
    let mut out = pixel_buffer(nw as usize * nh as usize * 4, P::Component::default())?;
    let mut src = Image::from_slice_u8(w, h, bytemuck::cast_slice_mut(px), P::pixel_type()).map_err(resize_err)?;
    let mut dst = Image::from_slice_u8(nw, nh, bytemuck::cast_slice_mut(&mut out), P::pixel_type()).map_err(resize_err)?;
    let muldiv = MulDiv::default();
    if premultiply {
        muldiv.multiply_alpha_inplace_typed(&mut src.image_view_mut::<P>().ok_or_else(pt)?).map_err(resize_err)?;
    }
    let from = src.image_view::<P>().ok_or_else(pt)?;
    let mut to = dst.image_view_mut::<P>().ok_or_else(pt)?;
    Resizer::new().resize_typed(&from, &mut to, &ResizeOptions::new().resize_alg(resize_alg(filter)).use_alpha(false)).map_err(resize_err)?;
    if premultiply {
        muldiv.divide_alpha_inplace_typed(&mut to).map_err(resize_err)?;
    }
    drop((from, to));
    *px = out;
    Ok((nw, nh))
}

pub fn encode(p: &Params, w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    guarded("encoding", || {
        check_buffer(w, h, rgba)?;
        if let Some((mode, filter)) = p.resize {
            let (px, nw, nh) = resize(copied_pixels(rgba)?, w, h, mode, filter)?;
            return encode_exact(p, nw, nh, &px, None);
        }
        encode_exact(p, w, h, rgba, None)
    })
}

fn encode_exact(p: &Params, w: u32, h: u32, rgba: &[u8], icc: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match p.kind {
        Kind::Png => {
            let (level, filter) = png_options(p.png_level);
            let mut enc = image::codecs::png::PngEncoder::new_with_quality(&mut out, level, filter);
            if let Some(i) = icc {
                let _ = enc.set_icc_profile(i.to_vec());
            }
            if let Some(rgb) = opaque_rgb(rgba)? {
                enc.write_image(&rgb, w, h, ExtendedColorType::Rgb8)?;
            } else {
                enc.write_image(rgba, w, h, ExtendedColorType::Rgba8)?;
            }
        }
        Kind::Jpeg => {
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, p.quality.clamp(1, 100));
            if let Some(i) = icc {
                let _ = enc.set_icc_profile(i.to_vec());
            }
            enc.write_image(&rgb_of(rgba, p.background)?, w, h, ExtendedColorType::Rgb8)?;
        }
        Kind::Webp => {
            let config = webp_config(p, w, h)?;
            let (pixels, layout) = webp_pixels(rgba)?;
            let req = zenwebp::EncodeRequest::new(&config, &pixels, layout, w, h);
            let req = if let Some(i) = icc { req.with_icc_profile(i) } else { req };
            out = req.encode().map_err(|e| anyhow!("WebP: {e}"))?;
        }
        Kind::Gif => out = crate::anim::still_gif(p, w, h, rgba)?,
        Kind::Ico => {
            let (iw, ih, data) = if w > 256 || h > 256 {
                let (d, nw, nh) = resize(copied_pixels(rgba)?, w, h, ResizeMode::Fit(256, 256), ResizeFilter::Lanczos)?;
                (nw, nh, Cow::Owned(d))
            } else {
                (w, h, Cow::Borrowed(rgba))
            };
            image::codecs::ico::IcoEncoder::new(&mut out).write_image(&data, iw, ih, ExtendedColorType::Rgba8)?;
        }
    }
    Ok(out)
}

pub enum Decoded {
    Eight(Vec<u8>, u32, u32),
    Deep(crate::deep::Deep),
}

impl Decoded {
    pub fn into_8bit_keeping(self, keep: bool) -> Result<(Vec<u8>, u32, u32)> {
        Ok(match self {
            Decoded::Eight(px, w, h) => (px, w, h),
            Decoded::Deep(d) if keep && !d.is_hdr() => (crate::deep::reduce(&d.px)?, d.w, d.h),
            Decoded::Deep(d) => (crate::deep::to_8bit(&d)?, d.w, d.h),
        })
    }
}

pub struct Picture {
    pub px: Decoded,
    pub icc: Option<Vec<u8>>,
}

pub fn decode_srgb(path: &Path) -> Result<(Vec<u8>, u32, u32)> {
    guarded("decoding", || {
        let pic = decode_unguarded(path, &|| false)?;
        Ok(match (pic.px, pic.icc) {
            (Decoded::Eight(px, w, h), Some(icc)) => match crate::color::to_srgb_8(&px, w, &icc) {
                Ok(converted) => (converted, w, h),
                Err(_) => (px, w, h),
            },
            (Decoded::Deep(mut d), icc) => {
                d.icc = icc;
                (crate::deep::to_8bit(&d)?, d.w, d.h)
            }
            (px, _) => px.into_8bit_keeping(false)?,
        })
    })
}

#[derive(Clone, Copy)]
enum Reader {
    Webp,
    Raw,
    Heic,
    Jpeg2000,
    Psd,
    Svg,
    Avif,
    Jxl,
    Ico,
    Tiff,
    Image,
}

fn reader_from_extension(ext: &str) -> Option<Reader> {
    let lower = if ext.as_bytes().iter().any(u8::is_ascii_uppercase) { Cow::Owned(ext.to_ascii_lowercase()) } else { Cow::Borrowed(ext) };
    Some(match lower.as_ref() {
        "heic" | "heif" | "hif" => Reader::Heic,
        "jp2" | "j2k" | "j2c" | "jpc" => Reader::Jpeg2000,
        "svg" | "svgz" => Reader::Svg,
        "avif" => Reader::Avif,
        "jxl" => Reader::Jxl,
        "ico" => Reader::Ico,
        "tif" | "tiff" | "bmp" | "psd" | "apng" => Reader::Image,
        ext if Kind::from_extension(ext).is_some() => Reader::Image,
        ext if crate::readers::is_raw(ext) => Reader::Raw,
        _ => return None,
    })
}

fn reader_for(path: &Path, head: &[u8]) -> Reader {
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Reader::Webp;
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let brand = head.get(4..12).and_then(|header| header.strip_prefix(b"ftyp"));
    let avif = matches!(brand, Some(b"avif" | b"avis"));
    let heic = matches!(brand, Some(b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs" | b"mif1" | b"msf1"));
    match reader_from_extension(ext) {
        Some(Reader::Raw) => Reader::Raw,
        hint if !avif && !matches!(hint, Some(Reader::Avif)) && (heic || matches!(hint, Some(Reader::Heic))) => Reader::Heic,
        Some(Reader::Jpeg2000) => Reader::Jpeg2000,
        _ if head.starts_with(b"\0\0\0\x0cjP  ") || head.starts_with(&[0xFF, 0x4F, 0xFF, 0x51]) => Reader::Jpeg2000,
        _ if head.starts_with(b"8BPS") => Reader::Psd,
        Some(Reader::Svg) => Reader::Svg,
        hint if avif || matches!(hint, Some(Reader::Avif)) => Reader::Avif,
        Some(Reader::Jxl) => Reader::Jxl,
        _ if head.starts_with(&[0xFF, 0x0A]) || head.get(4..8) == Some(b"JXL ") => Reader::Jxl,
        Some(Reader::Ico) => Reader::Ico,
        _ if head.starts_with(&[0, 0, 1, 0]) => Reader::Ico,
        _ if matches!(head.get(..4), Some(b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+")) => Reader::Tiff,
        _ => Reader::Image,
    }
}

pub(crate) fn decode_clipboard(is_png: bool, data: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    guarded("decoding", || {
        let name = if is_png { "clipboard.png" } else { "clipboard.dib" };
        let Helped::Still(pic) = run_helper_input(Path::new(name), name, data, data.len() as u64, None, &|| false)? else {
            bail!("unexpected decoder answer");
        };
        Ok(match (pic.px, pic.icc) {
            (Decoded::Eight(px, w, h), Some(icc)) => match crate::color::to_srgb_8(&px, w, &icc) {
                Ok(converted) => (converted, w, h),
                Err(_) => (px, w, h),
            },
            (Decoded::Deep(mut d), icc) => {
                d.icc = icc;
                (crate::deep::to_8bit(&d)?, d.w, d.h)
            }
            (px, _) => px.into_8bit_keeping(false)?,
        })
    })
}

fn decode_clipboard_dib(bytes: &[u8]) -> Result<Picture> {
    use image::ImageDecoder;
    let decoder = image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(bytes))?;
    let (w, h) = decoder.dimensions();
    check_size(w, h)?;
    let size = decoder.total_bytes();
    if size > MAX_DECODE_BYTES {
        bail!("the image is too large to open ({w} x {h}, {} MB decoded)", size >> 20);
    }
    let img = image::DynamicImage::from_decoder(decoder)?;
    Ok(oriented_image(img, image::metadata::Orientation::NoTransforms, false, None))
}

fn decode_bytes(path: &Path, bytes: Vec<u8>) -> Result<Picture> {
    if IN_HELPER.load(Ordering::Relaxed) && path == Path::new("clipboard.dib") {
        let mut pic = decode_clipboard_dib(&bytes)?;
        pic.icc = crate::color::usable(pic.icc.take());
        return Ok(pic);
    }
    let plain = |(px, w, h)| Picture { px: Decoded::Eight(px, w, h), icc: None };
    let mut pic = match reader_for(path, &bytes) {
        Reader::Webp => decode_webp(&bytes)?,
        Reader::Raw => plain(crate::readers::raw(&bytes)?),
        Reader::Heic => crate::readers::heic_any(&bytes)?,
        Reader::Jpeg2000 => plain(crate::readers::jpeg2000(&bytes)?),
        Reader::Psd => plain(crate::readers::psd(&bytes)?),
        Reader::Svg => plain(crate::readers::svg(&bytes)?),
        Reader::Avif => decode_avif_any(&bytes)?,
        Reader::Jxl => decode_jxl(&bytes)?,
        Reader::Ico | Reader::Tiff | Reader::Image => decode_with_image(path, Cursor::new(bytes))?,
    };
    pic.icc = crate::color::usable(pic.icc.take());
    Ok(pic)
}

fn check_cancelled(stop: &Stop) -> Result<()> {
    if stop() { Err(crate::anim::Stopped.into()) } else { Ok(()) }
}

fn decode_unguarded(path: &Path, stop: &Stop) -> Result<Picture> {
    check_cancelled(stop)?;
    let Helped::Still(picture) = run_helper(path, None, stop)? else {
        bail!("unexpected decoder answer");
    };
    check_cancelled(stop)?;
    Ok(picture)
}

const HELPER_ARG: &str = "--decode-helper";
const HELPER_MEMORY: usize = 4 << 30;
const HELPER_TIMEOUT: Duration = Duration::from_secs(120);
const HELPER_PIPE: u32 = 1 << 20;
const HELPER_CONTAINER_SLOTS: u32 = 8;
const MAX_NAME_BYTES: usize = 4096;
const HELPER_BASE_POLICY: u64 = 1u64 << 32;
const HELPER_MITIGATION_POLICY: u64 = HELPER_BASE_POLICY | (1u64 << 52) | (1u64 << 56);

static IN_HELPER: AtomicBool = AtomicBool::new(false);
static CONTAINER_SLOT: Mutex<Option<ContainerSlot>> = Mutex::new(None);
static SPAWNING: Mutex<()> = Mutex::new(());

struct ContainerSlot {
    slot: u32,
    event: isize,
    users: usize,
}

struct Container(PSID);

fn container_name(slot: u32) -> Vec<u16> {
    crate::wide(format!("Snipping.Decoder.{slot}"))
}

fn acquire_container() -> Option<Container> {
    let mut state = crate::par::lock(&CONTAINER_SLOT);
    let slot = if let Some(active) = state.as_mut() {
        active.slot
    } else {
        let mut claimed = None;
        for i in 0..HELPER_CONTAINER_SLOTS {
            let name = crate::wide(format!("Local\\snipping-decoder-slot-{i}"));
            let Ok(event) = (unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }) else {
                continue;
            };
            if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
                claimed = Some((i, event));
                break;
            }
            unsafe {
                let _ = CloseHandle(event);
            }
        }
        let (slot, event) = claimed?;
        *state = Some(ContainerSlot { slot, event: event.0 as isize, users: 0 });
        slot
    };
    let name = container_name(slot);
    let sid = unsafe {
        match CreateAppContainerProfile(PCWSTR(name.as_ptr()), PCWSTR(name.as_ptr()), PCWSTR(name.as_ptr()), None) {
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => DeriveAppContainerSidFromAppContainerName(PCWSTR(name.as_ptr())),
            sid => sid,
        }
    };
    match sid {
        Ok(s) => {
            if let Some(active) = state.as_mut() {
                active.users += 1;
            }
            Some(Container(s))
        }
        Err(_) => {
            if state.as_ref().is_some_and(|active| active.users == 0)
                && let Some(empty) = state.take()
            {
                unsafe {
                    let _ = DeleteAppContainerProfile(PCWSTR(name.as_ptr()));
                    let _ = CloseHandle(HANDLE(empty.event as *mut c_void));
                }
            }
            None
        }
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let mut state = crate::par::lock(&CONTAINER_SLOT);
        unsafe { FreeSid(self.0) };
        if let Some(active) = state.as_mut() {
            active.users = active.users.saturating_sub(1);
            if active.users == 0 {
                let empty = state.take().unwrap();
                let name = container_name(empty.slot);
                unsafe {
                    let _ = DeleteAppContainerProfile(PCWSTR(name.as_ptr()));
                    let _ = CloseHandle(HANDLE(empty.event as *mut c_void));
                }
            }
        }
    }
}

#[repr(C)]
struct MandatoryLabel {
    label: TOKEN_MANDATORY_LABEL,
    sid: [u32; 17],
}

fn set_low_integrity(token: HANDLE) -> windows::core::Result<()> {
    unsafe {
        let mut buf = MandatoryLabel {
            label: TOKEN_MANDATORY_LABEL::default(),
            sid: [0u32; 17],
        };
        let mut size = size_of_val(&buf.sid) as u32;
        CreateWellKnownSid(WinLowLabelSid, None, Some(PSID(buf.sid.as_mut_ptr().cast())), &mut size)?;
        buf.label.Label = SID_AND_ATTRIBUTES { Sid: PSID(buf.sid.as_mut_ptr().cast()), Attributes: 0x20 };
        SetTokenInformation(
            token,
            TokenIntegrityLevel,
            (&buf as *const MandatoryLabel).cast(),
            size_of::<TOKEN_MANDATORY_LABEL>() as u32 + size,
        )
    }
}

fn token_is_low_or_below(token: HANDLE) -> bool {
    let mut buf = [0u64; 16];
    let mut needed = 0u32;
    let ok = unsafe {
        GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), size_of_val(&buf) as u32, &mut needed)
    }
    .is_ok();
    if !ok || (needed as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
        return false;
    }
    let label = unsafe { &*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()) };
    let sid = label.Label.Sid;
    if sid.0.is_null() {
        return false;
    }
    unsafe {
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return false;
        }
        let rid_ptr = GetSidSubAuthority(sid, u32::from(*count_ptr - 1));
        !rid_ptr.is_null() && *rid_ptr <= 0x1000
    }
}

fn create_restricted_low_token() -> windows::core::Result<OwnedHandle> {
    let mut cur = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT, &mut cur)? };
    let cur = unsafe { OwnedHandle::from_raw_handle(cur.0) };
    let mut restricted = HANDLE::default();
    unsafe { CreateRestrictedToken(HANDLE(cur.as_raw_handle()), DISABLE_MAX_PRIVILEGE | LUA_TOKEN, None, None, None, &mut restricted)? };
    let restricted = unsafe { OwnedHandle::from_raw_handle(restricted.0) };
    set_low_integrity(HANDLE(restricted.as_raw_handle()))?;
    Ok(restricted)
}

struct HelperJob(HANDLE);

impl Drop for HelperJob {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

enum Helped {
    Still(Picture),
    Anim(bool),
}

struct Spawned {
    process: OwnedHandle,
    input: File,
    output: File,
    job: HelperJob,
}

fn end_process(process: &OwnedHandle) {
    unsafe {
        let _ = TerminateProcess(HANDLE(process.as_raw_handle()), 1);
        WaitForSingleObject(HANDLE(process.as_raw_handle()), INFINITE);
    }
}

fn with_fallback_policies<T>(mut spawn: impl FnMut(u64) -> windows::core::Result<T>) -> windows::core::Result<T> {
    let mut last = spawn(HELPER_MITIGATION_POLICY);
    for policy in [HELPER_BASE_POLICY, 0] {
        if !last.as_ref().is_err_and(|e| matches!(e.code().0 as u32, 0x8007_0005 | 0x8007_0057 | 0x8007_0032)) {
            break;
        }
        last = spawn(policy);
    }
    last
}

fn spawn_helper(animation: bool, container: Option<&Container>) -> Result<Spawned> {
    let exe = std::env::current_exe().context("can't find Snipping.exe")?;
    let app = crate::wide(&exe);
    let line: Vec<u16> = iter::once(u16::from(b'"'))
        .chain(exe.as_os_str().encode_wide())
        .chain(format!("\" {HELPER_ARG}{}", if animation { " --anim" } else { "" }).encode_utf16())
        .chain([0])
        .collect();
    let pipe = || -> Result<(OwnedHandle, OwnedHandle)> {
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        unsafe {
            CreatePipe(&mut read, &mut write, None, HELPER_PIPE).context("can't start the decoder")?;
            Ok((OwnedHandle::from_raw_handle(read.0), OwnedHandle::from_raw_handle(write.0)))
        }
    };
    let (child_in, input) = pipe()?;
    let (output, child_out) = pipe()?;
    let restricted_token = if container.is_none() {
        Some(create_restricted_low_token().context("can't start the decoder safely")?)
    } else {
        None
    };
    let spawning = crate::par::lock(&SPAWNING);
    let inheritable = |h: &OwnedHandle| -> Result<OwnedHandle> {
        let mut copy = HANDLE::default();
        unsafe {
            DuplicateHandle(GetCurrentProcess(), HANDLE(h.as_raw_handle()), GetCurrentProcess(), &mut copy, 0, true, DUPLICATE_SAME_ACCESS).context("can't start the decoder")?;
            Ok(OwnedHandle::from_raw_handle(copy.0))
        }
    };
    let handles = [inheritable(&child_in)?, inheritable(&child_out)?];
    let raw = handles.each_ref().map(|h| HANDLE(h.as_raw_handle()));
    let capabilities = SECURITY_CAPABILITIES { AppContainerSid: container.map(|c| c.0).unwrap_or_default(), ..Default::default() };
    let build_and_spawn = |mitigation: u64| -> windows::core::Result<PROCESS_INFORMATION> {
        let count = 1 + u32::from(container.is_some()) + u32::from(mitigation != 0);
        let mut size = 0usize;
        let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &mut size) };
        let mut storage = vec![0u64; size.div_ceil(8).max(1)];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        unsafe { InitializeProcThreadAttributeList(Some(list), count, None, &mut size)? };
        let res = (|| unsafe {
            UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, Some(raw.as_ptr().cast()), size_of_val(&raw), None, None)?;
            if container.is_some() {
                UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize, Some((&capabilities as *const SECURITY_CAPABILITIES).cast()), size_of::<SECURITY_CAPABILITIES>(), None, None)?;
            }
            if mitigation != 0 {
                UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize, Some((&mitigation as *const u64).cast()), size_of::<u64>(), None, None)?;
            }
            let info = STARTUPINFOEXW {
                StartupInfo: STARTUPINFOW { cb: size_of::<STARTUPINFOEXW>() as u32, dwFlags: STARTF_USESTDHANDLES, hStdInput: raw[0], hStdOutput: raw[1], ..Default::default() },
                lpAttributeList: list,
            };
            let mut process = PROCESS_INFORMATION::default();
            let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_NO_WINDOW;
            let mut cmd = line.clone();
            if let Some(token) = &restricted_token {
                CreateProcessAsUserW(
                    Some(HANDLE(token.as_raw_handle())),
                    PCWSTR(app.as_ptr()),
                    Some(PWSTR(cmd.as_mut_ptr())),
                    None,
                    None,
                    true,
                    flags,
                    None,
                    PCWSTR::null(),
                    &info.StartupInfo,
                    &mut process,
                )?;
            } else {
                CreateProcessW(
                    PCWSTR(app.as_ptr()),
                    Some(PWSTR(cmd.as_mut_ptr())),
                    None,
                    None,
                    true,
                    flags,
                    None,
                    PCWSTR::null(),
                    &info.StartupInfo,
                    &mut process,
                )?;
            }
            windows::core::Result::Ok(process)
        })();
        unsafe { DeleteProcThreadAttributeList(list) };
        res
    };
    let created = with_fallback_policies(build_and_spawn);
    drop(handles);
    drop(spawning);
    drop((child_in, child_out));
    let created = created.context("can't start the decoder")?;
    let (process, thread) = unsafe { (OwnedHandle::from_raw_handle(created.hProcess.0), OwnedHandle::from_raw_handle(created.hThread.0)) };
    let Some(job) = (unsafe {
        CreateJobObjectW(None, PCWSTR::null()).ok().map(HelperJob).filter(|job| {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.BasicLimitInformation.ActiveProcessLimit = 1;
            info.ProcessMemoryLimit = HELPER_MEMORY;
            let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
                    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                    | JOB_OBJECT_UILIMIT_EXITWINDOWS
                    | JOB_OBJECT_UILIMIT_GLOBALATOMS
                    | JOB_OBJECT_UILIMIT_HANDLES
                    | JOB_OBJECT_UILIMIT_READCLIPBOARD
                    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
            };
            let set = |class, ptr: *const c_void, sz| SetInformationJobObject(job.0, class, ptr, sz).is_ok();
            set(JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, size_of_val(&info) as u32)
                && set(JobObjectBasicUIRestrictions, &ui as *const _ as *const c_void, size_of_val(&ui) as u32)
                && AssignProcessToJobObject(job.0, HANDLE(process.as_raw_handle())).is_ok()
        })
    }) else {
        end_process(&process);
        bail!("can't start the decoder safely");
    };
    if unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) } == u32::MAX {
        end_process(&process);
        bail!("can't start the decoder");
    }
    Ok(Spawned { process, input: input.into(), output: output.into(), job })
}

fn run_helper(path: &Path, anim: Option<&mut dyn crate::anim::Sink>, stop: &Stop) -> Result<Helped> {
    let file = File::open(path).with_context(|| format!("can't read {}", path.display()))?;
    let len = file.metadata().with_context(|| format!("can't read {}", path.display()))?.len();
    if len > MAX_FILE_BYTES {
        bail!("the file is too large to open ({} MB)", len >> 20);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    run_helper_input(path, &name, BufReader::with_capacity(HELPER_PIPE as usize, file), len, anim, stop)
}

fn run_helper_input(path: &Path, name: &str, source: impl Read, len: u64, anim: Option<&mut dyn crate::anim::Sink>, stop: &Stop) -> Result<Helped> {
    let mut container = acquire_container();
    let spawned = match spawn_helper(anim.is_some(), container.as_ref()) {
        Err(_) if container.is_some() => {
            container = None;
            spawn_helper(anim.is_some(), None)
        }
        spawned => spawned,
    };
    let Spawned { process, mut input, mut output, job } = spawned?;
    let (clock, ticks) = mpsc::channel::<bool>();
    let handle = process.as_raw_handle() as isize;
    let result = thread::scope(|s| {
        let watchdog = s.spawn(move || {
            let mut since = Some(Instant::now());
            loop {
                if stop() || since.is_some_and(|t| t.elapsed() >= HELPER_TIMEOUT) {
                    unsafe {
                        let _ = TerminateProcess(HANDLE(handle as *mut _), 1);
                    }
                    return;
                }
                match ticks.recv_timeout(WATCH_STEP.min(HELPER_TIMEOUT)) {
                    Ok(waiting) => since = waiting.then(Instant::now),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        let sent = (|| -> io::Result<()> {
            let name = &name.as_bytes()[..name.len().min(MAX_NAME_BYTES)];
            input.write_all(&(name.len() as u32).to_le_bytes())?;
            input.write_all(name)?;
            input.write_all(&len.to_le_bytes())?;
            if io::copy(&mut source.take(len), &mut input)? != len {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            Ok(())
        })();
        drop(input);
        let answer = read_answer(&mut output, anim, &|waiting| {
            let _ = clock.send(waiting);
        });
        let result = match sent {
            Err(e) if answer.is_err() && e.kind() != ErrorKind::BrokenPipe => Err(anyhow::Error::new(e).context(format!("can't read {}", path.display()))),
            _ => answer,
        };
        drop(output);
        if result.is_err() {
            end_process(&process);
        } else {
            unsafe {
                WaitForSingleObject(HANDLE(handle as *mut _), INFINITE);
            }
        }
        drop(clock);
        let _ = watchdog.join();
        result
    });
    drop(process);
    drop(job);
    drop(container);
    match result {
        Err(_) if stop() => Err(crate::anim::Stopped.into()),
        result => result,
    }
}

const WATCH_STEP: Duration = Duration::from_millis(100);

fn missing_decoder_answer() -> anyhow::Error {
    anyhow!("couldn't read the file (it is damaged, too large, or not supported)")
}

fn read_exact_err<const N: usize>(r: &mut impl Read, msg: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    r.read_exact(&mut bytes).map_err(|_| anyhow!("{msg}"))?;
    Ok(bytes)
}

fn read_answer_array<const N: usize>(out: &mut impl Read) -> Result<[u8; N]> {
    read_exact_err(out, "couldn't read the file (it is damaged, too large, or not supported)")
}

fn read_answer_data<T: bytemuck::Pod + Default>(out: &mut impl Read, len: usize) -> Result<Vec<T>> {
    let mut values = pixel_buffer(len, T::default())?;
    out.read_exact(bytemuck::cast_slice_mut(&mut values)).map_err(|_| missing_decoder_answer())?;
    Ok(values)
}

fn read_answer<R: Read>(out: &mut R, anim: Option<&mut dyn crate::anim::Sink>, clock: &dyn Fn(bool)) -> Result<Helped> {
    let message = |out: &mut R| {
        let mut msg = Vec::new();
        let _ = out.by_ref().take(4096).read_to_end(&mut msg);
        match String::from_utf8_lossy(&msg).trim() {
            "" => missing_decoder_answer(),
            msg => anyhow!("{msg}"),
        }
    };
    let u32_at = |out: &mut R| read_answer_array(out).map(u32::from_le_bytes);
    let read_icc = |out: &mut R| {
        let n = u32_at(out)? as usize;
        if n > 8 << 20 {
            bail!("the colour profile is too large");
        }
        (n != 0).then(|| read_answer_data(out, n)).transpose()
    };
    let tag = read_answer_array::<2>(out)?;
    match &tag {
        b"OK" | b"D6" => {
            let (w, h) = (u32_at(out)?, u32_at(out)?);
            check_size(w, h)?;
            let len = w as usize * h as usize * 4;
            let (px, icc) = if &tag == b"OK" {
                (Decoded::Eight(read_answer_data(out, len)?, w, h), read_icc(out)?)
            } else {
                if w as u64 * h as u64 * 8 > MAX_DECODE_BYTES {
                    bail!("the image is too large to open at 16 bits ({w} x {h})");
                }
                let [cp, tc] = read_answer_array(out)?;
                let data = read_answer_data(out, len)?;
                let icc = read_icc(out)?;
                (Decoded::Deep(crate::deep::from_rgba16(data, w, h, cp, tc)), icc)
            };
            Ok(Helped::Still(Picture { px, icc }))
        }
        b"NA" => Ok(Helped::Anim(false)),
        b"A3" => {
            let Some(sink) = anim else { bail!("unexpected decoder answer") };
            let (w, h, plays) = (u32_at(out)?, u32_at(out)?, u32_at(out)?);
            crate::anim::check(w, h, 0)?;
            clock(false);
            let started = sink.start(w, h, plays);
            clock(true);
            started?;
            let mut frames = 0;
            loop {
                match &read_answer_array::<2>(out)? {
                    b"FR" => {
                        frames += 1;
                        crate::anim::check(w, h, frames)?;
                        let ms = u32_at(out)?;
                        let px = read_answer_data(out, w as usize * h as usize * 4)?;
                        clock(false);
                        sink.frame(px, ms)?;
                        clock(true);
                    }
                    b"EN" if frames >= 2 => return Ok(Helped::Anim(true)),
                    b"EN" => return Err(missing_decoder_answer()),
                    b"ER" => return Err(message(out)),
                    _ => bail!("unexpected decoder answer"),
                }
            }
        }
        b"ER" => Err(message(out)),
        _ => bail!("unexpected decoder answer"),
    }
}

pub(crate) fn decode_animation(path: &Path, sink: &mut dyn crate::anim::Sink, stop: &Stop) -> Result<bool> {
    match run_helper(path, Some(sink), stop)? {
        Helped::Anim(a) => Ok(a),
        Helped::Still(_) => bail!("unexpected decoder answer"),
    }
}

fn write_answer(out: &mut impl Write, tag: &[u8; 2], fields: &[u32], parts: &[&[u8]]) -> io::Result<()> {
    out.write_all(tag)?;
    for value in fields {
        out.write_all(&value.to_le_bytes())?;
    }
    parts.iter().try_for_each(|part| out.write_all(part))
}

fn write_decoder_error(out: &mut impl Write, error: impl std::fmt::Display) -> io::Result<()> {
    out.write_all(b"ER")?;
    write!(out, "{error:#}")
}

struct FrameSender<'a, W: Write> {
    out: &'a mut W,
    size: usize,
}

impl<W: Write> crate::anim::Sink for FrameSender<'_, W> {
    fn start(&mut self, w: u32, h: u32, plays: u32) -> Result<()> {
        self.size = w as usize * h as usize * 4;
        write_answer(self.out, b"A3", &[w, h, plays], &[])?;
        Ok(())
    }

    fn frame(&mut self, rgba: Vec<u8>, ms: u32) -> Result<()> {
        if rgba.len() != self.size {
            bail!("the animation's frames don't match its size");
        }
        write_answer(self.out, b"FR", &[ms], &[&rgba])?;
        self.out.flush()?;
        Ok(())
    }
}

pub fn run_decode_helper(args: &[OsString]) -> Option<i32> {
    if args.get(1).and_then(|a| a.to_str()) != Some(HELPER_ARG) {
        return None;
    }
    let animation = args.get(2).and_then(|a| a.to_str()) == Some("--anim");
    IN_HELPER.store(true, Ordering::Relaxed);
    crate::par::lower_priority();
    let main = thread::current().id();
    let logged = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        logged(info);
        if thread::current().id() != main {
            unsafe {
                let _ = TerminateProcess(GetCurrentProcess(), 3);
            }
        }
    }));
    let mut out = BufWriter::with_capacity(1 << 20, io::stdout().lock());
    let container = unsafe {
        let (mut token, mut is, mut size) = (HANDLE::default(), 0u32, 0u32);
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_ok()
            && {
                let read = GetTokenInformation(token, TokenIsAppContainer, Some((&mut is as *mut u32).cast()), size_of::<u32>() as u32, &mut size);
                let _ = CloseHandle(token);
                read.is_ok() && is != 0
            }
    };
    if !container {
        let low: windows::core::Result<()> = unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_DEFAULT | TOKEN_QUERY, &mut token).and_then(|()| {
                let res = if token_is_low_or_below(token) {
                    Ok(())
                } else {
                    set_low_integrity(token)
                };
                let _ = CloseHandle(token);
                res
            })
        };
        if let Err(e) = low {
            let _ = write_decoder_error(&mut out, format_args!("can't start the decoder safely: {e}")).and_then(|()| out.flush());
            return Some(4);
        }
    }
    let input = (|| -> Result<(PathBuf, Vec<u8>)> {
        const TRUNC: &str = "the decoder didn't get the whole file";
        let mut stdin = io::stdin().lock();
        let n = u32::from_le_bytes(read_exact_err(&mut stdin, TRUNC)?) as usize;
        if n > MAX_NAME_BYTES {
            bail!("unexpected decoder input");
        }
        let mut name = vec![0u8; n];
        stdin.read_exact(&mut name).map_err(|_| anyhow!("{TRUNC}"))?;
        let len = u64::from_le_bytes(read_exact_err(&mut stdin, TRUNC)?);
        if len > MAX_FILE_BYTES {
            bail!("the file is too large to open ({} MB)", len >> 20);
        }
        let mut bytes = pixel_buffer(len as usize, 0u8)?;
        stdin.read_exact(&mut bytes).map_err(|_| anyhow!("{TRUNC}"))?;
        Ok((PathBuf::from(String::from_utf8_lossy(&name).into_owned()), bytes))
    })();
    let written = match input {
        Err(e) => write_decoder_error(&mut out, e),
        Ok((_, bytes)) if animation => match crate::anim::decode_bytes(&bytes, &mut FrameSender { out: &mut out, size: 0 }) {
            Ok(false) => out.write_all(b"NA"),
            Ok(true) => out.write_all(b"EN"),
            Err(e) => write_decoder_error(&mut out, e),
        },
        Ok((name, bytes)) => {
            let decoded = guarded("decoding", || decode_bytes(&name, bytes)).and_then(|pic| match pic.px {
                Decoded::Deep(mut deep) if deep.w as u64 * deep.h as u64 * 8 > MAX_DECODE_BYTES => {
                    let icc = pic.icc.filter(|_| !deep.is_hdr());
                    deep.icc = icc.clone();
                    let (px, w, h) = Decoded::Deep(deep).into_8bit_keeping(icc.is_some())?;
                    Ok(Picture { px: Decoded::Eight(px, w, h), icc })
                }
                _ => Ok(pic),
            });
            match decoded {
                Ok(Picture { px, icc }) => (|| -> io::Result<()> {
                    match px {
                        Decoded::Eight(px, w, h) => write_answer(&mut out, b"OK", &[w, h], &[&px])?,
                        Decoded::Deep(d) => write_answer(&mut out, b"D6", &[d.w, d.h], &[&[d.cp, d.tc], bytemuck::cast_slice(&d.px)])?,
                    }
                    out.write_all(&icc.as_ref().map_or(0, |b| b.len() as u32).to_le_bytes())?;
                    icc.as_deref().map_or(Ok(()), |b| out.write_all(b))
                })(),
                Err(e) => write_decoder_error(&mut out, e),
            }
        }
    };
    Some(if written.and_then(|()| out.flush()).is_ok() { 0 } else { 1 })
}

pub fn can_read(ext: &str) -> bool {
    reader_from_extension(ext).is_some()
}

pub(crate) fn image_format_allowed(format: Option<image::ImageFormat>) -> bool {
    use image::ImageFormat::{Bmp, Gif, Ico, Jpeg, Png, Tiff, WebP};
    matches!(format, Some(Png | Jpeg | Gif | Bmp | Tiff | Ico | WebP))
}

struct IcoEntry {
    width: u32,
    height: u32,
    length: u32,
    offset: u32,
}

fn ico_entry(r: &mut impl Read) -> Option<IcoEntry> {
    let mut head = [0u8; 6];
    r.read_exact(&mut head).ok()?;
    if head[..2] != [0, 0] || u16::from_le_bytes([head[2], head[3]]) != 1 {
        return None;
    }
    let count = u16::from_le_bytes([head[4], head[5]]);
    let (mut best, mut best_rank) = (None, 0);
    let mut entry = [0u8; 16];
    for remaining in (0..count).rev() {
        r.read_exact(&mut entry).ok()?;
        let width = if entry[0] == 0 { 256u32 } else { u32::from(entry[0]) };
        let height = if entry[1] == 0 { 256u32 } else { u32::from(entry[1]) };
        let bits = u16::from_le_bytes([entry[6], entry[7]]);
        if u16::from_le_bytes([entry[4], entry[5]]) > 256 || bits > 256 {
            return None;
        }
        let picture_rank = u32::from(bits) * (256 * 256) + width * height;
        let rank = picture_rank * 2 + u32::from(remaining == 0);
        if rank > best_rank {
            let length = u32::from_le_bytes(entry[8..12].try_into().unwrap());
            let offset = u32::from_le_bytes(entry[12..].try_into().unwrap());
            best_rank = rank;
            best = Some(IcoEntry { width, height, length, offset });
        }
    }
    best
}

pub(crate) fn ico_size<R: Read + Seek>(r: &mut R) -> Option<(u32, u32)> {
    let IcoEntry { width: w, height: h, offset, .. } = ico_entry(r)?;
    if w < 256 && h < 256 {
        return Some((w, h));
    }
    let mut own = Vec::new();
    r.seek(SeekFrom::Start(u64::from(offset))).ok()?;
    r.take(24).read_to_end(&mut own).ok()?;
    let be = |i: usize| own.get(i..i + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let le = |i: usize| own.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let le16 = |i: usize| own.get(i..i + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    if own.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        if own.get(12..16) != Some(&b"IHDR"[..]) {
            return None;
        }
        return Some((w.max(be(16)?), h.max(be(20)?)));
    }
    match le(0)? {
        12 => Some((w.max(le16(4)?), h.max(le16(6)? / 2))),
        n if n >= 40 => Some((w.max((le(4)? as i32).unsigned_abs()), h.max((le(8)? as i32).unsigned_abs() / 2))),
        _ => None,
    }
}

pub(crate) struct PngImage<R: BufRead + Seek> {
    reader: png::Reader<R>,
    color: image::ColorType,
    keep_metadata: bool,
}

pub(crate) fn png_decoder<R: BufRead + Seek>(r: R) -> Result<PngImage<R>> {
    use image::ColorType;
    let mut decoder = png::Decoder::new_with_limits(r, png::Limits { bytes: PNG_DECODER_BYTES });
    decoder.set_ignore_text_chunk(true);
    let info = decoder.read_header_info()?;
    check_size(info.width, info.height)?;
    decoder.set_transformations(png::Transformations::EXPAND);
    let reader = decoder.read_info()?;
    let color = match reader.output_color_type() {
        (png::ColorType::Grayscale, png::BitDepth::Eight) => ColorType::L8,
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => ColorType::La8,
        (png::ColorType::Rgb, png::BitDepth::Eight) => ColorType::Rgb8,
        (png::ColorType::Rgba, png::BitDepth::Eight) => ColorType::Rgba8,
        (png::ColorType::Grayscale, png::BitDepth::Sixteen) => ColorType::L16,
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Sixteen) => ColorType::La16,
        (png::ColorType::Rgb, png::BitDepth::Sixteen) => ColorType::Rgb16,
        (png::ColorType::Rgba, png::BitDepth::Sixteen) => ColorType::Rgba16,
        _ => bail!("unsupported PNG colour type"),
    };
    Ok(PngImage { reader, color, keep_metadata: true })
}

impl<R: BufRead + Seek> image::ImageDecoder for PngImage<R> {
    fn dimensions(&self) -> (u32, u32) {
        self.reader.info().size()
    }

    fn color_type(&self) -> image::ColorType {
        self.color
    }

    fn icc_profile(&mut self) -> image::ImageResult<Option<Vec<u8>>> {
        if !self.keep_metadata {
            return Ok(None);
        }
        Ok(self.reader.info().icc_profile.as_ref().filter(|icc| icc.len() <= crate::color::MAX_ICC).map(|icc| icc.to_vec()))
    }

    fn orientation(&mut self) -> image::ImageResult<image::metadata::Orientation> {
        use image::metadata::Orientation;
        if !self.keep_metadata {
            return Ok(Orientation::NoTransforms);
        }
        Ok(self.reader.info().exif_metadata.as_deref().and_then(Orientation::from_exif_chunk).unwrap_or(Orientation::NoTransforms))
    }

    fn read_image(mut self, buf: &mut [u8]) -> image::ImageResult<()> {
        if buf.len() as u64 != self.total_bytes() {
            return Err(image::ImageError::IoError(Error::new(ErrorKind::InvalidData, "PNG buffer size mismatch")));
        }
        self.reader.next_frame(buf).map_err(|e| image::ImageError::Decoding(image::error::DecodingError::new(image::ImageFormat::Png.into(), e)))?;
        if self.color.bytes_per_pixel() / self.color.channel_count() == 2 {
            for sample in buf.as_chunks_mut::<2>().0 {
                *sample = u16::from_be_bytes(*sample).to_ne_bytes();
            }
        }
        Ok(())
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> image::ImageResult<()> {
        (*self).read_image(buf)
    }
}

fn decode_with_image<R: BufRead + Seek + 'static>(path: &Path, r: R) -> Result<Picture> {
    use image::{ColorType, ImageDecoder, ImageFormat, ImageReader, Limits};
    let unreadable = || format!("can't read {}", path.display());
    let mut reader = ImageReader::new(r);
    if let Ok(format) = ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    let mut reader = reader.with_guessed_format().with_context(unreadable)?;
    let format = reader.format().filter(|&f| image_format_allowed(Some(f)))
        .with_context(|| format!("{} is not a picture format Snipping reads", path.display()))?;
    match format {
        ImageFormat::WebP => bail!("can't read {}: the file isn't a valid WebP picture", path.display()),
        ImageFormat::Ico | ImageFormat::Tiff if !IN_HELPER.load(Ordering::Relaxed) =>
            bail!("can't read {}: the file changed while it was being read", path.display()),
        _ => {}
    }
    let mut decoder: Box<dyn ImageDecoder> = match format {
        ImageFormat::Png => png_decoder(reader.into_inner()).map(|decoder| Box::new(decoder) as _),
        ImageFormat::Ico => (|| -> Result<Box<dyn ImageDecoder>> {
            let mut r = reader.into_inner();
            let entry = ico_entry(&mut r).context("invalid ICO directory")?;
            r.seek(SeekFrom::Start(u64::from(entry.offset)))?;
            let mut signature = [0; 8];
            r.read_exact(&mut signature)?;
            if &signature == b"\x89PNG\r\n\x1a\n" {
                if entry.length < 8 {
                    bail!("ICO PNG entry is shorter than its header");
                }
                r.seek(SeekFrom::Start(u64::from(entry.offset)))?;
                let mut decoder = png_decoder(r)?;
                let (w, h) = decoder.dimensions();
                if (w.min(256), h.min(256)) != (entry.width, entry.height) || decoder.color_type() != ColorType::Rgba8 {
                    bail!("ICO PNG entry does not match its directory or is not RGBA");
                }
                decoder.keep_metadata = false;
                Ok(Box::new(decoder))
            } else {
                r.rewind()?;
                Ok(Box::new(image::codecs::ico::IcoDecoder::new(r)?))
            }
        })(),
        _ => {
            let mut limits = Limits::default();
            limits.max_image_width = Some(MAX_DECODE_SIDE);
            limits.max_image_height = Some(MAX_DECODE_SIDE);
            reader.limits(limits);
            reader.into_decoder().map(|decoder| Box::new(decoder) as _).map_err(Into::into)
        }
    }.with_context(unreadable)?;
    let (w, h) = decoder.dimensions();
    check_size(w, h)?;
    let size = decoder.total_bytes();
    if size > MAX_DECODE_BYTES {
        bail!("the image is too large to open ({w} x {h}, {} MB decoded)", size >> 20);
    }
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let deep = matches!(decoder.color_type(), ColorType::L16 | ColorType::La16 | ColorType::Rgb16 | ColorType::Rgba16)
        && w as u64 * h as u64 * 8 <= MAX_DECODE_BYTES;
    let icc = decoder.icc_profile().ok().flatten();
    let img = image::DynamicImage::from_decoder(decoder).with_context(unreadable)?;
    Ok(oriented_image(img, orientation, deep, icc))
}

fn oriented_image(mut img: image::DynamicImage, orientation: image::metadata::Orientation, deep: bool, icc: Option<Vec<u8>>) -> Picture {
    img.apply_orientation(orientation);
    let (w, h) = (img.width(), img.height());
    let px = if deep {
        Decoded::Deep(crate::deep::from_rgba16(img.into_rgba16().into_raw(), w, h, 0, 0))
    } else {
        Decoded::Eight(img.into_rgba8().into_raw(), w, h)
    };
    Picture { px, icc }
}

fn decode_webp(bytes: &[u8]) -> Result<Picture> {
    if let Some((w, h, _)) = crate::anim::webp_layout(bytes)? {
        check_size(w, h)?;
    }
    let mut decoder = zenwebp::WebPDecoder::build(bytes).map_err(|e| anyhow!("WebP: {e}"))?;
    let (w, h) = decoder.dimensions();
    check_size(w, h)?;
    let zenwebp::ImageInfo { icc_profile: icc, orientation, .. } = decoder.info();
    let size = decoder.output_buffer_size().context("WebP: image buffer is too large")?;
    let mut px = pixel_buffer(size, 0u8)?;
    decoder.read_image(&mut px).map_err(|e| anyhow!("WebP: {e}"))?;
    if !decoder.has_alpha() {
        px = map_pixels(px.as_chunks::<3>().0, |[r, g, b]| [r, g, b, 255])?;
    }
    if let Some(o) = orientation.and_then(|o| image::metadata::Orientation::from_exif(o.to_exif()))
        && o != image::metadata::Orientation::NoTransforms
    {
        let rgba = image::RgbaImage::from_raw(w, h, px).context("WebP: unexpected pixel data")?;
        return Ok(oriented_image(image::DynamicImage::ImageRgba8(rgba), o, false, icc));
    }
    Ok(Picture { px: Decoded::Eight(px, w, h), icc })
}

fn decode_avif_any(bytes: &[u8]) -> Result<Picture> {
    let config = zenavif::DecoderConfig::new().threads(1).frame_size_limit(MAX_DECODE_PIXELS.min(u32::MAX as u64) as u32);
    let mut dec = zenavif::ManagedAvifDecoder::new(bytes, &config).map_err(|e| anyhow!("AVIF: {e}"))?;
    let (img, mut info) = dec.decode_full(&zenavif::Unstoppable).map_err(|e| anyhow!("AVIF: {e}"))?;
    let (cp, tc) = (info.color_primaries.0, info.transfer_characteristics.0);
    let mut icc = info.icc_profile.take();
    if info.bit_depth <= 8 && !matches!(tc, 16 | 18) {
        icc = icc.or_else(|| crate::color::from_cicp(cp, tc));
    } else {
        let (w, h) = (img.width(), img.height());
        check_size(w, h)?;
        let rgba = match avif_rgba(&img, u16::MAX, |v: u16| v)? {
            Some(px) => Some(px),
            None => avif_rgba(&img, u16::MAX, |v: u8| u16::from(v) * 257)?,
        };
        if let Some(rgba) = rgba {
            let (px, w, h) = avif_transformed(rgba, w, h, &info)?;
            return Ok(Picture { px: Decoded::Deep(crate::deep::from_rgba16(px, w, h, cp, tc)), icc });
        }
    }
    let (px, w, h) = pixels_to_rgba8(&img)?;
    let (px, w, h) = avif_transformed(px, w, h, &info)?;
    Ok(Picture { px: Decoded::Eight(px, w, h), icc })
}

fn avif_transformed<T: Copy>(mut px: Vec<T>, w: u32, h: u32, info: &zenavif::ImageInfo) -> Result<(Vec<T>, u32, u32)> {
    let (w, h) = (w as usize, h as usize);
    let (left, top, cols, rows) = info
        .clean_aperture
        .as_ref()
        .and_then(|c| {
            let ratio = |n: f64, d: u32| (d != 0).then(|| n / d as f64);
            let (cw, ch) = (ratio(c.width_n as f64, c.width_d)?, ratio(c.height_n as f64, c.height_d)?);
            let whole = |v: f64| (v >= 0.0 && (v - v.round()).abs() < 1e-6).then_some(v.round() as usize);
            let (x, y, cw, ch) = (
                whole(ratio(c.horiz_off_n as f64, c.horiz_off_d)? + (w as f64 - cw) / 2.0)?,
                whole(ratio(c.vert_off_n as f64, c.vert_off_d)? + (h as f64 - ch) / 2.0)?,
                whole(cw)?,
                whole(ch)?,
            );
            (cw >= 1 && ch >= 1 && x + cw <= w && y + ch <= h).then_some((x, y, cw, ch))
        })
        .unwrap_or((0, 0, w, h));
    let angle = info.rotation.map_or(0, |r| r.angle);
    let mirror = info.mirror.map(|m| m.axis);
    let flip_x = matches!(angle, 180 | 270) ^ (mirror == Some(1));
    let flip_y = matches!(angle, 90 | 180) ^ (mirror == Some(0));
    if matches!(angle, 90 | 270) {
        let mut turned = pixel_capacity(cols * rows * 4)?;
        let pixels = px.as_chunks::<4>().0;
        for y in 0..cols {
            let sx = left + if flip_y { cols - 1 - y } else { y };
            for x in 0..rows {
                let sy = top + if flip_x { rows - 1 - x } else { x };
                turned.extend_from_slice(&pixels[sy * w + sx]);
            }
        }
        return Ok((turned, rows as u32, cols as u32));
    }
    if (cols, rows) != (w, h) {
        let mut cut = pixel_capacity(cols * rows * 4)?;
        for row in px.chunks_exact(w * 4).skip(top).take(rows) {
            cut.extend_from_slice(&row[left * 4..(left + cols) * 4]);
        }
        px = cut;
    }
    let pixels = px.as_chunks_mut::<4>().0;
    match (flip_x, flip_y) {
        (true, true) => pixels.reverse(),
        (true, false) => pixels.chunks_exact_mut(cols).for_each(|row| row.reverse()),
        (false, true) => {
            for y in 0..rows / 2 {
                let (top, bottom) = pixels.split_at_mut((rows - 1 - y) * cols);
                top[y * cols..(y + 1) * cols].swap_with_slice(&mut bottom[..cols]);
            }
        }
        (false, false) => {}
    }
    Ok((px, cols as u32, rows as u32))
}

pub(crate) fn pixels_to_rgba8(img: &zenpixels::PixelBuf) -> Result<(Vec<u8>, u32, u32)> {
    let (w, h) = (img.width(), img.height());
    check_size(w, h)?;
    let px = match avif_rgba(img, u8::MAX, |v: u8| v)? {
        Some(px) => px,
        None => avif_rgba(img, u8::MAX, |v: u16| (v >> 8) as u8)?.ok_or_else(|| anyhow!("AVIF: unsupported pixel layout"))?,
    };
    Ok((px, w, h))
}

fn avif_rgba<S: bytemuck::Pod, T: Copy>(img: &zenpixels::PixelBuf, opaque: T, sample: impl Fn(S) -> T) -> Result<Option<Vec<T>>>
where
    rgb::Rgba<S>: zenpixels::PixelElement,
    rgb::Rgb<S>: zenpixels::PixelElement,
{
    let pixels = img.width() as usize * img.height() as usize;
    if let Ok(buf) = img.as_view().as_imgref::<rgb::Rgba<S>>() {
        let mut out = pixel_capacity(pixels * 4)?;
        for row in buf.rows() {
            out.extend(bytemuck::cast_slice::<_, S>(row).iter().copied().map(&sample));
        }
        return Ok(Some(out));
    }
    let Ok(buf) = img.as_view().as_imgref::<rgb::Rgb<S>>() else { return Ok(None); };
    let mut out = pixel_capacity(pixels * 4)?;
    for row in buf.rows() {
        out.extend(row.iter().flat_map(|p| [sample(p.r), sample(p.g), sample(p.b), opaque]));
    }
    Ok(Some(out))
}

fn decode_jxl(bytes: &[u8]) -> Result<Picture> {
    use jxl_oxide::{AllocTracker, EnumColourEncoding, HdrType, JxlImage, RenderingIntent};
    let mut image = JxlImage::builder().alloc_tracker(AllocTracker::with_limit(JXL_ALLOC_LIMIT)).read(bytes).map_err(|e| anyhow!("JPEG XL: {e}"))?;
    check_size(image.width(), image.height())?;
    let hdr = image.hdr_type();
    let wide = image.image_header().metadata.bit_depth.bits_per_sample() > 8;
    let deep = (hdr.is_some() || wide) && image.width() as u64 * image.height() as u64 * 8 <= MAX_DECODE_BYTES;
    if hdr.is_some() && !deep {
        image.request_color_encoding(EnumColourEncoding::srgb(RenderingIntent::Relative));
    }
    let format = image.pixel_format();
    let hdr = hdr.filter(|_| deep);
    let icc = if hdr.is_some() { None } else { Some(image.rendered_icc()) };
    let render = image.render_frame(0).map_err(|e| anyhow!("JPEG XL: {e}"))?;
    let mut stream = render.stream();
    let (w, h) = (stream.width(), stream.height());
    check_size(w, h)?;
    let pixels = w as usize * h as usize;
    let px = if deep {
        let rgba = jxl_rgba(&mut stream, format, pixels, u16::MAX)?;
        let (cp, tc) = hdr.map_or((0, 0), |t| (match image.rendered_cicp().map(|c| c[0]) { Some(11) => 12, Some(p) => p, None => 9 }, if t == HdrType::Pq { 16 } else { 18 }));
        Decoded::Deep(crate::deep::from_rgba16(rgba, w, h, cp, tc))
    } else {
        Decoded::Eight(jxl_rgba(&mut stream, format, pixels, u8::MAX)?, w, h)
    };
    Ok(Picture { px, icc })
}

fn map_pixels<T: Copy, const N: usize, const M: usize>(pixels: &[[T; N]], convert: impl Fn([T; N]) -> [T; M]) -> Result<Vec<T>> {
    let mut out = pixel_capacity(pixels.len())?;
    out.extend(pixels.iter().copied().map(convert));
    Ok(out.into_flattened())
}

fn jxl_rgba<T: jxl_oxide::FrameBufferSample + Copy + Default>(
    stream: &mut jxl_oxide::ImageStream<'_>, format: jxl_oxide::PixelFormat, pixels: usize, opaque: T,
) -> Result<Vec<T>> {
    let ch = format.channels();
    if format.has_black() || ch != stream.channels() as usize {
        bail!("this JPEG XL colour layout (CMYK or similar) isn't supported");
    }
    let mut buf = pixel_buffer(pixels * ch, T::default())?;
    stream.write_to_buffer(&mut buf);
    match ch {
        1 => map_pixels(buf.as_chunks::<1>().0, |[g]| [g, g, g, opaque]),
        2 => map_pixels(buf.as_chunks::<2>().0, |[g, a]| [g, g, g, a]),
        3 => map_pixels(buf.as_chunks::<3>().0, |[r, g, b]| [r, g, b, opaque]),
        _ => Ok(buf),
    }
}

pub(crate) fn write_part(path: &Path, bytes: &[u8], made: Option<&Folders>) -> io::Result<PathBuf> {
    let mut part = PartFile::new(path, made);
    part.open(0)?.write_all(bytes)?;
    part.keep()
}

fn random_u64() -> Option<u64> {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut bytes = [0u8; 8];
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.is_ok().then(|| u64::from_le_bytes(bytes))
}

fn rename_open_handle(file: &File, target: &Path, replace: bool) -> io::Result<()> {
    let target = move_path(target);
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    if name.is_empty() || name.contains(&0) {
        return Err(Error::new(ErrorKind::InvalidInput, "invalid target path"));
    }
    let name_bytes = name.len().checked_mul(2).ok_or_else(|| Error::new(ErrorKind::InvalidInput, "path too long"))?;
    let header = mem::offset_of!(FILE_RENAME_INFO, FileName);
    let total = header.checked_add(name_bytes).and_then(|n| n.checked_add(2)).ok_or_else(|| Error::new(ErrorKind::InvalidInput, "path too long"))?;
    let mut buf = vec![0u64; total.div_ceil(8)];
    let info_ptr = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info_ptr).Anonymous.ReplaceIfExists = replace;
        (*info_ptr).RootDirectory = HANDLE::default();
        (*info_ptr).FileNameLength = name_bytes as u32;
        let dst = buf.as_mut_ptr().cast::<u8>().add(header).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len());
        SetFileInformationByHandle(HANDLE(file.as_raw_handle()), FileRenameInfo, info_ptr.cast(), total as u32)
            .map_err(|e| Error::from_raw_os_error(e.code().0 & 0xFFFF))
    }
}

fn create_part_named(mut name: impl FnMut() -> PathBuf, made: Option<&Folders>) -> io::Result<(PathBuf, File, bool)> {
    let mut tries = 0;
    loop {
        let path = name();
        tries += 1;
        let opened = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .access_mode(GENERIC_WRITE.0 | DELETE.0 | FILE_READ_ATTRIBUTES.0)
            .attributes(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_TEMPORARY.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path);
        match opened {
            Ok(f) => {
                let doomed = delete_on_close(&f, true).is_ok();
                return Ok((path, f, doomed));
            }
            Err(e) if tries < 16 && e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) if tries < 16 && e.kind() == ErrorKind::NotFound => match (made, path.parent()) {
                (Some(made), Some(dir)) => make_dirs(dir, made)?,
                _ => return Err(e),
            },
            Err(e) => return Err(e),
        }
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut part = PartFile::new(path, None);
    part.open(0)?.write_all(bytes)?;
    part.replace(None)
}

pub(crate) fn copy_atomic<T>(mut src: File, path: &Path, publish: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let modified = src.metadata().and_then(|meta| meta.modified()).ok();
    let mut part = PartFile::new(path, None);
    io::copy(&mut src, part.open(PART_BUFFER)?)?;
    let staged = part.keep_with(|file| {
        if let Some(at) = modified {
            let _ = file.set_modified(at);
        }
        Ok(())
    })?;
    clean_part_on_error(&staged, publish(&staged))
}

pub(crate) fn clean_part_on_error<T>(part: &Path, res: io::Result<T>) -> io::Result<T> {
    if res.is_err() {
        let _ = fs::remove_file(part);
    }
    res
}

fn replace_with(tmp: &Path, path: &Path) -> io::Result<()> {
    clean_part_on_error(tmp, fs::rename(tmp, path))
}

const PART_BUFFER: usize = 1 << 20;

pub(crate) struct PartFile<'a> {
    beside: Cow<'a, Path>,
    made: Option<&'a Folders>,
    file: Option<(PathBuf, BufWriter<File>, bool)>,
}

impl<'a> PartFile<'a> {
    fn prepare_handle(out: &mut BufWriter<File>, doomed: bool, prepare: impl FnOnce(&File) -> io::Result<()>) -> io::Result<()> {
        out.flush()?;
        let file = out.get_ref();
        prepare(file)?;
        file.sync_all()?;
        let handle = HANDLE(file.as_raw_handle());
        let info = file_basic_info(handle)?;
        let attrs = info.FileAttributes & !(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_TEMPORARY.0);
        if attrs != info.FileAttributes {
            let set = FILE_BASIC_INFO { FileAttributes: if attrs == 0 { FILE_ATTRIBUTE_NORMAL.0 } else { attrs }, ..Default::default() };
            unsafe { SetFileInformationByHandle(handle, FileBasicInfo, &set as *const _ as *const c_void, size_of::<FILE_BASIC_INFO>() as u32) }?;
        }
        if doomed {
            delete_on_close(file, false)?;
        }
        Ok(())
    }

    pub(crate) fn replace(mut self, times: Option<fs::FileTimes>) -> io::Result<()> {
        let destination = self.beside.clone();
        let (_, out, doomed) = self.file.as_mut().ok_or_else(|| Error::other("nothing was written"))?;
        let doomed = *doomed;
        Self::prepare_handle(out, doomed, |f| times.map_or(Ok(()), |times| f.set_times(times)))?;
        let renamed = rename_open_handle(out.get_ref(), &destination, true);
        match renamed {
            Ok(()) => {
                let _ = self.file.take();
                Ok(())
            }
            Err(e) if matches!(e.raw_os_error(), Some(code) if [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_ACCESS_DENIED].iter().any(|known| code == known.0 as i32)) => {
                let staged = self.file.take().unwrap().0;
                replace_with(&staged, &destination)
            }
            Err(e) => {
                if doomed {
                    let _ = delete_on_close(out.get_ref(), true);
                }
                Err(e)
            }
        }
    }

    pub(crate) fn publish_new(mut self, mut next_name: impl FnMut() -> PathBuf) -> io::Result<PathBuf> {
        let (_, out, doomed) = self.file.as_mut().ok_or_else(|| Error::other("nothing was written"))?;
        let doomed = *doomed;
        Self::prepare_handle(out, doomed, |_| Ok(()))?;
        let mut tries = 0usize;
        loop {
            let target = next_name();
            match rename_open_handle(out.get_ref(), &target, false) {
                Ok(()) => {
                    let _ = self.file.take();
                    return Ok(target);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists && tries < 64 => {
                    tries += 1;
                }
                Err(e) if matches!(e.raw_os_error(), Some(code) if code == ERROR_INVALID_FUNCTION.0 as i32 || code == ERROR_NOT_SUPPORTED.0 as i32) => {
                    let staged = self.file.take().unwrap().0;
                    let result = rename_new(&staged, &target).map(|()| target);
                    return clean_part_on_error(&staged, result);
                }
                Err(e) => {
                    if doomed {
                        let _ = delete_on_close(out.get_ref(), true);
                    }
                    return Err(e);
                }
            }
        }
    }

    pub(crate) fn new(beside: impl Into<Cow<'a, Path>>, made: Option<&'a Folders>) -> Self {
        Self { beside: beside.into(), made, file: None }
    }

    fn open(&mut self, capacity: usize) -> io::Result<&mut BufWriter<File>> {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        match &mut self.file {
            Some((_, out, _)) => Ok(out),
            slot => {
                let (path, file, doomed) = create_part_named(
                    || {
                        let tag = random_u64().unwrap_or_else(|| u64::from(SEQ.fetch_add(1, Ordering::Relaxed)));
                        self.beside.with_file_name(format!(".snipping-{}-{tag:016x}.part", std::process::id()))
                    },
                    self.made,
                )?;
                Ok(&mut slot.insert((path, BufWriter::with_capacity(capacity, file), doomed)).1)
            }
        }
    }

    pub(crate) fn keep(self) -> io::Result<PathBuf> {
        self.keep_with(|_| Ok(()))
    }

    fn keep_with(mut self, prepare: impl FnOnce(&File) -> io::Result<()>) -> io::Result<PathBuf> {
        let (_, out, doomed) = self.file.as_mut().ok_or_else(|| Error::other("nothing was written"))?;
        Self::prepare_handle(out, *doomed, prepare)?;
        Ok(self.file.take().unwrap().0)
    }
}

fn file_basic_info(handle: HANDLE) -> io::Result<FILE_BASIC_INFO> {
    let mut info = FILE_BASIC_INFO::default();
    unsafe { GetFileInformationByHandleEx(handle, FileBasicInfo, (&mut info as *mut FILE_BASIC_INFO).cast(), size_of::<FILE_BASIC_INFO>() as u32) }?;
    Ok(info)
}

pub(crate) fn delete_on_close(f: &File, delete: bool) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
    unsafe { SetFileInformationByHandle(HANDLE(f.as_raw_handle()), FileDispositionInfo, &info as *const _ as *const c_void, size_of::<FILE_DISPOSITION_INFO>() as u32) }?;
    Ok(())
}

impl Write for PartFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.open(PART_BUFFER)?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |(_, f, _)| f.flush())
    }
}

impl Seek for PartFile<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.open(PART_BUFFER)?.seek(pos)
    }
}

impl Drop for PartFile<'_> {
    fn drop(&mut self) {
        if let Some((path, out, doomed)) = self.file.take() {
            drop(out.into_parts());
            if !doomed {
                let _ = fs::remove_file(path);
            }
        }
    }
}

pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    move_new(&move_path(from), &move_path(to))
}

fn move_path(path: &Path) -> PathBuf {
    match (path.parent().and_then(|dir| fs::canonicalize(dir).ok()), path.file_name()) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (crate::wide(from), crate::wide(to));
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVE_FILE_FLAGS(0)) }.map_err(|e| Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

pub(crate) fn prepare_output_path(dir: &Path, stem: &str, ext: &str) -> io::Result<PathBuf> {
    if !dir.is_absolute() {
        return Err(Error::new(ErrorKind::InvalidInput, "save folder must be an absolute path"));
    }
    fs::create_dir_all(dir)?;
    Ok(dir.join(format!("{stem}.{ext}")))
}

pub(crate) fn rename_unique(from: &Path, first: &Path) -> io::Result<PathBuf> {
    let stem = first.file_stem().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "save path has no file name"))?;
    let from = move_path(from);
    let mut to = move_path(first);
    let mut number = 0;
    let mut shorten = false;
    while number < 10_000 {
        let mut renamed = None;
        if number != 0 {
            let suffix = format!("_{number}");
            let mut name = if shorten {
                let units: Vec<_> = stem.encode_wide().collect();
                let mut end = units.len().saturating_sub(suffix.len());
                if end > 0 && units.get(end).is_some_and(|after| (0xdc00..=0xdfff).contains(after)) && (0xd800..=0xdbff).contains(&units[end - 1]) {
                    end -= 1;
                }
                OsString::from_wide(&units[..end])
            } else {
                stem.to_os_string()
            };
            name.push(suffix);
            if let Some(ext) = first.extension() {
                name.push(".");
                name.push(ext);
            }
            to.set_file_name(&name);
            renamed = Some(name);
            if to.symlink_metadata().is_ok() {
                number += 1;
                continue;
            }
        }
        match move_new(&from, &to) {
            Ok(()) => return Ok(renamed.map_or_else(|| first.to_path_buf(), |name| first.with_file_name(name))),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(e) if number != 0 && !shorten
                && e.raw_os_error().is_some_and(|code| [ERROR_FILENAME_EXCED_RANGE.0, ERROR_INVALID_NAME.0].contains(&(code as u32))) =>
            {
                shorten = true;
            }
            Err(e) => return Err(e),
        }
    }
    Err(Error::new(ErrorKind::AlreadyExists, "no free file name"))
}

pub fn with_added_extension(path: &Path, ext: &str) -> PathBuf {
    let make = |tag: &str| {
        let mut s = path.as_os_str().to_owned();
        s.push(tag);
        s.push(format!(".{ext}"));
        PathBuf::from(s)
    };
    if let Some(p) = (0..10_000).map(|n| if n == 0 { make("") } else { make(&format!("_{n}")) }).find(|p| fs::symlink_metadata(p).is_err()) {
        return p;
    }
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    make(&format!("_{}_{ns}", std::process::id()))
}

#[derive(Clone, Copy, PartialEq)]
pub enum IfExists {
    Rename,
    Overwrite,
    Skip,
}

pub struct Output {
    pub dir: Option<PathBuf>,
    pub template: String,
    pub if_exists: IfExists,
    pub delete_original: bool,
}

impl Output {
    pub fn new() -> Self {
        Self { dir: None, template: "{name}".to_string(), if_exists: IfExists::Rename, delete_original: false }
    }
}

#[derive(Clone)]
pub enum Source {
    File(PathBuf),
    Pixels { rgba: Arc<Vec<u8>>, w: u32, h: u32, name: String, dir: Option<PathBuf> },
}

impl Source {
    fn stem(&self) -> String {
        match self {
            Source::File(p) => p.file_stem().map_or_else(|| "image".into(), |n| n.to_string_lossy().into_owned()),
            Source::Pixels { name, .. } => name.clone(),
        }
    }

    fn folder(&self) -> Option<PathBuf> {
        match self {
            Source::File(p) => p.parent().map(Path::to_path_buf),
            Source::Pixels { dir, .. } => dir.clone(),
        }
    }
}

fn safe_name(name: String) -> String {
    let name = sanitize_stem(name, |name| {
        let prefix = name.len().min(150);
        if name.as_bytes()[..prefix].is_ascii() {
            return prefix;
        }
        let mut units = 0;
        name.char_indices().find_map(|(index, c)| {
            units += if c.len_utf16() == 2 && !c.is_control() { 2 } else { 1 };
            (units > 150).then_some(index)
        }).unwrap_or(name.len())
    });
    if name.is_empty() { "image".into() } else { name }
}

pub(crate) fn sanitize_stem(mut name: String, limit: impl FnOnce(&str) -> usize) -> String {
    let trimmed = name.trim_start_matches(|c: char| c.is_whitespace() && !c.is_control());
    name.drain(..name.len() - trimmed.len());
    name.truncate(limit(&name));
    let invalid = |c: char| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control();
    if name.chars().any(invalid) {
        name = name.chars().map(|c| if invalid(c) { '_' } else { c }).collect();
    }
    name.truncate(name.trim_end_matches(|c: char| c == '.' || c.is_whitespace()).len());
    let base = name.split('.').next().unwrap_or("").trim_end();
    let device = ["CON", "PRN", "AUX", "NUL"].iter().any(|s| base.eq_ignore_ascii_case(s))
        || base.split_at_checked(3).is_some_and(|(prefix, suffix)| {
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && (matches!(suffix, "\u{b9}" | "\u{b2}" | "\u{b3}") || matches!(suffix.as_bytes(), [b'0'..=b'9']))
        });
    if device {
        name.insert(0, '_');
    }
    name
}

pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

pub fn output_name(out: &Output, src: &Source, n: usize, w: u32, h: u32, ext: &str) -> String {
    use std::fmt::Write as _;
    let template = &out.template;
    let expanded = if template == "{name}" {
        src.stem()
    } else if template.contains('{') {
        let mut text = String::with_capacity(template.len());
        let mut stamp = None;
        let mut stem = None;
        for part in template.split_inclusive('}') {
            let Some((prefix, field)) = part.rsplit_once('{') else {
                text.push_str(part);
                continue;
            };
            text.push_str(prefix);
            match field {
                "name}" => text.push_str(stem.get_or_insert_with(|| src.stem())),
                "n}" => { let _ = write!(text, "{n}"); }
                "w}" => { let _ = write!(text, "{w}"); }
                "h}" => { let _ = write!(text, "{h}"); }
                "date}" | "time}" => {
                    let t = stamp.get_or_insert_with(crate::config::now_stamp);
                    if field == "date}" {
                        let _ = write!(text, "{:04}-{:02}-{:02}", t.year, t.month, t.day);
                    } else {
                        let _ = write!(text, "{:02}-{:02}-{:02}", t.hour, t.minute, t.second);
                    }
                }
                _ => {
                    text.push('{');
                    text.push_str(field);
                }
            }
        }
        text
    } else {
        template.clone()
    };
    let mut name = safe_name(expanded);
    name.push('.');
    name.push_str(ext);
    name
}

fn path_key(path: &Path) -> PathBuf {
    let full = path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let real = full.symlink_metadata().is_ok_and(|m| !m.file_type().is_symlink()).then(|| fs::canonicalize(&full).ok()).flatten();
    let path = real.as_deref().unwrap_or(&full);
    let dir = path.parent().map(|parent| {
        if real.is_some() {
            Cow::Borrowed(parent)
        } else {
            fs::canonicalize(parent).map_or(Cow::Borrowed(parent), Cow::Owned)
        }
    }).unwrap_or_default();
    dir.join(path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default())
}

#[derive(Default)]
pub struct Claims {
    sources: HashSet<PathBuf>,
    written: Mutex<HashSet<PathBuf>>,
    folders: Folders,
}

#[derive(Default)]
pub struct Folders(Mutex<Vec<(PathBuf, SystemTime)>>);

fn make_dirs(dir: &Path, made: &Folders) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let mut created = fs::create_dir(dir);
    if created.as_ref().is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        make_dirs(dir.parent().ok_or_else(|| Error::other("failed to create whole tree"))?, made)?;
        created = fs::create_dir(dir);
    }
    match created {
        Ok(()) => {
            if let Ok(at) = fs::symlink_metadata(dir).and_then(|m| m.created()) {
                crate::par::lock(&made.0).push((dir.to_path_buf(), at));
            }
            Ok(())
        }
        Err(_) if dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

impl Claims {
    fn new(items: &[Source], if_exists: IfExists) -> Self {
        let files = items.iter().filter_map(|s| if let Source::File(p) = s { Some(path_key(p)) } else { None });
        Self { sources: if if_exists == IfExists::Overwrite { files.collect() } else { Default::default() }, ..Default::default() }
    }

    fn reserve(&self, path: &Path, source: Option<&Source>) -> Option<OutputClaim<'_>> {
        let key = path_key(path);
        if self.sources.contains(&key) && !matches!(source, Some(Source::File(p)) if path_key(p) == key && match (fs::canonicalize(p), fs::canonicalize(path)) {
            (Ok(a), Ok(b)) => a == b,
            _ => p.as_os_str().eq_ignore_ascii_case(path.as_os_str()),
        }) {
            return None;
        }
        self.written.lock().ok()?.insert(key.clone()).then(|| OutputClaim { claims: self, key: Some(key) })
    }
}

struct OutputClaim<'a> {
    claims: &'a Claims,
    key: Option<PathBuf>,
}

impl Drop for OutputClaim<'_> {
    fn drop(&mut self) {
        if let Some(key) = &self.key
            && let Ok(mut written) = self.claims.written.lock()
        {
            written.remove(key);
        }
    }
}

const OUTPUT_NUMBER_LIMIT: u32 = crate::convert_ui::MAX_FILES as u32 + 1;
const OUTPUT_SCAN_AT: u32 = 8;
const OUTPUT_WORDS: usize = (OUTPUT_NUMBER_LIMIT as usize).div_ceil(64);

fn output_numbers(index: impl FnOnce() -> Option<[u64; OUTPUT_WORDS]>) -> impl Iterator<Item = u32> {
    let numbered = iter::once_with(index).flat_map(|occupied| {
        let tail = OUTPUT_SCAN_AT..OUTPUT_NUMBER_LIMIT;
        let seen = move |&n: &u32| occupied.as_ref().is_some_and(|bits| bits[n as usize / 64] & (1 << (n % 64)) != 0);
        tail.clone().filter(move |n| !seen(n)).chain(tail.filter(seen))
    });
    (1..OUTPUT_SCAN_AT).chain(numbered)
}

fn observed_output_numbers(dir: &Path, stem: &str, ext: &str) -> Option<[u64; OUTPUT_WORDS]> {
    let (prefix, suffix) = (format!("{stem} ("), format!("){ext}"));
    let mask = fs::canonicalize(dir).ok()?.join(format!("{prefix}*{suffix}"));
    let mask = crate::wide(&mask);
    let (prefix, suffix) = (prefix.encode_utf16().collect::<Vec<_>>(), suffix.encode_utf16().collect::<Vec<_>>());
    let mut file = WIN32_FIND_DATAW::default();
    let search = unsafe {
        FindFirstFileExW(PCWSTR(mask.as_ptr()), FindExInfoBasic, (&mut file as *mut WIN32_FIND_DATAW).cast(), FindExSearchNameMatch, None, FIND_FIRST_EX_LARGE_FETCH)
    }.ok()?;
    let mut occupied = [0; OUTPUT_WORDS];
    for _ in 0..2 * OUTPUT_NUMBER_LIMIT {
        let name = file.cFileName.split(|&unit| unit == 0).next().unwrap_or_default();
        if let Some(digits) = name.strip_prefix(prefix.as_slice()).and_then(|s| s.strip_suffix(suffix.as_slice()))
            && digits.len() <= (OUTPUT_NUMBER_LIMIT - 1).ilog10() as usize + 1
            && digits.first().copied().is_some_and(|d| d != u16::from(b'0'))
            && let Some(n) = digits.iter().try_fold(0u32, |n, &unit| {
                let d = u32::from(unit.checked_sub(u16::from(b'0'))?);
                (d < 10).then_some(n * 10 + d)
            })
            && (OUTPUT_SCAN_AT..OUTPUT_NUMBER_LIMIT).contains(&n)
        {
            occupied[n as usize / 64] |= 1 << (n % 64);
        }
        if unsafe { FindNextFileW(search, &mut file) }.is_err() {
            break;
        }
    }
    let _ = unsafe { FindClose(search) };
    Some(occupied)
}

#[derive(PartialEq)]
struct FileVersion {
    id: FILE_ID_INFO,
    len: u64,
    modified: i64,
    changed: i64,
}

impl FileVersion {
    fn read(path: &Path) -> Option<Self> {
        let file = File::options().read(true).share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path).ok()?;
        let meta = file.metadata().ok().filter(|m| m.is_file() && !m.is_symlink())?;
        let mut id = FILE_ID_INFO::default();
        let handle = HANDLE(file.as_raw_handle());
        unsafe { GetFileInformationByHandleEx(handle, FileIdInfo, (&mut id as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32) }.ok()?;
        let info = file_basic_info(handle).ok()?;
        Some(Self { id, len: meta.len(), modified: info.LastWriteTime, changed: info.ChangeTime })
    }
}

struct Conversion<'a> {
    source: &'a Source,
    version: Option<FileVersion>,
    stop: &'a Stop<'a>,
}

impl<'a> Conversion<'a> {
    fn new(source: &'a Source, out: &Output, stop: &'a Stop) -> Self {
        let version = match source {
            Source::File(path) if out.delete_original || out.if_exists == IfExists::Overwrite => FileVersion::read(path),
            _ => None,
        };
        Self { source, version, stop }
    }

    fn unchanged(&self, path: &Path) -> bool {
        self.version.as_ref().is_some_and(|before| FileVersion::read(path).as_ref() == Some(before))
    }

    fn replace_output(&self, part: &Path, target: &Path) -> Result<()> {
        if let Source::File(orig) = self.source && same_file(orig, target) && !self.unchanged(orig) {
            bail!("the original file changed or could not be verified");
        }
        check_cancelled(self.stop)?;
        fs::rename(part, target)?;
        Ok(())
    }
}

fn place_result(dir: &Path, name: &str, if_exists: IfExists, job: &Conversion, claims: &Claims, part: impl FnOnce(&Path) -> io::Result<PathBuf> + Send) -> Result<Option<PathBuf>> {
    use ErrorKind::{AlreadyExists, PermissionDenied};

    let target = dir.join(name);
    let overwrite = if_exists == IfExists::Overwrite;
    let preferred = overwrite.then(|| claims.reserve(&target, Some(job.source))).flatten();
    let skip = if_exists == IfExists::Skip;
    if skip && target.symlink_metadata().is_ok() {
        return Ok(None);
    }
    let (stem, ext) = name.rfind('.').map_or((name, ""), |at| name.split_at(at));
    let numbered_path = |n| dir.join(format!("{stem} ({n}){ext}"));
    let prepare = || part(&target);
    let (part, indexed) = if !skip && preferred.is_none()
        && target.symlink_metadata().is_ok()
        && numbered_path(64).symlink_metadata().is_ok()
    {
        crate::par::parallel_pair(prepare, || observed_output_numbers(dir, stem, ext))
    } else {
        (prepare(), None)
    };
    let part = part?;
    let publish = |n| -> Result<Option<PathBuf>> {
        check_cancelled(job.stop)?;
        let path = if n == 1 { target.clone() } else { numbered_path(n) };
        if n != 1 && path.symlink_metadata().is_ok() {
            return Ok(None);
        }
        let claim = overwrite.then(|| claims.reserve(&path, None)).flatten();
        if overwrite && claim.is_none() {
            return Ok(None);
        }
        check_cancelled(job.stop)?;
        match rename_new(&part, &path) {
            Ok(()) => {
                if let Some(mut claim) = claim {
                    claim.key = None;
                }
                Ok(Some(path))
            }
            Err(e) if e.kind() == AlreadyExists || (e.kind() == PermissionDenied && path.symlink_metadata().is_ok()) => Ok(None),
            Err(e) => Err(e.into()),
        }
    };
    let result = if let Some(mut claim) = preferred {
        job.replace_output(&part, &target).map(|()| {
            claim.key = None;
            Some(target)
        })
    } else if skip {
        publish(1)
    } else {
        output_numbers(|| indexed.or_else(|| observed_output_numbers(dir, stem, ext)))
            .find_map(|n| publish(n).transpose())
            .unwrap_or_else(|| Err(anyhow!("no free file name for {name}")))
            .map(Some)
    };
    if !matches!(result, Ok(Some(_))) {
        let _ = fs::remove_file(&part);
    }
    result
}

#[derive(Clone)]
pub enum Outcome {
    Done(PathBuf),
    Kept(PathBuf, &'static str),
    Skipped,
    Failed(String),
}

fn encode_still_picture(pic: Picture, p: &Params, stop: &Stop) -> Result<(u32, u32, Vec<u8>)> {
    check_cancelled(stop)?;
    let icc = pic.icc;
    let (rgba, w, h, icc) = match pic.px {
        Decoded::Deep(mut d) if p.deep && crate::deep::can_hold(p.kind) => {
            d.icc = icc;
            let d = match p.resize {
                Some((mode, filter)) => crate::deep::resize(d, mode, filter)?,
                None => d,
            };
            check_cancelled(stop)?;
            let bytes = crate::deep::encode(p, &d)?;
            return Ok((d.w, d.h, bytes));
        }
        Decoded::Deep(mut d) => {
            d.icc = icc;
            if let Some(prof) = p.keep_profile.then(|| crate::color::embeds(p.kind)).filter(|&on| on).and_then(|_| d.native_profile()) {
                (crate::deep::reduce(&d.px)?, d.w, d.h, Some(prof))
            } else {
                (crate::deep::to_8bit(&d)?, d.w, d.h, None)
            }
        }
        Decoded::Eight(px, w, h) => (px, w, h, icc),
    };
    let (rgba, w, h) = match p.resize {
        Some((mode, filter)) => resize(rgba, w, h, mode, filter)?,
        None => (rgba, w, h),
    };
    let (rgba, w, h) = if p.kind == Kind::Ico && (w > 256 || h > 256) { resize(rgba, w, h, ResizeMode::Fit(256, 256), ResizeFilter::Lanczos)? } else { (rgba, w, h) };
    check_cancelled(stop)?;
    let bytes = guarded("encoding", || {
        check_buffer(w, h, &rgba)?;
        match icc {
            Some(icc) if p.keep_profile && crate::color::embeds(p.kind) => encode_exact(p, w, h, &rgba, Some(&icc)),
            Some(icc) => encode_exact(p, w, h, &crate::color::to_srgb_8(&rgba, w, &icc)?, None),
            None => encode_exact(p, w, h, &rgba, None),
        }
    })?;
    Ok((w, h, bytes))
}

pub struct Estimate {
    pub bytes: u64,
    pub original: Option<u64>,
    pub comparison: PixelComparison,
}

#[derive(Debug, PartialEq)]
pub enum PixelComparison {
    Unavailable,
    Identical,
    Psnr(f64),
}

fn compare_pixels(reference: &[u8], decoded: &[u8]) -> PixelComparison {
    if reference.is_empty() || reference.len() != decoded.len() || !reference.len().is_multiple_of(4) {
        return PixelComparison::Unavailable;
    }
    if reference == decoded {
        return PixelComparison::Identical;
    }
    let mut squared = 0u64;
    let mut opaque = true;
    for (a, b) in reference.as_chunks::<4>().0.iter().zip(decoded.as_chunks::<4>().0) {
        opaque &= a[3] == 255 && b[3] == 255;
        for k in 0..4 {
            let d = u64::from(a[k].abs_diff(b[k]));
            squared += d * d;
        }
    }
    let samples = reference.len() / 4 * if opaque { 3 } else { 4 };
    PixelComparison::Psnr(10.0 * (255.0 * 255.0 * samples as f64 / squared as f64).log10())
}

fn prepare_ref(px: Vec<u8>, w: u32, h: u32, icc: Option<&[u8]>, p: &Params) -> Result<(Vec<u8>, u32, u32)> {
    let (mut reference, w, h) = match p.resize {
        Some((mode, filter)) => resize(px, w, h, mode, filter)?,
        None => (px, w, h),
    };
    if let Some(icc) = icc.filter(|_| !(p.keep_profile && crate::color::embeds(p.kind))) {
        reference = crate::color::to_srgb_8(&reference, w, icc)?;
    }
    Ok((reference, w, h))
}

fn decode_estimate(kind: Kind, bytes: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let name = format!("estimate.{}", kind.ext());
    let Helped::Still(picture) = run_helper_input(Path::new(&name), &name, bytes, bytes.len() as u64, None, &|| false)? else {
        bail!("unexpected decoder answer");
    };
    picture.px.into_8bit_keeping(false)
}

pub fn estimate(src: &Source, p: &Params) -> Result<Estimate> {
    guarded("estimating", || estimate_unguarded(src, p))
}

fn estimate_unguarded(src: &Source, p: &Params) -> Result<Estimate> {
    let pic = match src {
        Source::File(path) => decode_unguarded(path, &|| false)?,
        Source::Pixels { rgba, w, h, .. } => Picture { px: Decoded::Eight(copied_pixels(rgba)?, *w, *h), icc: None },
    };
    let anim = if let Source::File(path) = src
        && p.animation
        && matches!(p.kind, Kind::Gif | Kind::Webp)
    {
        let mut out = Cursor::new(Vec::new());
        match crate::anim::convert(path, p, &mut out, &|| false)? {
            Some((w, h)) => Some((w, h, out.into_inner(), crate::anim::first_frame(path)?)),
            None => None,
        }
    } else {
        None
    };
    let (mut reference, w, h, ow, oh, bytes) = if let Some((ow, oh, bytes, first)) = anim {
        let (px, w, h) = match first {
            Some(first) => first,
            None => pic.px.into_8bit_keeping(false)?,
        };
        let (reference, w, h) = prepare_ref(px, w, h, pic.icc.as_deref(), p)?;
        (reference, w, h, ow, oh, bytes)
    } else {
        match pic.px {
            Decoded::Eight(px, w, h) => {
                let (reference, w, h) = prepare_ref(px, w, h, pic.icc.as_deref(), p)?;
                let embed = pic.icc.as_deref().filter(|_| p.keep_profile && crate::color::embeds(p.kind));
                let (ow, oh, bytes) = if p.kind == Kind::Ico && (w > 256 || h > 256) {
                    let (ico, ow, oh) = resize(copied_pixels(&reference)?, w, h, ResizeMode::Fit(256, 256), ResizeFilter::Lanczos)?;
                    check_buffer(ow, oh, &ico)?;
                    let bytes = encode_exact(p, ow, oh, &ico, None)?;
                    (ow, oh, bytes)
                } else {
                    check_buffer(w, h, &reference)?;
                    let bytes = encode_exact(p, w, h, &reference, embed)?;
                    (w, h, bytes)
                };
                (reference, w, h, ow, oh, bytes)
            }
            Decoded::Deep(d) => {
                let (px, w, h) = (crate::deep::to_8bit(&d)?, d.w, d.h);
                let (reference, w, h) = prepare_ref(px, w, h, pic.icc.as_deref(), p)?;
                let (ow, oh, bytes) = encode_still_picture(Picture { px: Decoded::Deep(d), icc: pic.icc }, p, &|| false)?;
                (reference, w, h, ow, oh, bytes)
            }
        }
    };
    if p.kind == Kind::Jpeg && (ow, oh) == (w, h) {
        reference = map_pixels(rgb_of(&reference, p.background)?.as_chunks::<3>().0, |[r, g, b]| [r, g, b, 255])?;
    }
    let original = match src {
        Source::File(path) => fs::metadata(path).ok().map(|m| m.len()),
        Source::Pixels { .. } => None,
    };
    let mut est = Estimate { bytes: bytes.len() as u64, original, comparison: PixelComparison::Unavailable };
    if (ow, oh) == (w, h) {
        let (back, bw, bh) = decode_estimate(p.kind, &bytes)?;
        if (bw, bh) == (w, h) {
            est.comparison = compare_pixels(&reference, &back);
        }
    }
    Ok(est)
}

pub fn run_one(src: &Source, n: usize, p: &Params, out: &Output, claims: &Claims, stop: &Stop) -> Option<Outcome> {
    let result = guarded("conversion", || {
        check_cancelled(stop)?;
        let job = Conversion::new(src, out, stop);
        let ext = p.kind.ext();
        let dir = out.dir.clone().or_else(|| src.folder()).unwrap_or_else(|| PathBuf::from("."));
        if dir.as_os_str().is_empty() && matches!(src, Source::Pixels { .. }) {
            bail!("choose an output folder");
        }
        let anim = match src {
            Source::File(path) if p.animation && matches!(p.kind, Kind::Gif | Kind::Webp) => {
                let mut part = PartFile::new(dir.join(format!("{}.{}", safe_name(src.stem()), ext)), Some(&claims.folders));
                crate::anim::convert(path, p, &mut part, stop)?.map(|(w, h)| (w, h, part))
            }
            _ => None,
        };
        let written = match anim {
            Some((w, h, part)) => {
                check_cancelled(stop)?;
                place_result(&dir, &output_name(out, src, n, w, h, ext), out.if_exists, &job, claims, move |_| part.keep())?
            }
            None => {
                let (w, h, bytes) = match src {
                    Source::Pixels { rgba, w, h, .. } if p.resize.is_none() && !(p.kind == Kind::Ico && (*w > 256 || *h > 256)) => {
                        let bytes = guarded("encoding", || {
                            check_buffer(*w, *h, rgba)?;
                            encode_exact(p, *w, *h, rgba, None)
                        })?;
                        (*w, *h, bytes)
                    }
                    _ => {
                        let pic = match src {
                            Source::File(path) => guarded("decoding", || decode_unguarded(path, stop))?,
                            Source::Pixels { rgba, w, h, .. } => Picture { px: Decoded::Eight(copied_pixels(rgba)?, *w, *h), icc: None },
                        };
                        encode_still_picture(pic, p, stop)?
                    }
                };
                check_cancelled(stop)?;
                make_dirs(&dir, &claims.folders)?;
                place_result(&dir, &output_name(out, src, n, w, h, ext), out.if_exists, &job, claims, |target| {
                    write_part(target, &bytes, Some(&claims.folders))
                })?
            }
        };
        Ok(match written {
            Some(path) => match src {
                Source::File(orig) if out.delete_original => match recycle_original(orig, &path, &job) {
                    Some(why) => Outcome::Kept(path, why),
                    None => Outcome::Done(path),
                },
                _ => Outcome::Done(path),
            },
            None => Outcome::Skipped,
        })
    });
    match result {
        Err(e) if e.is::<crate::anim::Stopped>() => None,
        result => Some(result.unwrap_or_else(|e| Outcome::Failed(format!("{e:#}")))),
    }
}

fn recycle_original(orig: &Path, result: &Path, job: &Conversion) -> Option<&'static str> {
    if same_file(orig, result) {
        return None;
    }
    let local = fs::canonicalize(orig).ok().is_some_and(|c| {
        let s = c.to_string_lossy();
        let Some(rest) = s.strip_prefix(r"\\?\") else { return false };
        let b = rest.as_bytes();
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' && unsafe { GetDriveTypeW(PCWSTR(crate::wide(&rest[..3]).as_ptr())) == 3 }
    });
    if !local {
        return Some("its drive has no Recycle Bin");
    }
    let full = path::absolute(orig).unwrap_or_else(|_| orig.to_path_buf());
    let mut wide: Vec<u16> = full.as_os_str().encode_wide().collect();
    wide.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0 | FOF_WANTNUKEWARNING.0 | FOF_FILESONLY.0 | FOF_NORECURSION.0) as u16,
        ..Default::default()
    };
    if !job.unchanged(orig) {
        return Some("the file changed or could not be verified");
    }
    if (job.stop)() {
        return Some("conversion was cancelled");
    }
    let ok = unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() };
    (!ok).then_some("it couldn't be moved to the Recycle Bin")
}

pub struct Progress {
    pub total: usize,
    pub finished: AtomicUsize,
    pub cancel: AtomicBool,
    pub ended: AtomicBool,
    pending: AtomicBool,
    outcomes: Vec<OnceLock<Outcome>>,
}

impl Progress {
    pub fn new(total: usize) -> Arc<Self> {
        Arc::new(Self { total, finished: AtomicUsize::new(0), cancel: AtomicBool::new(false), ended: AtomicBool::new(false), pending: AtomicBool::new(false), outcomes: vec![OnceLock::new(); total] })
    }

    pub fn request_draw(&self) -> bool {
        !self.pending.swap(true, Ordering::Release)
    }

    pub fn begin_draw(&self) {
        self.pending.swap(false, Ordering::Acquire);
    }

    pub fn outcome(&self, slot: usize) -> Option<&Outcome> {
        self.outcomes.get(slot)?.get()
    }

    fn publish(&self, slot: usize, outcome: Outcome) {
        if self.outcomes[slot].set(outcome).is_ok() {
            self.finished.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn finish(&self, failed: bool) {
        if failed {
            for i in 0..self.total {
                if self.outcome(i).is_none() {
                    self.publish(i, Outcome::Failed("internal error".into()));
                }
            }
        }
        self.ended.store(true, Ordering::Release);
    }
}

struct MemoryGate {
    budget: usize,
    used: Mutex<usize>,
    freed: Condvar,
}

struct Hold<'a>(&'a MemoryGate, usize);

impl MemoryGate {
    fn new() -> Self {
        let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        let free = if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() { status.ullAvailPhys } else { 0 };
        let budget = usize::try_from(free / 5 * 2).unwrap_or(usize::MAX).max(2 << 30);
        Self { budget, used: Mutex::new(0), freed: Condvar::new() }
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        let mut used = crate::par::lock(&self.0.used);
        *used = used.saturating_sub(self.1);
        drop(used);
        self.0.freed.notify_all();
    }
}

const WEBP_ANIM_BYTES_PER_PIXEL: u64 = 96;
const GIF_ANIM_BYTES_PER_PIXEL: u64 = 64;
const ANIM_FIXED_BYTES: u64 = 64 << 20;

fn anim_weight(pixels: u64, p: &Params, file: u64) -> usize {
    let per_pixel = if p.kind == Kind::Webp { WEBP_ANIM_BYTES_PER_PIXEL } else { GIF_ANIM_BYTES_PER_PIXEL };
    usize::try_from((pixels.min(MAX_DECODE_PIXELS) * per_pixel + ANIM_FIXED_BYTES).saturating_add(file)).unwrap_or(usize::MAX)
}

pub(crate) fn image_dimensions<R: BufRead + Seek>(mut r: R, path: &Path) -> Option<(u32, u32)> {
    use image::{ImageFormat, ImageReader};
    let named = ImageFormat::from_path(path).ok();
    let mut prefix = Vec::new();
    let head = if r.fill_buf().ok()?.len() < 30 {
        r.by_ref().take(30).read_to_end(&mut prefix).ok()?;
        r.seek_relative(-(prefix.len() as i64)).ok()?;
        &prefix[..]
    } else {
        r.fill_buf().ok()?
    };
    let guessed = image::guess_format(&head[..head.len().min(16)]).ok();
    if head.starts_with(&[0xFF, 0xD8]) && (named == Some(ImageFormat::Jpeg) || guessed == Some(ImageFormat::Jpeg)) {
        return jpeg_size(&mut r);
    }
    if guessed == Some(ImageFormat::Ico) || head.starts_with(&[0, 0, 1, 0]) {
        return ico_size(&mut r);
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return crate::anim::webp_header_size(head).filter(|&(w, h)| w.checked_mul(h).is_some());
    }
    match guessed.or(named)? {
        ImageFormat::Png => png_size(r),
        ImageFormat::Tiff => tiff_size(&mut r),
        fmt => image_format_allowed(Some(fmt)).then(|| ImageReader::with_format(r, fmt).into_dimensions().ok()).flatten(),
    }
}

fn memory_weight(src: &Source, p: &Params) -> usize {
    if p.animation
        && let Source::File(path) = src
        && let Some((w, h)) = crate::anim::canvas_size(path)
    {
        let file = fs::metadata(path).map_or(0, |m| m.len());
        let (nw, nh) = p.resize.map_or((w, h), |(mode, _)| resized_size(w, h, mode));
        return anim_weight((w as u64 * h as u64).max(nw as u64 * nh as u64), p, file).saturating_add(helper_weight(Some(w as u64 * h as u64)));
    }
    let (w, h, known, reader, held) = match src {
        Source::Pixels { w, h, .. } => (*w, *h, true, None, 0),
        Source::File(path) => {
            let Ok(file) = File::open(path) else { return unknown_still_weight() };
            let Ok(len) = file.metadata().map(|m| m.len()) else { return unknown_still_weight() };
            if len > MAX_FILE_BYTES {
                return 0;
            }
            let mut input = BufReader::new(file);
            let Ok(head) = input.fill_buf() else { return unknown_still_weight() };
            let reader = reader_for(path, &head[..head.len().min(16)]);
            let dims = match reader {
                Reader::Avif => crate::anim::canvas_size(path),
                Reader::Webp | Reader::Ico | Reader::Tiff | Reader::Image => image_dimensions(input, path),
                _ => None,
            };
            let (w, h) = dims.unwrap_or_default();
            (w, h, dims.is_some(), Some(reader), len as usize)
        }
    };
    let mut pixels = if known { w as u64 * h as u64 } else { 0 };
    if let Some((mode, _)) = p.resize {
        let (nw, nh) = if known {
            resized_size(w, h, mode)
        } else {
            match mode {
                ResizeMode::Exact(nw, nh) => (nw, nh),
                _ => (0, 0),
            }
        };
        pixels = pixels.max(nw as u64 * nh as u64);
    }
    let metadata = if matches!(reader, Some(Reader::Image | Reader::Tiff | Reader::Ico)) { PNG_WORKING_BYTES } else { 0 };
    let weight = if known { pixels.min(MAX_DECODE_PIXELS) as usize * STILL_BYTES_PER_PIXEL + metadata } else { 0 };
    let helper = if reader.is_some() { helper_weight(known.then_some(w as u64 * h as u64)).saturating_add(held) } else { 0 };
    if !p.animation {
        return (if known { weight } else { unknown_still_weight() + metadata }).saturating_add(helper);
    }
    let scaled = match p.resize {
        Some((ResizeMode::Exact(w, h) | ResizeMode::Fit(w, h), _)) => anim_weight(w as u64 * h as u64, p, 0),
        _ => 0,
    };
    if !known && reader.is_some_and(|r| !matches!(r, Reader::Webp | Reader::Avif | Reader::Tiff | Reader::Image)) {
        return unknown_still_weight().max(scaled).saturating_add(helper);
    }
    weight.max(256 << 20).max(scaled).saturating_add(helper)
}

const STILL_BYTES_PER_PIXEL: usize = 16;

fn unknown_still_weight() -> usize {
    usize::try_from(MAX_DECODE_PIXELS).unwrap_or(usize::MAX).saturating_mul(STILL_BYTES_PER_PIXEL)
}

fn helper_weight(pixels: Option<u64>) -> usize {
    pixels.map_or_else(unknown_still_weight, |px| px.min(MAX_DECODE_PIXELS) as usize * STILL_BYTES_PER_PIXEL).min(HELPER_MEMORY)
}

pub(crate) fn png_size(mut r: impl Read) -> Option<(u32, u32)> {
    let mut head = [0; 24];
    r.read_exact(&mut head).ok()?;
    if &head[..8] != b"\x89PNG\r\n\x1a\n" || head[8..12] != 13u32.to_be_bytes() || &head[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(head[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(head[20..24].try_into().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

const MAX_TIFF_TAGS: u64 = 1024;

pub(crate) fn tiff_size<R: Read + Seek>(r: &mut R) -> Option<(u32, u32)> {
    let mut head = [0; 16];
    r.read_exact(&mut head[..8]).ok()?;
    let little = match &head[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let number = |bytes: &[u8]| {
        let mut buf = [0; 8];
        if little {
            buf[..bytes.len()].copy_from_slice(bytes);
            u64::from_le_bytes(buf)
        } else {
            buf[8 - bytes.len()..].copy_from_slice(bytes);
            u64::from_be_bytes(buf)
        }
    };
    let (ifd, count_width, field_width) = match number(&head[2..4]) {
        42 => (number(&head[4..8]), 2, 4),
        43 => {
            r.read_exact(&mut head[8..]).ok()?;
            if number(&head[4..6]) != 8 || number(&head[6..8]) != 0 {
                return None;
            }
            (number(&head[8..]), 8, 8)
        }
        _ => return None,
    };
    let header_len = if field_width == 8 { 16 } else { 8 };
    if ifd != header_len || r.stream_position().ok() != Some(ifd) {
        r.seek(SeekFrom::Start(ifd)).ok()?;
    }
    let mut entry = [0; 20];
    r.read_exact(&mut entry[..count_width]).ok()?;
    let count = number(&entry[..count_width]).min(MAX_TIFF_TAGS);
    let value_at = 4 + field_width;
    let (mut w, mut h) = (0, 0);
    for _ in 0..count {
        r.read_exact(&mut entry[..value_at + field_width]).ok()?;
        let dimension = match number(&entry[..2]) {
            256 => &mut w,
            257 => &mut h,
            _ => continue,
        };
        let width = match number(&entry[2..4]) {
            3 => 2,
            4 => 4,
            16 if field_width == 8 => 8,
            _ => return None,
        };
        *dimension = u32::try_from(number(&entry[value_at..value_at + width])).ok()?;
        if number(&entry[4..value_at]) != 1 || *dimension == 0 {
            return None;
        }
        if w != 0 && h != 0 {
            return Some((w, h));
        }
    }
    None
}

const MAX_JPEG_MARKERS: usize = 4096;
const MAX_JPEG_PADDING: usize = 1 << 20;

pub(crate) fn jpeg_size(mut reader: impl BufRead + Seek) -> Option<(u32, u32)> {
    let mut head = [0u8; 2];
    reader.read_exact(&mut head).ok()?;
    if head != [0xFF, 0xD8] {
        return None;
    }
    let mut padding = 0;
    for _ in 0..MAX_JPEG_MARKERS {
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte).ok()?;
        while byte[0] != 0xFF {
            padding += 1;
            if padding > MAX_JPEG_PADDING {
                return None;
            }
            reader.read_exact(&mut byte).ok()?;
        }
        let mut marker = 0xFFu8;
        for _ in 0..64 {
            reader.read_exact(&mut byte).ok()?;
            if byte[0] != 0xFF {
                marker = byte[0];
                break;
            }
        }
        if marker == 0xFF || marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        let mut len_bytes = [0u8; 2];
        reader.read_exact(&mut len_bytes).ok()?;
        let seg_len = u16::from_be_bytes(len_bytes) as usize;
        if seg_len < 2 {
            return None;
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            if seg_len < 7 {
                return None;
            }
            let mut sof = [0u8; 5];
            reader.read_exact(&mut sof).ok()?;
            let h = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let w = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            return (w > 0 && h > 0).then_some((w, h));
        }
        reader.seek_relative((seg_len - 2) as i64).ok()?;
    }
    None
}

pub fn run_batch(items: Vec<Source>, p: Params, out: Output, threads: usize, progress: Arc<Progress>, notify: impl Fn() + Sync) {
    let next = AtomicUsize::new(0);
    let threads = threads.clamp(1, items.len().max(1));
    let (gate, claims) = (MemoryGate::new(), Claims::new(&items, out.if_exists));
    let _tidy = Tidy(&claims);
    let work = || {
        crate::par::lower_priority();
        let stop = || progress.cancel.load(Ordering::Relaxed);
        loop {
            if stop() {
                break;
            }
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(src) = items.get(i) else { break };
            let weight = panic::catch_unwind(AssertUnwindSafe(|| memory_weight(src, &p))).unwrap_or_else(|_| unknown_still_weight());
            let hold = {
                let mut used = crate::par::lock(&gate.used);
                loop {
                    if stop() {
                        break None;
                    }
                    if *used == 0 || used.saturating_add(weight) <= gate.budget {
                        *used = used.saturating_add(weight);
                        break Some(Hold(&gate, weight));
                    }
                    used = gate.freed.wait_timeout(used, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
                }
            };
            let Some(hold) = hold else {
                break;
            };
            let outcome = run_one(src, i + 1, &p, &out, &claims, &stop);
            drop(hold);
            let Some(outcome) = outcome else { break };
            progress.publish(i, outcome);
            notify();
        }
    };
    thread::scope(|s| {
        for _ in 1..threads {
            if thread::Builder::new().spawn_scoped(s, work).is_err() {
                break;
            }
        }
        work();
    });
}

struct Tidy<'a>(&'a Claims);

impl Drop for Tidy<'_> {
    fn drop(&mut self) {
        let mut made = mem::take(&mut *crate::par::lock(&self.0.folders.0));
        made.sort_by_key(|(dir, _)| Reverse(dir.components().count()));
        for (dir, at) in made {
            if fs::symlink_metadata(&dir).and_then(|m| m.created()).is_ok_and(|t| t == at) {
                let _ = fs::remove_dir(&dir);
            }
        }
    }
}

pub fn run_cli(args: &[OsString]) -> Option<i32> {
    if args.get(1).is_none_or(|a| a != "--convert") {
        return None;
    }
    let (Some(fmt), files) = (args.get(2).and_then(|f| f.to_str()), args.get(3..).unwrap_or_default()) else {
        return Some(2);
    };
    let Some(kind) = Kind::from_extension(fmt) else {
        return Some(2);
    };
    let out = Output::new();
    let claims = Claims::default();
    let handles: Vec<HANDLE> = (0..2)
        .filter_map(|i| {
            let name = crate::wide(format!("Local\\snipping-convert-slot-{i}"));
            unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()
        })
        .collect();
    let slot = (!handles.is_empty()).then(|| {
        let r = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) }.0;
        let won = if (WAIT_OBJECT_0.0..WAIT_OBJECT_0.0 + handles.len() as u32).contains(&r) {
            Some((r - WAIT_OBJECT_0.0) as usize)
        } else if (WAIT_ABANDONED_0.0..WAIT_ABANDONED_0.0 + handles.len() as u32).contains(&r) {
            Some((r - WAIT_ABANDONED_0.0) as usize)
        } else {
            None
        };
        let mut slot = None;
        for (i, h) in handles.into_iter().enumerate() {
            if Some(i) == won {
                slot = Some(CliSlot(h));
            } else {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
        slot
    });
    let mut failures = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let params = Params { animation: matches!(kind, Kind::Gif | Kind::Webp) && crate::anim::is_animated(Path::new(file)), ..Params::new(kind) };
        if let Some(Outcome::Failed(e)) = run_one(&Source::File(PathBuf::from(file)), i + 1, &params, &out, &claims, &|| false) {
            failures.push(format!("{}: {e}", Path::new(file).file_name().unwrap_or(file.as_os_str()).to_string_lossy()));
        }
    }
    drop(slot);
    if !failures.is_empty() {
        message_box(&format!("Snipping couldn't convert:\n\n{}", failures.join("\n")));
        return Some(1);
    }
    Some(0)
}

struct CliSlot(HANDLE);

impl Drop for CliSlot {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn message_box(text: &str) {
    crate::msgbox::show(text);
}
