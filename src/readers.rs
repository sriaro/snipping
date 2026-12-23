use crate::convert::*;
use anyhow::{Context, Result, anyhow, bail, ensure};
use heic::heif::{FourCC, HeifContainer, Item, ItemType};

type Rgba = (Vec<u8>, u32, u32);

pub const RAW_EXTS: &[&str] = &["dng", "cr2", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "raf", "pef", "srw", "mrw", "erf", "kdc", "dcr", "3fr", "mef", "mos", "raw", "rwl", "iiq"];

pub fn is_raw(ext: &str) -> bool {
    RAW_EXTS.contains(&ext)
}

pub fn heic_any(bytes: &[u8]) -> Result<Picture> {
    let info = heic::ImageInfo::from_bytes(bytes).map_err(|e| anyhow!("HEIC: {e:?}"))?;
    check_size(info.width, info.height)?;
    let eight_bit = info.bit_depth <= 8 && !matches!(info.transfer_characteristics, 16 | 18);
    let layout = heic_layout(bytes, eight_bit)?;
    if eight_bit {
        let icc = info.icc_profile.or_else(|| crate::color::from_cicp(info.color_primaries as u8, info.transfer_characteristics as u8));
        return heic(bytes, layout.grid).map(|(px, w, h)| Picture { px: Decoded::Eight(px, w, h), icc });
    }
    let frame = heic::DecoderConfig::new().decode_to_frame(bytes).map_err(|e| anyhow!("HEIC: {e}"))?;
    Ok(Picture { px: Decoded::Deep(crate::deep::from_heic_frame(&frame, layout.alpha_bd)?), icc: info.icc_profile })
}

fn heic(bytes: &[u8], grid: Option<(u32, u32)>) -> Result<Rgba> {
    use heic::{DecoderConfig, HeicError, Limits, PixelLayout};
    let mut limits = Limits::default();
    limits.max_width = Some(MAX_DECODE_SIDE as u64);
    limits.max_height = Some(MAX_DECODE_SIDE as u64);
    limits.max_pixels = Some(MAX_DECODE_PIXELS);
    limits.max_memory_bytes = Some(1 << 30);
    let config = DecoderConfig::new();
    let request = || config.decode_request(bytes).with_output_layout(PixelLayout::Rgba8).with_limits(&limits);
    if let Some((w, h)) = grid {
        check_size(w, h)?;
        let mut px = pixel_buffer(w as usize * h as usize * 4, 0u8)?;
        match request().decode_into(&mut px) {
            Ok((w, h)) => {
                check_size(w, h)?;
                px.truncate(w as usize * h as usize * 4);
                return Ok((px, w, h));
            }
            Err(e) if matches!(e.error(), HeicError::BufferTooSmall { .. }) => {}
            Err(e) => bail!("HEIC: {e}"),
        }
    }
    let out = request().decode().map_err(|e| anyhow!("HEIC: {e}"))?;
    check_size(out.width, out.height)?;
    Ok((out.data, out.width, out.height))
}

fn plain_grid(file: &HeifContainer<'_>, grid: &Item) -> Option<(u32, u32)> {
    let tile = file.get_item(*file.get_item_references(grid.id, FourCC::DIMG).first()?)?;
    tile.hevc_config.as_ref()?;
    let d = file.get_item_data(grid.id).ok()?;
    let n = |at: usize, len: usize| d.get(at..at + len).map(|v| v.iter().fold(0u32, |n, &b| n << 8 | u32::from(b)));
    if d.get(1)? & 1 != 0 { Some((n(4, 4)?, n(8, 4)?)) } else { Some((n(4, 2)?, n(6, 2)?)) }
}

struct HeicLayout {
    grid: Option<(u32, u32)>,
    alpha_bd: Option<u8>,
}

