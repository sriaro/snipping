use crate::convert::*;
use crate::par::rows;
use anyhow::{Result, anyhow, bail};
use std::sync::OnceLock;

pub struct Deep {
    pub px: Vec<u16>,
    pub w: u32,
    pub h: u32,
    pub cp: u8,
    pub tc: u8,
    pub alpha: bool,
    pub icc: Option<Vec<u8>>,
}

const PQ: u8 = 16;
const HLG: u8 = 18;
const BT2020: u8 = 9;
const P3: u8 = 12;

impl Deep {
    pub fn is_hdr(&self) -> bool {
        matches!(self.tc, PQ | HLG)
    }

    fn needs_mapping(&self) -> bool {
        self.is_hdr() || matches!(self.cp, BT2020 | P3) || self.tc == 8 || self.icc.is_some()
    }

    pub fn native_profile(&self) -> Option<Vec<u8>> {
        if self.is_hdr() || self.tc == 8 {
            return None;
        }
        self.icc.clone().or_else(|| crate::color::from_cicp(self.cp, self.tc))
    }
}

const REFERENCE_WHITE: f32 = 203.0;
const PEAK_NITS: f32 = 1000.0;
const OETF_LEN: usize = 16384;

fn build_eotf_lut(kind: u8) -> Vec<f32> {
    (0..=65535u32)
        .map(|v| {
            let e = v as f32 / 65535.0;
            match kind {
                PQ => {
                    let p = e.max(0.0).powf(1.0 / 78.84375);
                    ((p - 0.835_937_5).max(0.0) / (18.851_563 - 18.6875 * p)).max(0.0).powf(1.0 / 0.159_301_76) * 10000.0 / REFERENCE_WHITE
                }
                HLG => if e <= 0.5 { e * e / 3.0 } else { (((e - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.0 },
                8 => e,
                _ => if e <= 0.04045 { e / 12.92 } else { ((e + 0.055) / 1.055).powf(2.4) },
            }
        })
        .collect()
}

fn eotf_lut(tc: u8) -> &'static [f32] {
    static LUTS: [OnceLock<Vec<f32>>; 4] = [const { OnceLock::new() }; 4];
    let (slot, kind) = match tc {
        PQ => (0, PQ),
        HLG => (1, HLG),
        8 => (2, 8),
        _ => (3, 0),
    };
    LUTS[slot].get_or_init(|| build_eotf_lut(kind))
}

fn oetf_lut() -> &'static [f32] {
    static OETF: OnceLock<Vec<f32>> = OnceLock::new();
    OETF.get_or_init(|| {
        (0..OETF_LEN)
            .map(|i| {
                let u = i as f32 / (OETF_LEN - 1) as f32;
                let l = u * u;
                if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 }
            })
            .collect()
    })
}

#[inline]
fn to_oetf(l: f32, oetf: &[f32]) -> f32 {
    if l.is_nan() || l <= 0.0 {
        return 0.0;
    }
    if l <= 0.003_130_8 {
        return l * 12.92;
    }
    if l >= 1.0 {
        return 1.0;
    }
    let pos = l.sqrt() * (OETF_LEN - 1) as f32;
    let idx = (pos as usize).min(OETF_LEN - 2);
    let t = pos - idx as f32;
    oetf[idx] + (oetf[idx + 1] - oetf[idx]) * t
}

fn map_eotf<T: Send>(d: &Deep, out: &mut [T], put: impl Fn(&mut [T; 4], [f32; 3], u16) + Sync) {
    let lut = eotf_lut(d.tc);
    let oetf = oetf_lut();
    let m: [[f32; 3]; 3] = match d.cp {
        BT2020 => [[1.660_491, -0.587_641, -0.072_850], [-0.124_550, 1.132_9, -0.008_350], [-0.018_151, -0.100_579, 1.118_73]],
        P3 => [[1.224_940_1, -0.224_940_1, 0.0], [-0.042_056_9, 1.042_056_9, 0.0], [-0.019_637_6, -0.078_636_1, 1.098_273_7]],
        _ => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    };
    rows(out, d.w as usize * 4, |y, row| {
        let src = &d.px[y * d.w as usize * 4..(y + 1) * d.w as usize * 4];
        for (o, s) in row.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
            let mut lin = [lut[s[0] as usize], lut[s[1] as usize], lut[s[2] as usize]];
            if d.tc == HLG {
                let y = 0.2627 * lin[0] + 0.678 * lin[1] + 0.0593 * lin[2];
                let k = y.max(1e-6).powf(0.2) * PEAK_NITS / REFERENCE_WHITE;
                lin = lin.map(|v| v * k);
            }
            if matches!(d.tc, PQ | HLG) {
                let mx = lin[0].max(lin[1]).max(lin[2]);
                if mx > 1e-6 {
                    let t = if mx <= 0.8 { mx } else { let s = (mx - 0.8) / 0.2; 0.8 + 0.2 * s / (1.0 + s) };
                    lin = lin.map(|v| v * t / mx);
                }
            }
            let srgb = m.map(|r| to_oetf(r[0] * lin[0] + r[1] * lin[1] + r[2] * lin[2], oetf));
            put(o, srgb, s[3]);
        }
    });
}

