use crate::convert::Kind;
use anyhow::{Result, anyhow, bail};
use moxcms::{ColorProfile, Layout, RenderingIntent, TransformExecutor, TransformOptions};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) const MAX_ICC: usize = 8 << 20;

const MAX_TAGS: usize = 100;
const CACHE_SLOTS: usize = 4;
const MAX_CACHED_ICC: usize = 2 << 20;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

type Exec<T> = Arc<dyn TransformExecutor<T> + Send + Sync>;

struct Cached {
    hash: u64,
    raw: Vec<u8>,
    prof: Arc<ColorProfile>,
    t8: Option<Exec<u8>>,
    t16: Option<Exec<u16>>,
}

fn cache() -> &'static Mutex<Vec<Cached>> {
    static CACHE: OnceLock<Mutex<Vec<Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(CACHE_SLOTS)))
}

fn srgb() -> &'static ColorProfile {
    static SRGB: OnceLock<ColorProfile> = OnceLock::new();
    SRGB.get_or_init(ColorProfile::new_srgb)
}

fn parse_with(icc: &[u8], hash: u64) -> Result<Arc<ColorProfile>> {
    if icc.len() > MAX_ICC {
        bail!("colour profile: too large");
    }
    if icc.len() <= MAX_CACHED_ICC
        && let Some(prof) = crate::par::lock(cache()).iter().find_map(|e| (e.hash == hash && e.raw.as_slice() == icc).then(|| Arc::clone(&e.prof)))
    {
        return Ok(prof);
    }
    let count = icc.get(128..132).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    if count > MAX_TAGS || 132 + 12 * count > icc.len() {
        bail!("colour profile: damaged tag table");
    }
    let mut copy = crate::convert::pixel_capacity(icc.len())?;
    copy.extend_from_slice(icc);
    for tag in copy[132..132 + 12 * count].as_chunks_mut::<12>().0.iter_mut() {
        if matches!(&tag[..4], b"desc" | b"cprt" | b"dmnd" | b"dmdd" | b"vued" | b"targ") {
            tag[0] = 0;
        }
    }
    let prof = Arc::new(ColorProfile::new_from_slice(&copy).map_err(|e| anyhow!("colour profile: {e}"))?);
    if icc.len() <= MAX_CACHED_ICC
        && let Ok(mut raw) = crate::convert::pixel_capacity(icc.len())
    {
        raw.extend_from_slice(icc);
        let mut guard = crate::par::lock(cache());
        if !guard.iter().any(|e| e.hash == hash && e.raw.as_slice() == icc) {
            if guard.len() >= CACHE_SLOTS {
                guard.remove(0);
            }
            guard.push(Cached { hash, raw, prof: Arc::clone(&prof), t8: None, t16: None });
        }
    }
    Ok(prof)
}

pub fn embeds(kind: Kind) -> bool {
    !matches!(kind, Kind::Gif | Kind::Ico)
}

fn options(src: &ColorProfile) -> TransformOptions {
    let mut o = TransformOptions::default();
    if src.is_matrix_shaper() {
        o.rendering_intent = RenderingIntent::RelativeColorimetric;
    }
    o
}

pub fn usable(icc: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let icc = icc.filter(|b| b.len() > 128 && b.len() <= MAX_ICC && b.get(16..20) == Some(b"RGB "))?;
    let src = parse_with(&icc, fnv1a(&icc)).ok()?;
    let t = src.create_transform_8bit(Layout::Rgb, srgb(), Layout::Rgb, options(&src)).ok()?;
    let mut probe = Vec::with_capacity(6 * 6 * 6 * 3);
    for r in 0..6u8 {
        for g in 0..6u8 {
            for b in 0..6u8 {
                probe.extend_from_slice(&[r * 51, g * 51, b * 51]);
            }
        }
    }
    let mut out = vec![0u8; probe.len()];
    t.transform(&probe, &mut out).ok()?;
    let moved = probe.iter().zip(&out).any(|(a, b)| a.abs_diff(*b) > 2);
    moved.then_some(icc)
}

pub fn from_cicp(cp: u8, tc: u8) -> Option<Vec<u8>> {
    if !matches!(tc, 0 | 1 | 6 | 13 | 14 | 15) {
        return None;
    }
    let p = match cp {
        12 => ColorProfile::new_display_p3(),
        9 => ColorProfile::new_bt2020(),
        _ => return None,
    };
    p.encode().ok()
}

fn transform_rows<T: Copy + Default + Send + Sync>(pixels: &[T], width: u32, transform: &(dyn TransformExecutor<T> + Sync)) -> Result<Vec<T>> {
    let mut out = crate::convert::pixel_buffer(pixels.len(), T::default())?;
    let stride = (width as usize * 4).max(4);
    crate::par::rows(&mut out, stride, |y, dst| {
        let src = &pixels[y * stride..y * stride + dst.len()];
        if transform.transform(src, dst).is_err() {
            dst.copy_from_slice(src);
        }
    });
    Ok(out)
}

fn cached_transform<T: Copy + Default>(
    icc: &[u8],
    get: fn(&Cached) -> Option<Exec<T>>,
    set: fn(&mut Cached, Exec<T>),
    make: impl FnOnce(&ColorProfile) -> std::result::Result<Exec<T>, moxcms::CmsError>,
) -> Result<Exec<T>> {
    let hash = fnv1a(icc);
    if icc.len() <= MAX_CACHED_ICC
        && let Some(hit) = crate::par::lock(cache()).iter().find_map(|e| (e.hash == hash && e.raw.as_slice() == icc).then(|| get(e)).flatten())
    {
        return Ok(hit);
    }
    let src = parse_with(icc, hash)?;
    let exec = make(&src).map_err(|e| anyhow!("colour profile: {e}"))?;
    if icc.len() <= MAX_CACHED_ICC
        && let Some(entry) = crate::par::lock(cache()).iter_mut().find(|e| e.hash == hash && e.raw.as_slice() == icc)
    {
        set(entry, Arc::clone(&exec));
    }
    Ok(exec)
}

pub fn to_srgb_8(rgba: &[u8], w: u32, icc: &[u8]) -> Result<Vec<u8>> {
    let t = cached_transform(icc, |e| e.t8.clone(), |e, t| e.t8 = Some(t), |src| src.create_transform_8bit(Layout::Rgba, srgb(), Layout::Rgba, options(src)))?;
    transform_rows(rgba, w, t.as_ref())
}

pub fn to_srgb_16(px: &[u16], w: u32, icc: &[u8]) -> Result<Vec<u16>> {
    let t = cached_transform(icc, |e| e.t16.clone(), |e, t| e.t16 = Some(t), |src| src.create_transform_16bit(Layout::Rgba, srgb(), Layout::Rgba, options(src)))?;
    transform_rows(px, w, t.as_ref())
}