fn heic_layout(bytes: &[u8], eight_bit: bool) -> Result<HeicLayout> {
    let file = heic::heif::parse(bytes, &heic::Unstoppable).map_err(|e| anyhow!("HEIC: {e}"))?;
    let Some(primary) = file.primary_item() else {
        return Ok(HeicLayout { grid: None, alpha_bd: None });
    };
    let (mut todo, mut seen, mut depth) = (vec![primary.id], std::collections::HashSet::new(), None);
    while let Some(id) = todo.pop() {
        let Some(item) = file.get_item(id).filter(|_| seen.insert(id)) else {
            continue;
        };
        if let Some((iw, ih)) = item.dimensions {
            check_size(iw, ih)?;
        }
        let refs = file.get_item_references(id, FourCC::DIMG);
        match item.item_type {
            ItemType::Grid | ItemType::Iovl => todo.extend(refs),
            ItemType::Iden | ItemType::Tmap => todo.extend(refs.first()),
            _ => {
                if let Some(why) = hevc_unsupported(&file, &item) {
                    bail!("HEIC: pictures coded as {why} are not supported");
                }
                depth = depth.or(item.hevc_config.as_ref().map(|c| c.bit_depth_luma_minus8));
            }
        }
    }
    let alpha = ["urn:mpeg:hevc:2015:auxid:1", "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"]
        .into_iter().find_map(|urn| file.find_auxiliary_items(primary.id, urn).first().copied());
    let mut alpha_bd = None;
    if let Some(alpha) = alpha.and_then(|id| file.get_item(id)) {
        if let Some((aw, ah)) = alpha.dimensions {
            check_size(aw, ah)?;
        }
        let Some(config) = &alpha.hevc_config else { bail!("HEIC: transparency that is not a single HEVC picture is not supported") };
        if let Some(why) = hevc_unsupported(&file, &alpha) {
            bail!("HEIC: transparency coded as {why} is not supported");
        }
        if Some(config.bit_depth_luma_minus8) != depth {
            bail!("HEIC: transparency at a different bit depth from the picture is not supported");
        }
        if !primary.transforms.is_empty() {
            bail!("HEIC: transparency on a rotated, mirrored or cropped picture is not supported");
        }
        alpha_bd = Some(config.bit_depth_luma_minus8.saturating_add(8));
    }
    let grid = (eight_bit && alpha.is_none() && primary.item_type == ItemType::Grid && primary.transforms.is_empty())
        .then(|| plain_grid(&file, &primary))
        .flatten();
    Ok(HeicLayout { grid, alpha_bd })
}