pub fn to_8bit(d: &Deep) -> Result<Vec<u8>> {
    if d.icc.is_some() && !d.is_hdr() {
        return reduce(&to_srgb16(d)?.px);
    }
    if !d.needs_mapping() {
        return reduce(&d.px);
    }
    let mut out = pixel_buffer(d.w as usize * d.h as usize * 4, 0u8)?;
    map_eotf(d, &mut out, |o, c, a| {
        for k in 0..3 {
            o[k] = (c[k] * 255.0 + 0.5) as u8;
        }
        o[3] = ((a as u32 + 128) / 257) as u8;
    });
    Ok(out)
}

pub fn reduce(px: &[u16]) -> Result<Vec<u8>> {
    let mut out = pixel_buffer(px.len(), 0u8)?;
    crate::par::bands(&mut out, 64 * 1024, |i, dst| {
        let src = &px[i * 64 * 1024..i * 64 * 1024 + dst.len()];
        for (o, &s) in dst.iter_mut().zip(src) {
            *o = ((s as u32 + 128) / 257) as u8;
        }
    });
    Ok(out)
}

fn copied<T: Copy>(px: &[T]) -> Result<Vec<T>> {
    let mut out = pixel_capacity(px.len())?;
    out.extend_from_slice(px);
    Ok(out)
}

pub fn to_srgb16(d: &Deep) -> Result<Deep> {
    let sdr = |px| Ok(Deep { px, w: d.w, h: d.h, cp: 0, tc: 0, alpha: d.alpha, icc: None });
    if !d.needs_mapping() {
        return sdr(copied(&d.px)?);
    }
    if let (Some(icc), false) = (&d.icc, d.is_hdr()) {
        if let Ok(mapped) = crate::color::to_srgb_16(&d.px, d.w, icc) {
            return sdr(mapped);
        }
        if !matches!(d.cp, BT2020 | P3) && d.tc != 8 {
            return sdr(copied(&d.px)?);
        }
    }
    let mut px = pixel_buffer(d.px.len(), 0u16)?;
    map_eotf(d, &mut px, |o, c, a| {
        for k in 0..3 {
            o[k] = (c[k] * 65535.0 + 0.5) as u16;
        }
        o[3] = a;
    });
    sdr(px)
}

pub fn from_rgba16(px: Vec<u16>, w: u32, h: u32, cp: u8, tc: u8) -> Deep {
    let alpha = px.as_chunks::<4>().0.iter().any(|p| p[3] != 65535);
    Deep { px, w, h, cp, tc, alpha, icc: None }
}

pub fn resize(mut d: Deep, mode: ResizeMode, filter: ResizeFilter) -> Result<Deep> {
    use fast_image_resize::{IntoImageView, IntoImageViewMut, MulDiv};
    use fast_image_resize::{PixelType, ResizeOptions, Resizer, images::Image, pixels::U16x4};
    let (w, h) = (d.w, d.h);
    let (nw, nh) = resized_size(w, h, mode);
    if (nw, nh) == (w, h) {
        return Ok(d);
    }
    check_resized(nw, nh)?;
    let pt = || anyhow!("resize: pixel type");
    let mut px = pixel_buffer(nw as usize * nh as usize * 4, 0u16)?;
    {
        let mut src = Image::from_slice_u8(w, h, bytemuck::cast_slice_mut::<u16, u8>(&mut d.px), PixelType::U16x4).map_err(resize_err)?;
        let mut dst = Image::from_slice_u8(nw, nh, bytemuck::cast_slice_mut::<u16, u8>(&mut px), PixelType::U16x4).map_err(resize_err)?;
        let muldiv = MulDiv::default();
        let premultiply = filter != ResizeFilter::Nearest && d.alpha;
        if premultiply {
            muldiv.multiply_alpha_inplace_typed(&mut src.image_view_mut::<U16x4>().ok_or_else(pt)?).map_err(resize_err)?;
        }
        let from = src.image_view::<U16x4>().ok_or_else(pt)?;
        let mut to = dst.image_view_mut::<U16x4>().ok_or_else(pt)?;
        Resizer::new().resize_typed(&from, &mut to, &ResizeOptions::new().resize_alg(resize_alg(filter)).use_alpha(false)).map_err(resize_err)?;
        if premultiply {
            muldiv.divide_alpha_inplace_typed(&mut to).map_err(resize_err)?;
        }
    }
    (d.px, d.w, d.h) = (px, nw, nh);
    Ok(d)
}

pub fn can_hold(kind: Kind) -> bool {
    matches!(kind, Kind::Png)
}