fn hevc_unsupported(file: &HeifContainer<'_>, item: &Item) -> Option<&'static str> {
    let config = item.hevc_config.as_ref()?;
    match config.chroma_format {
        0 => return Some("grayscale HEVC"),
        2 => return Some("4:2:2 HEVC"),
        3 => return Some("4:4:4 HEVC"),
        _ => {}
    }
    if config.bit_depth_luma_minus8 > 2 || config.bit_depth_chroma_minus8 > 2 {
        return Some("12-bit HEVC");
    }
    let data = file.get_item_data(item.id).ok()?;
    let size = usize::from(config.length_size_minus_one) + 1;
    let mut at: usize = 0;
    let in_data = std::iter::from_fn(|| {
        let len_end = at.checked_add(size)?;
        let len = data.get(at..len_end)?.iter().try_fold(0usize, |n, &b| n.checked_shl(8).map(|v| v | usize::from(b)))?;
        let unit_end = len_end.checked_add(len)?;
        let unit = data.get(len_end..unit_end)?;
        at = unit_end;
        Some(unit)
    });
    let mut slices = 0;
    for unit in config.nal_units.iter().map(Vec::as_slice).chain(in_data) {
        match unit.first().map(|b| b >> 1 & 0x3f) {
            Some(34) if pps_lossless(unit) => return Some("lossless HEVC"),
            Some(k) if k < 32 && unit.len() >= 2 && unit[0] & 1 == 0 && unit[1] >> 3 == 0 => slices += 1,
            _ => {}
        }
    }
    (slices > 1).then_some("HEVC in several slices")
}

fn pps_lossless(unit: &[u8]) -> bool {
    fn g(bits: &mut impl Iterator<Item = bool>, n: usize) -> Option<()> {
        (0..n).try_for_each(|_| match bits.position(|b| b)? {
            0 => Some(()),
            m => bits.nth(m - 1).map(drop),
        })
    }
    let mut bits = unit.iter().skip(2).flat_map(|b| (0..8).rev().map(move |i| b >> i & 1 == 1));
    let mut read = || {
        g(&mut bits, 2)?;
        bits.nth(6)?;
        g(&mut bits, 3)?;
        bits.nth(1)?;
        if bits.next()? {
            g(&mut bits, 1)?;
        }
        g(&mut bits, 2)?;
        bits.nth(2)?;
        bits.next()
    };
    read().unwrap_or(false)
}

pub fn jpeg2000(bytes: &[u8]) -> Result<Rgba> {
    use hayro_jpeg2000::{ColorSpace, DecodeSettings, DecoderContext, Image};
    let image = Image::new(bytes, &DecodeSettings::default()).map_err(|e| anyhow!("JPEG 2000: {e:?}"))?;
    let (w, h) = (image.width(), image.height());
    check_size(w, h)?;
    let alpha = image.has_alpha();
    let channels = image.color_space().num_channels() as usize;
    ensure!((1..=4).contains(&channels), "JPEG 2000: unsupported channel count");
    let cmyk = matches!(image.color_space(), ColorSpace::CMYK);
    let mut ctx = DecoderContext::default();
    let decoded = image.decode(&mut ctx).map_err(|e| anyhow!("JPEG 2000: {e:?}"))?;
    let data = decoded.data_u8();
    let stride = channels + usize::from(alpha);
    if data.len() < w as usize * h as usize * stride {
        bail!("JPEG 2000: the decoder returned too little data");
    }
    let mut out = pixel_capacity(w as usize * h as usize * 4)?;
    for px in data.chunks_exact(stride).take(w as usize * h as usize) {
        let a = if alpha { px[channels] } else { 255 };
        match channels {
            1 => out.extend_from_slice(&[px[0], px[0], px[0], a]),
            2 => out.extend_from_slice(&[px[0], px[0], px[0], px[1]]),
            3 => out.extend_from_slice(&[px[0], px[1], px[2], a]),
            _ if cmyk => {
                let k = 255 - px[3] as u32;
                let c = |v: u8| ((255 - v as u32) * k / 255) as u8;
                out.extend_from_slice(&[c(px[0]), c(px[1]), c(px[2]), a]);
            }
            _ => out.extend_from_slice(&[px[0], px[1], px[2], a]),
        }
    }
    Ok((out, w, h))
}

pub fn psd(bytes: &[u8]) -> Result<Rgba> {
    let (header, mut data) = bytes.split_first_chunk::<26>().filter(|(h, _)| h.starts_with(b"8BPS")).context("not a Photoshop file")?;
    let [h, w] = [14, 18].map(|at| u32::from_be_bytes(header[at..at + 4].try_into().unwrap()));
    check_size(w, h)?;
    let colours = match &header[24..26] {
        [0, 1] => 1,
        [0, 3] => 3,
        _ => bail!("Photoshop: only RGB and grayscale documents are supported (this one is CMYK, indexed, Lab or similar)"),
    };
    ensure!(header[22..24] == [0, 8], "Photoshop: only 8-bit documents are supported");
    ensure!(header[4..6] == [0, 1], "Photoshop: large documents (PSB) are not supported");
    let channels = u16::from_be_bytes([header[12], header[13]]) as usize;
    ensure!(channels >= colours, "Photoshop: the document has too few channels");

    let mut section = || psd_block(&mut data).context(PSD_TRUNCATED);
    let (_, resources, layers) = (section()?, section()?, section()?);
    ensure!(psd_has_composite(resources).context(PSD_TRUNCATED)?,
        "Photoshop: the document was saved without Maximize Compatibility, so it holds no flattened picture");
    let transparency = channels > colours && psd_merged_transparency(layers);
    let (w, h) = (w as usize, h as usize);
    let wanted = colours + usize::from(transparency);
    let (compression, data) = data.split_first_chunk::<2>().context(PSD_TRUNCATED)?;
    let (mut planes, sizes) = match compression {
        [0, 0] => (data.get(..wanted * h * w).context(PSD_TRUNCATED)?, &[][..]),
        [0, 1] => {
            let (table, planes) = data.split_at_checked(channels * h * 2).context(PSD_TRUNCATED)?;
            let sizes = &table.as_chunks::<2>().0[..wanted * h];
            let least = 2 * w.div_ceil(128);
            let total = sizes.iter().map(|&size| usize::from(u16::from_be_bytes(size)))
                .try_fold(0, |total, size| (size >= least).then_some(total + size)).context(PSD_TRUNCATED)?;
            (planes.get(..total).context(PSD_TRUNCATED)?, sizes)
        }
        _ => bail!("Photoshop: the composite uses a compression that is not supported"),
    };
    let mut row = pixel_buffer(if sizes.is_empty() { 0 } else { w }, 0u8)?;
    let mut sizes = sizes.iter();
    let mut out = pixel_buffer(w * h * 4, 255u8)?;
    for c in 0..wanted {
        let channel = if c == colours { 3 } else { c };
        let gray = colours == 1 && c == 0;
        for dst in out.chunks_exact_mut(w * 4) {
            let size = sizes.next().map_or(w, |&n| usize::from(u16::from_be_bytes(n)));
            let (stored, rest) = planes.split_at(size);
            planes = rest;
            let src = if row.is_empty() {
                stored
            } else {
                unpack_bits(stored, &mut row).context("Photoshop: a row of the composite is cut short")?;
                row.as_slice()
            };
            for (pixel, &value) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                if gray {
                    pixel[..3].fill(value);
                } else {
                    pixel[channel] = value;
                }
            }
        }
    }
    if transparency {
        for p in out.as_chunks_mut::<4>().0.iter_mut() {
            let a = p[3] as i32;
            if a != 0 && a != 255 {
                for c in &mut p[..3] {
                    *c = (((*c as i32 - (255 - a)) * 255 + a / 2) / a).clamp(0, 255) as u8;
                }
            }
        }
    }
    Ok((out, w as u32, h as u32))
}

const PSD_TRUNCATED: &str = "Photoshop: the file is cut off";

fn psd_block<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (size, rest) = input.split_first_chunk::<4>()?;
    let (block, rest) = rest.split_at_checked(u32::from_be_bytes(*size) as usize)?;
    *input = rest;
    Some(block)
}

fn psd_has_composite(mut resources: &[u8]) -> Option<bool> {
    while resources.starts_with(b"8BIM") {
        let header = resources.first_chunk::<7>()?;
        let name = (usize::from(header[6]) + 2) & !1;
        resources = resources.get(6 + name..)?;
        let data = psd_block(&mut resources)?;
        if header[4..6] == 1057u16.to_be_bytes() && data.get(4) == Some(&0) {
            return Some(false);
        }
        resources = resources.get(data.len() % 2..)?;
    }
    Some(true)
}

fn psd_merged_transparency(mut layers: &[u8]) -> bool {
    let negative = |info: &[u8]| info.first_chunk::<2>().is_some_and(|&n| i16::from_be_bytes(n) < 0);
    let Some(info) = psd_block(&mut layers) else { return false };
    if negative(info) {
        return true;
    }
    if psd_block(&mut layers).is_none() {
        return false;
    }
    while let Some((tag, rest)) = layers.split_first_chunk::<8>()
        && matches!(&tag[..4], b"8BIM" | b"8B64")
    {
        layers = rest;
        let Some(data) = psd_block(&mut layers) else { return false };
        match &tag[4..] {
            b"Mtrn" | b"Mt16" | b"Mt32" => return true,
            b"Layr" | b"Lr16" | b"Lr32" if negative(data) => return true,
            _ => {}
        }
        layers = layers.iter().position(|&byte| byte != 0).map_or(&[][..], |at| &layers[at..]);
    }
    false
}