pub fn encode(p: &Params, d: &Deep) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    let mut out = Vec::new();
    let icc = if p.keep_profile { d.native_profile() } else { None };
    let own;
    let sdr: &Deep = if icc.is_some() || !d.needs_mapping() {
        d
    } else {
        own = to_srgb16(d)?;
        &own
    };
    match p.kind {
        Kind::Png => {
            let (level, filter) = png_options(p.png_level);
            let mut enc = image::codecs::png::PngEncoder::new_with_quality(&mut out, level, filter);
            if let Some(i) = icc {
                let _ = enc.set_icc_profile(i);
            }
            let (px, ct) = if sdr.alpha {
                (std::borrow::Cow::Borrowed(&sdr.px[..]), image::ExtendedColorType::Rgba16)
            } else {
                let mut rgb = pixel_capacity(sdr.px.len() / 4 * 3)?;
                for p in sdr.px.as_chunks::<4>().0.iter() {
                    rgb.extend_from_slice(&p[..3]);
                }
                (std::borrow::Cow::Owned(rgb), image::ExtendedColorType::Rgb16)
            };
            enc.write_image(bytemuck::cast_slice(&px), sdr.w, sdr.h, ct)?;
        }
        _ => bail!("{} can't hold more than 8 bits", p.kind.label()),
    }
    Ok(out)
}

pub fn from_heic_frame(f: &heic::hevc::DecodedFrame, alpha_bit_depth: Option<u8>) -> Result<Deep> {
    from_heic_planes(
        (f.width as usize, f.height as usize, [f.crop_left as usize, f.crop_right as usize, f.crop_top as usize, f.crop_bottom as usize], f.chroma_format),
        [&f.y_plane, &f.cb_plane, &f.cr_plane],
        f.alpha_plane.as_deref(),
        (f.bit_depth, alpha_bit_depth, f.full_range, f.matrix_coeffs, f.color_primaries, f.transfer_characteristics),
    )
}

fn from_heic_planes(
    (fw, fh, [cl, cr, ct, cb_], chroma): (usize, usize, [usize; 4], u8),
    [y_plane, cb_plane, cr_plane]: [&[u16]; 3],
    alpha: Option<&[u16]>,
    (bd, alpha_bd, full_range, matrix_coeffs, cp, tc): (u8, Option<u8>, bool, u8, u8, u8),
) -> Result<Deep> {
    if cl + cr >= fw || ct + cb_ >= fh {
        bail!("HEIC: bad crop");
    }
    let (w, h) = (fw - cl - cr, fh - ct - cb_);
    check_size(w as u32, h as u32)?;
    let (sx, sy) = match chroma {
        1 => (1usize, 1usize),
        2 => (1, 0),
        _ => (0, 0),
    };
    let cw = fw.div_ceil(1 << sx);
    let mono = chroma == 0 || cb_plane.is_empty();
    let chroma_len = cw * fh.div_ceil(1 << sy);
    if y_plane.len() < fw * fh || (!mono && (cb_plane.len() < chroma_len || cr_plane.len() < chroma_len)) {
        bail!("HEIC: the decoder returned too little data");
    }
    let bd = bd.clamp(8, 16) as u32;
    let amax = (1u32 << alpha_bd.unwrap_or(bd as u8).clamp(8, 16)) - 1;
    let (kr, kb) = match matrix_coeffs {
        5 | 6 => (0.299f32, 0.114f32),
        9 | 10 => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    let scale = (1u32 << (bd - 8)) as f32;
    let (y_off, y_rng, c_mid, c_rng) =
        if full_range { (0.0, ((1u32 << bd) - 1) as f32, 128.0 * scale, ((1u32 << bd) - 1) as f32) } else { (16.0 * scale, 219.0 * scale, 128.0 * scale, 224.0 * scale) };
    let identity = matrix_coeffs == 0 && !mono && sx == 0 && sy == 0;
    let mut px = pixel_buffer(w * h * 4, 0u16)?;
    rows(&mut px, w * 4, |y, row| {
        let sy_ = y + ct;
        for x in 0..w {
            let sx_ = x + cl;
            let yi = sy_ * fw + sx_;
            let (r, g, b) = if mono {
                let yy = ((y_plane[yi] as f32 - y_off) / y_rng).clamp(0.0, 1.0);
                (yy, yy, yy)
            } else if identity {
                let ci = sy_ * cw + sx_;
                ((cr_plane[ci] as f32 - y_off) / y_rng, (y_plane[yi] as f32 - y_off) / y_rng, (cb_plane[ci] as f32 - y_off) / y_rng)
            } else {
                let yy = ((y_plane[yi] as f32 - y_off) / y_rng).clamp(0.0, 1.0);
                let ci = (sy_ >> sy) * cw + (sx_ >> sx);
                let cb = (cb_plane[ci] as f32 - c_mid) / c_rng;
                let cr_ = (cr_plane[ci] as f32 - c_mid) / c_rng;
                let r = yy + 2.0 * (1.0 - kr) * cr_;
                let b = yy + 2.0 * (1.0 - kb) * cb;
                (r, (yy - kr * r - kb * b) / kg, b)
            };
            let o = &mut row[x * 4..x * 4 + 4];
            o[0] = (r.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
            o[1] = (g.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
            o[2] = (b.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
            o[3] = match alpha {
                Some(a) if a.len() >= w * h => ((a[y * w + x] as u32 * 65535 + amax / 2) / amax).min(65535) as u16,
                _ => 65535,
            };
        }
    });
    Ok(from_rgba16(px, w as u32, h as u32, cp, tc))
}