fn unpack_bits(mut packed: &[u8], mut out: &mut [u8]) -> Option<()> {
    while !out.is_empty() {
        let (&code, tail) = packed.split_first()?;
        if code == 128 {
            packed = tail;
            continue;
        }
        let literal = code < 128;
        let len = if literal { usize::from(code) + 1 } else { 257 - usize::from(code) };
        let (data, rest) = tail.split_at_checked(if literal { len } else { 1 })?;
        let (dest, remaining) = out.split_at_mut(len.min(out.len()));
        if literal {
            dest.copy_from_slice(&data[..dest.len()]);
        } else {
            dest.fill(data[0]);
        }
        (packed, out) = (rest, remaining);
    }
    Some(())
}

const MAX_SVG_BYTES: u64 = 64 << 20;

fn without_jpeg_padding(raw: std::sync::Arc<Vec<u8>>) -> std::sync::Arc<Vec<u8>> {
    if !raw.starts_with(&[0xFF, 0xD8]) {
        return raw;
    }
    let mut packed = vec![0xFF, 0xD8];
    let mut at = 2;
    while let Some(skip) = raw[at..].windows(2).position(|w| w[0] == 0xFF && !matches!(w[1], 0x00 | 0x01 | 0xD0..=0xD8 | 0xFF)) {
        at += skip;
        if matches!(raw[at + 1], 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xD9 | 0xDA) {
            break;
        }
        let end = raw.get(at + 2..at + 4).map(|n| at + 2 + usize::from(u16::from_be_bytes([n[0], n[1]])));
        let Some(segment) = end.and_then(|end| raw.get(at..end)).filter(|segment| segment.len() >= 4) else { return raw };
        packed.extend_from_slice(segment);
        at += segment.len();
    }
    if packed.len() == at {
        return raw;
    }
    packed.extend_from_slice(&raw[at..]);
    packed.into()
}

pub fn svg(bytes: &[u8]) -> Result<Rgba> {
    use resvg::{tiny_skia, usvg};
    use std::io::Read;
    let decompressed;
    let data = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut buf = Vec::new();
        flate2::read::GzDecoder::new(bytes).take(MAX_SVG_BYTES + 1).read_to_end(&mut buf).map_err(|e| anyhow!("SVG: {e}"))?;
        if buf.len() as u64 > MAX_SVG_BYTES {
            bail!("SVG: compressed file is too large");
        }
        decompressed = buf;
        decompressed.as_slice()
    } else {
        bytes
    };
    let refused = std::sync::OnceLock::new();
    let mut opt = usvg::Options::default();
    opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
    opt.image_href_resolver.resolve_data = Box::new(|mime, raw, _| {
        if raw.is_empty() {
            return None;
        }
        let refuse = |why: String| {
            let _ = refused.set(why);
            None
        };
        let sniff = |name: &str| {
            let Some((w, h)) = image_dimensions(std::io::Cursor::new(raw.as_slice()), std::path::Path::new(name)) else {
                return refuse("an embedded image can't be read".into());
            };
            check_size(w, h).map_or_else(|e| refuse(format!("an embedded image can't be used: {e}")), Some)
        };
        match mime {
            "image/svg+xml" => refuse("embedded SVG images aren't supported".into()).and(None),
            "image/jpg" | "image/jpeg" => sniff("a.jpg").map(|()| usvg::ImageKind::JPEG(without_jpeg_padding(raw))),
            "image/png" => sniff("a.png").map(|()| usvg::ImageKind::PNG(raw)),
            "image/gif" => sniff("a.gif").map(|()| usvg::ImageKind::GIF(raw)),
            "image/webp" => sniff("a.webp").map(|()| usvg::ImageKind::WEBP(raw)),
            "text/plain" => {
                if raw.starts_with(&[0xFF, 0xD8]) {
                    sniff("a.jpg").map(|()| usvg::ImageKind::JPEG(without_jpeg_padding(raw)))
                } else if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
                    sniff("a.png").map(|()| usvg::ImageKind::PNG(raw))
                } else if raw.starts_with(b"GIF8") {
                    sniff("a.gif").map(|()| usvg::ImageKind::GIF(raw))
                } else if raw.starts_with(b"RIFF") && raw.get(8..12) == Some(b"WEBP") {
                    sniff("a.webp").map(|()| usvg::ImageKind::WEBP(raw))
                } else {
                    refuse("an embedded image has an unsupported format".into()).and(None)
                }
            }
            _ => None,
        }
    });
    if data.windows(5).any(|w| &w[1..] == b"text" && matches!(w[0], b'<' | b':')) {
        opt.fontdb_mut().load_system_fonts();
    }
    let tree = usvg::Tree::from_data(data, &opt).map_err(|e| anyhow!("SVG: {e}"))?;
    if let Some(why) = refused.get() {
        bail!("SVG: {why}");
    }
    let size = tree.size();
    let (sw, sh) = (size.width().max(1.0), size.height().max(1.0));
    let longest = sw.max(sh);
    let scale = if longest < 1024.0 {
        1024.0 / longest
    } else if longest > 8192.0 {
        8192.0 / longest
    } else {
        1.0
    };
    let (w, h) = (((sw * scale).round() as u32).max(1), ((sh * scale).round() as u32).max(1));
    check_size(w, h)?;
    let mut pixmap = tiny_skia::Pixmap::new(w, h).context("SVG: can't allocate the picture")?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(w as f32 / sw, h as f32 / sh), &mut pixmap.as_mut());
    let mut data = pixmap.take();
    for p in data.as_chunks_mut::<4>().0.iter_mut() {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Ok((data, w, h))
}

pub fn raw(bytes: &[u8]) -> Result<Rgba> {
    let img = rawloader::decode(&mut std::io::Cursor::new(bytes)).map_err(|_| anyhow!("RAW: imagepipe: Don't know how to decode image"))?;
    let dim = |v| u32::try_from(v).map_err(|_| anyhow!("RAW: the picture is too large"));
    let (w, h) = (dim(img.width)?, dim(img.height)?);
    check_size(w, h)?;
    let samples = match &img.data {
        rawloader::RawImageData::Integer(d) => d.len(),
        rawloader::RawImageData::Float(d) => d.len(),
    };
    ensure!(matches!(img.cpp, 1 | 3), "RAW: unsupported sample count");
    if samples < img.width.saturating_mul(img.height).saturating_mul(img.cpp) {
        bail!("RAW: the decoder returned too little data");
    }
    let transverse = img.orientation.to_u16() == 7;
    let mut pipeline = imagepipe::Pipeline::new(img);
    if transverse {
        (pipeline.ops.transform.fliph, pipeline.ops.transform.flipv) = (false, true);
    }
    const D65: [f32; 3] = [0.95047, 1.0, 1.08883];
    for (j, row) in pipeline.ops.tolab.xyz_to_cam.iter().enumerate() {
        let (to_e, to_d65): (f32, f32) = (row.iter().sum(), row.iter().zip(D65).map(|(c, w)| c * w).sum());
        if to_e.is_normal() && to_d65.is_normal() {
            for xyz in &mut pipeline.ops.tolab.cam_to_xyz_normalized {
                xyz[j] *= to_d65 / to_e;
            }
        }
    }
    let img = pipeline.output_8bit();
    let (w, h) = (img.width as u32, img.height as u32);
    check_size(w, h)?;
    if img.data.len() < w as usize * h as usize * 3 {
        bail!("RAW: the decoder returned too little data");
    }
    let mut out = pixel_capacity(w as usize * h as usize * 4)?;
    for p in img.data.as_chunks::<3>().0.iter().take(w as usize * h as usize) {
        out.extend_from_slice(&[p[0], p[1], p[2], 255]);
    }
    Ok((out, w, h))
}
