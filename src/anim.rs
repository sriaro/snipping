use crate::convert::{self, Kind, Params, check_size, pixel_buffer, pixel_capacity};
use anyhow::{Context, Result, anyhow, bail};
use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

pub(crate) fn le24(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], 0])
}

const MAX_FRAMES: usize = 4000;
const MAX_BYTES: u64 = 512 << 20;
const CANVASES: u64 = 4;
const MAX_OUTPUT: u64 = 2 << 30;
const WEBP_MAX_MS: u32 = 0xff_ffff;

fn shown_ms(ms: u32) -> u32 {
    if ms <= 10 { 100 } else { ms }
}

fn next_delay(remaining: &mut u64, min: u32, max: u32) -> u32 {
    let max = u64::from(max);
    let ticks = if *remaining > max { (*remaining - u64::from(min)).min(max) } else { *remaining };
    *remaining -= ticks;
    ticks as u32
}

pub(crate) fn check(w: u32, h: u32, frames: usize) -> Result<()> {
    check_size(w, h)?;
    if w as u64 * h as u64 * 4 * CANVASES > MAX_BYTES {
        bail!("the animation is too large to convert ({w} x {h})");
    }
    if frames > MAX_FRAMES {
        bail!("the animation is too large to convert ({frames} frames of {w} x {h})");
    }
    Ok(())
}

pub trait Sink {
    fn start(&mut self, w: u32, h: u32, plays: u32) -> Result<()>;
    fn frame(&mut self, rgba: Vec<u8>, ms: u32) -> Result<()>;
}

struct Held<'s> {
    sink: &'s mut dyn Sink,
    w: u32,
    h: u32,
    plays: u32,
    first: Option<(Vec<u8>, u32)>,
    count: usize,
}

impl<'s> Held<'s> {
    fn new(sink: &'s mut dyn Sink, w: u32, h: u32, plays: u32) -> Self {
        Self { sink, w, h, plays, first: None, count: 0 }
    }

    fn push(&mut self, rgba: Vec<u8>, ms: u32) -> Result<()> {
        self.count += 1;
        if self.count == 1 {
            self.first = Some((rgba, ms));
            return Ok(());
        }
        check(self.w, self.h, self.count)?;
        if let Some((first, first_ms)) = self.first.take() {
            self.sink.start(self.w, self.h, self.plays)?;
            self.sink.frame(first, first_ms)?;
        }
        self.sink.frame(rgba, ms)
    }

    fn contains_frame(&self, [x, y, w, h]: [u32; 4]) -> bool {
        w != 0 && h != 0 && w <= self.w && h <= self.h && x <= self.w - w && y <= self.h - h
    }

    fn push_region(&mut self, canvas: &mut [u8], rect: [u32; 4], pixels: &[u8], over: bool, dispose: png::DisposeOp, ms: u32) -> Result<()> {
        let [x, y, w, _] = rect.map(|v| v as usize);
        let mut frame = convert::copied_pixels(canvas)?;
        for (row, src) in pixels.chunks_exact(w * 4).enumerate() {
            let start = ((y + row) * self.w as usize + x) * 4;
            let range = start..start + src.len();
            let dst = &mut frame[range.clone()];
            if over {
                dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(d, s)| blend_over(d, s));
            } else {
                dst.copy_from_slice(src);
            }
            match dispose {
                png::DisposeOp::None => canvas[range].copy_from_slice(dst),
                png::DisposeOp::Background => canvas[range].fill(0),
                png::DisposeOp::Previous => {}
            }
        }
        self.push(frame, ms)
    }

    fn animated(&self) -> bool {
        self.count > 1
    }
}

enum Sniff {
    Png,
    Gif,
    Webp,
    Avif,
}

fn sniff_head(head: &[u8]) -> Option<Sniff> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Sniff::Png)
    } else if head.starts_with(b"GIF8") {
        Some(Sniff::Gif)
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some(Sniff::Webp)
    } else if head.len() >= 12 && &head[4..8] == b"ftyp" && matches!(&head[8..12], b"avif" | b"avis") {
        Some(Sniff::Avif)
    } else {
        None
    }
}

pub fn is_animated(path: &Path) -> bool {
    File::open(path).is_ok_and(|f| animated_in(&mut BufReader::new(f)))
}

pub fn animated_in<R: BufRead + Seek>(r: &mut R) -> bool {
    let mut head = [0u8; 21];
    if r.read_exact(&mut head[..12]).is_err() {
        return false;
    }
    match sniff_head(&head[..12]) {
        Some(Sniff::Png) if r.seek_relative(-12).is_ok() => !matches!(apng_control(r), Ok(None)),
        Some(Sniff::Gif) if r.seek_relative(-12).is_ok() => {
            let mut budget = Budget::SCAN;
            gif_scan(r, 2, false, &mut budget).0 == 2 || budget.spent()
        }
        Some(Sniff::Webp) => r.read_exact(&mut head[12..]).is_ok() && &head[12..16] == b"VP8X" && head[20] & 0x02 != 0,
        Some(Sniff::Avif) => &head[8..12] == b"avis",
        _ => false,
    }
}

pub fn canvas_size(path: &Path) -> Option<(u32, u32)> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 30];
    let n = f.read(&mut head).ok()?;
    let head = &head[..n];
    match sniff_head(head)? {
        Sniff::Gif if head.len() >= 10 => Some((u16::from_le_bytes([head[6], head[7]]) as u32, u16::from_le_bytes([head[8], head[9]]) as u32)),
        Sniff::Png => convert::png_size(head),
        Sniff::Webp if head.get(12..16) == Some(b"VP8X") => webp_header_size(head),
        Sniff::Avif => avif_canvas(&mut BufReader::new(f)),
        _ => None,
    }
}

pub(crate) fn webp_header_size(head: &[u8]) -> Option<(u32, u32)> {
    let header = head.first_chunk::<20>()?;
    if &header[..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return None;
    }
    let riff = u32::from_le_bytes(header[4..8].try_into().ok()?) as u64;
    let size = u32::from_le_bytes(header[16..20].try_into().ok()?) as u64;
    if 12 + size + size % 2 > riff {
        return None;
    }
    match &header[12..16] {
        b"VP8X" if size >= 10 => head.get(24..30).map(|b| (le24(b, 0) + 1, le24(b, 3) + 1)),
        b"VP8 " if size >= 10 => webp_picture_size(&head[20..], true),
        b"VP8L" if size >= 5 => webp_picture_size(&head[20..], false),
        _ => None,
    }
}

const AVIF_PATH: [&[u8; 4]; 6] = [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"];

fn avif_canvas<R: Read + Seek>(r: &mut R) -> Option<(u32, u32)> {
    let end = r.seek(SeekFrom::End(0)).ok()?;
    r.seek(SeekFrom::Start(0)).ok()?;
    let (mut boxes, mut largest) = (0, None);
    avif_boxes(r, end, 0, &mut boxes, &mut largest)?;
    largest
}

fn avif_boxes<R: Read + Seek>(r: &mut R, end: u64, depth: usize, boxes: &mut u32, largest: &mut Option<(u32, u32)>) -> Option<()> {
    let mut at = r.stream_position().ok()?;
    while at < end {
        *boxes += 1;
        if *boxes > 10_000 {
            return None;
        }
        let part = crate::record::read_mp4_box(at, end, &mut |_, header| r.read_exact(header)).ok()??;
        let body_len = part.end - part.body;
        if AVIF_PATH.get(depth).copied() == Some(&part.kind) {
            let skip = if depth + 1 == AVIF_PATH.len() { 8 } else { 0 };
            if body_len < skip {
                return None;
            }
            r.seek(SeekFrom::Start(part.body + skip)).ok()?;
            avif_boxes(r, part.end, depth + 1, boxes, largest)?;
        } else if depth == AVIF_PATH.len() && &part.kind == b"av01" && body_len >= 28 {
            r.seek(SeekFrom::Start(part.body + 24)).ok()?;
            let mut size = [0u8; 4];
            r.read_exact(&mut size).ok()?;
            let size = (u16::from_be_bytes([size[0], size[1]]) as u32, u16::from_be_bytes([size[2], size[3]]) as u32);
            let area = |(w, h): (u32, u32)| w as u64 * h as u64;
            if area(size) > largest.map_or(0, area) {
                *largest = Some(size);
            }
        }
        r.seek(SeekFrom::Start(part.end)).ok()?;
        at = part.end;
    }
    Some(())
}

const GIF_BLOCK_BUDGET: u32 = 1_000_000;

const GIF_SCAN_BYTES: u64 = 16 << 20;

struct Budget {
    blocks: u32,
    bytes: u64,
}

impl Budget {
    const DECODE: Budget = Budget { blocks: GIF_BLOCK_BUDGET, bytes: u64::MAX };
    const SCAN: Budget = Budget { blocks: GIF_BLOCK_BUDGET, bytes: GIF_SCAN_BYTES };

    fn bytes(&mut self, n: u64) -> bool {
        if self.spent() || self.bytes < n {
            *self = Budget { blocks: 0, bytes: 0 };
            return false;
        }
        self.bytes -= n;
        true
    }

    fn block(&mut self, n: u64) -> bool {
        let ok = self.bytes(n);
        if ok {
            self.blocks -= 1;
        }
        ok
    }

    fn spent(&self) -> bool {
        self.blocks == 0 || self.bytes == 0
    }
}

fn skip_sub_blocks<R: Read + Seek>(r: &mut R, budget: &mut Budget) -> bool {
    loop {
        if !budget.block(1) {
            return false;
        }
        let mut n = [0u8; 1];
        if r.read_exact(&mut n).is_err() {
            return false;
        }
        if n[0] == 0 {
            return true;
        }
        if !budget.bytes(n[0] as u64) || r.seek_relative(n[0] as i64).is_err() {
            return false;
        }
    }
}

fn gif_scan<R: Read + Seek>(r: &mut R, limit: usize, want_plays: bool, budget: &mut Budget) -> (usize, u32) {
    let mut screen = [0u8; 13];
    let table = |flags: u8| if flags & 0x80 != 0 { 3 << ((flags & 7) + 1) } else { 0 };
    if r.read_exact(&mut screen).is_err() || !budget.bytes(13 + table(screen[10]) as u64) || r.seek_relative(table(screen[10])).is_err() {
        return (0, 1);
    }
    let (mut pictures, mut plays) = (0, None);
    while pictures < limit && !budget.spent() {
        let mut head = [0u8; 2];
        if r.read_exact(&mut head[..1]).is_err() {
            break;
        }
        match head[0] {
            0x21 => {
                if !budget.bytes(2) || r.read_exact(&mut head[1..]).is_err() {
                    break;
                }
                if want_plays && plays.is_none() && head[1] == 0xFF {
                    let mut buf = [0u8; 255];
                    let mut sub = |buf: &mut [u8; 255]| -> Option<usize> {
                        let mut n = [0u8; 1];
                        (budget.block(1) && r.read_exact(&mut n).is_ok()).then_some(())?;
                        if n[0] == 0 {
                            return Some(0);
                        }
                        (budget.bytes(n[0] as u64) && r.read_exact(&mut buf[..n[0] as usize]).is_ok()).then_some(n[0] as usize)
                    };
                    let Some(n) = sub(&mut buf) else { break };
                    if n == 0 {
                        continue;
                    }
                    if matches!(&buf[..n], b"NETSCAPE2.0" | b"ANIMEXTS1.0") {
                        let Some(m) = sub(&mut buf) else { break };
                        if m == 0 {
                            continue;
                        }
                        if m >= 3 && buf[0] == 1 {
                            let count = u16::from_le_bytes([buf[1], buf[2]]) as u32;
                            plays = Some(if count == 0 { 0 } else { count + 1 });
                        }
                    }
                }
                if !skip_sub_blocks(r, budget) {
                    break;
                }
            }
            0x2C => {
                pictures += 1;
                let (mut d, mut lzw) = ([0u8; 9], [0u8; 2]);
                if r.read_exact(&mut d).is_err()
                    || !budget.bytes(10 + table(d[8]) as u64)
                    || r.seek_relative(table(d[8])).is_err()
                    || !budget.bytes(2)
                    || r.read_exact(&mut lzw).is_err()
                    || !budget.bytes(lzw[1] as u64)
                    || r.seek_relative(lzw[1] as i64).is_err()
                    || !skip_sub_blocks(r, budget)
                {
                    break;
                }
            }
            _ => break,
        }
    }
    (pictures, plays.unwrap_or(1))
}

pub(crate) fn first_frame(path: &Path) -> Result<Option<(Vec<u8>, u32, u32)>> {
    first_frame_of(|sink| decode(path, sink, &|| false))
}

fn first_frame_of(decode: impl FnOnce(&mut dyn Sink) -> Result<bool>) -> Result<Option<(Vec<u8>, u32, u32)>> {
    #[derive(Default)]
    struct First {
        size: (u32, u32),
        px: Option<Vec<u8>>,
    }
    impl Sink for First {
        fn start(&mut self, w: u32, h: u32, _: u32) -> Result<()> {
            self.size = (w, h);
            Ok(())
        }

        fn frame(&mut self, rgba: Vec<u8>, _: u32) -> Result<()> {
            if self.px.is_some() {
                bail!("the first frame is ready");
            }
            self.px = Some(rgba);
            Ok(())
        }
    }
    let mut first = First::default();
    let result = decode(&mut first);
    match first.px {
        Some(px) => Ok(Some((px, first.size.0, first.size.1))),
        None => result.map(|_| None),
    }
}

pub fn decode(path: &Path, sink: &mut dyn Sink, stop: &Stop) -> Result<bool> {
    let mut head = [0u8; 12];
    File::open(path)?.read_exact(&mut head)?;
    if sniff_head(&head).is_none() {
        return Ok(false);
    }
    convert::decode_animation(path, sink, stop)
}

pub(crate) fn decode_bytes(bytes: &[u8], sink: &mut dyn Sink) -> Result<bool> {
    match sniff_head(bytes) {
        Some(Sniff::Png) => apng(bytes, sink),
        Some(Sniff::Gif) => gif(bytes, sink),
        Some(Sniff::Webp) => webp(bytes, sink),
        Some(Sniff::Avif) => avif_in_process(bytes, sink),
        None => Ok(false),
    }
}

fn apng_control(mut r: impl Read + Seek) -> Result<Option<(usize, u32)>> {
    r.seek_relative(8)?;
    let mut header = [0; 8];
    for _ in 0..4096 {
        r.read_exact(&mut header)?;
        let len = u32::from_be_bytes(header[..4].try_into()?);
        match &header[4..] {
            b"IDAT" | b"IEND" => return Ok(None),
            b"acTL" => {
                if len != 8 { bail!("APNG: invalid animation control size"); }
                r.read_exact(&mut header)?;
                let count = u32::from_be_bytes(header[..4].try_into()?) as usize;
                if count == 0 { bail!("APNG: missing frames"); }
                return Ok((count > 1).then_some((count, u32::from_be_bytes(header[4..].try_into()?))));
            }
            _ if len > i32::MAX as u32 => bail!("PNG: invalid chunk size"),
            _ => r.seek_relative(i64::from(len) + 4)?,
        }
    }
    Ok(None)
}

fn apng(bytes: &[u8], sink: &mut dyn Sink) -> Result<bool> {
    let Some((count, plays)) = apng_control(Cursor::new(bytes))? else { return Ok(false) };
    let (w, h) = convert::png_size(bytes).context("APNG: invalid canvas")?;
    check(w, h, count)?;
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: convert::PNG_DECODER_BYTES });
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info()?;
    let control = reader.info().animation_control.context("APNG: missing animation header")?;
    if (control.num_frames as usize, control.num_plays) != (count, plays) || reader.info().size() != (w, h) {
        bail!("APNG: inconsistent animation header");
    }
    let mut held = Held::new(sink, w, h, plays);
    let mut canvas = pixel_buffer(w as usize * h as usize * 4, 0u8)?;
    let mut pixels = pixel_buffer(canvas.len(), 0u8)?;
    if reader.info().frame_control.is_none() {
        reader.next_frame(&mut pixels)?;
    }
    let mut carry = 0.0;
    for _ in 0..count {
        let out = reader.next_frame(&mut pixels)?;
        let f = reader.info().frame_control.context("APNG: missing frame control")?;
        let rect = [f.x_offset, f.y_offset, f.width, f.height];
        if (out.width, out.height) != (f.width, f.height) || !held.contains_frame(rect) {
            bail!("APNG: invalid frame bounds");
        }
        let len = f.width as usize * f.height as usize;
        if reader.info().interlaced && f.width < w {
            let stride = w as usize * out.color_type.samples();
            for y in 1..f.height as usize {
                pixels.copy_within(y * stride..y * stride + out.line_size, y * out.line_size);
            }
        }
        match out.color_type {
            png::ColorType::Rgba => {}
            png::ColorType::GrayscaleAlpha => {
                for i in (0..len).rev() {
                    let (v, a) = (pixels[2 * i], pixels[2 * i + 1]);
                    pixels[4 * i..4 * i + 4].copy_from_slice(&[v, v, v, a]);
                }
            }
            _ => bail!("APNG: unsupported colour type"),
        }
        let denominator = if f.delay_den == 0 { 100 } else { f.delay_den };
        let exact = f64::from(f.delay_num) * 1000.0 / f64::from(denominator) + carry;
        let ms = exact.round() as u32;
        carry = exact - f64::from(ms);
        held.push_region(&mut canvas, rect, &pixels[..len * 4], f.blend_op == png::BlendOp::Over, f.dispose_op, shown_ms(ms))?;
    }
    reader.finish()?;
    Ok(held.animated())
}

fn gif(bytes: &[u8], sink: &mut dyn Sink) -> Result<bool> {
    use image::{AnimationDecoder, ImageDecoder, codecs::gif::GifDecoder};
    let mut budget = Budget::DECODE;
    let (pictures, plays) = gif_scan(&mut Cursor::new(bytes), MAX_FRAMES + 1, true, &mut budget);
    let whole = !budget.spent();
    let mut decoder = GifDecoder::new(Cursor::new(bytes)).map_err(|e| anyhow!("GIF: {e}"))?;
    let (w, h) = decoder.dimensions();
    check_size(w, h)?;
    let mut limits = image::Limits::no_limits();
    limits.max_alloc = Some(w as u64 * h as u64 * 4 * 3 + (16 << 20));
    decoder.set_limits(limits).map_err(|e| anyhow!("GIF: {e}"))?;
    if pictures < 2 && whole {
        return Ok(false);
    }
    if pictures >= 2 {
        check(w, h, pictures)?;
    }
    let mut held = Held::new(sink, w, h, plays);
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|e| match e {
            image::ImageError::Limits(_) => {
                anyhow!("GIF: a picture is far larger than the {w} x {h} canvas")
            }
            e => anyhow!("GIF: {e}"),
        })?;
        let (n, d) = frame.delay().numer_denom_ms();
        let ms = shown_ms((n as f64 / d.max(1) as f64).round() as u32);
        let buf = frame.into_buffer();
        if buf.dimensions() != (w, h) {
            bail!("GIF: frame size differs from the canvas");
        }
        held.push(buf.into_raw(), ms)?;
    }
    if whole && held.count != pictures {
        bail!("GIF: expected {pictures} frames, decoded {}", held.count);
    }
    Ok(held.animated())
}

fn webp(bytes: &[u8], sink: &mut dyn Sink) -> Result<bool> {
    let riff = webp_riff(bytes)?;
    let Some((w, h, n)) = webp_layout_in(riff)? else {
        return Ok(false);
    };
    if n < 2 {
        return Ok(false);
    }
    check(w, h, n)?;
    catch_unwind(AssertUnwindSafe(|| webp_frames(riff, (w, h, n), sink))).unwrap_or_else(|_| Err(anyhow!("WebP: the file is damaged")))
}

fn webp_riff(bytes: &[u8]) -> Result<&[u8]> {
    let Some(header) = bytes.first_chunk::<12>() else { return Ok(&[]) };
    if &header[..4] != b"RIFF" || &header[8..] != b"WEBP" {
        return Ok(&[]);
    }
    let size = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    let end = size.saturating_add(8);
    if end > bytes.len() && bytes.get(12..16) == Some(b"VP8X") && bytes.get(20).is_some_and(|flags| flags & 2 != 0) {
        bail!("WebP: the animation is incomplete");
    }
    Ok(&bytes[..bytes.len().min(end)])
}

fn webp_chunks(mut bytes: &[u8]) -> impl Iterator<Item = (&[u8; 4], Option<&[u8]>)> {
    std::iter::from_fn(move || {
        let (head, body) = bytes.split_first_chunk::<8>()?;
        let [tag, size]: &[[u8; 4]; 2] = head.as_chunks::<4>().0.try_into().unwrap();
        let size = u32::from_le_bytes(*size) as usize;
        let Some((chunk, rest)) = size.checked_add(size % 2).and_then(|padded| body.split_at_checked(padded)) else {
            bytes = &[];
            return Some((tag, None));
        };
        bytes = rest;
        Some((tag, Some(&chunk[..size])))
    })
}

pub(crate) fn webp_layout(bytes: &[u8]) -> Result<Option<(u32, u32, usize)>> {
    webp_layout_in(webp_riff(bytes)?)
}

fn webp_layout_in(bytes: &[u8]) -> Result<Option<(u32, u32, usize)>> {
    let mut chunks = webp_chunks(bytes.get(12..).unwrap_or_default());
    let Some((b"VP8X", Some(_))) = chunks.next() else { return Ok(None) };
    let Some((cw, ch)) = webp_header_size(bytes) else { return Ok(None) };
    let mut frames = 0;
    for (tag, chunk) in chunks {
        let Some(chunk) = chunk else {
            if matches!(tag, b"ANIM" | b"ANMF" | b"VP8 " | b"VP8L") {
                bail!("WebP: the file is damaged");
            }
            break;
        };
        match tag {
            b"VP8 " | b"VP8L" => {
                let (w, h) = webp_picture_size(chunk, tag == b"VP8 ").ok_or_else(|| anyhow!("WebP: the picture header is damaged"))?;
                if (w, h) != (cw, ch) {
                    bail!("WebP: a picture is {w} x {h} but the canvas is {cw} x {ch}");
                }
            }
            b"ANMF" => {
                frames += 1;
                let Some((head, sub)) = chunk.split_first_chunk::<16>() else { bail!("WebP: frame {frames} is damaged") };
                let (fx, fy, fw, fh) = (2 * le24(head, 0), 2 * le24(head, 3), le24(head, 6) + 1, le24(head, 9) + 1);
                if fx + fw > cw || fy + fh > ch {
                    bail!("WebP: frame {frames} lies outside the canvas");
                }
                let mut picture = None;
                for (tag, part) in webp_chunks(sub) {
                    let part = part.ok_or_else(|| anyhow!("WebP: frame {frames} is damaged"))?;
                    if matches!(tag, b"VP8 " | b"VP8L") {
                        picture = webp_picture_size(part, tag == b"VP8 ");
                        break;
                    }
                }
                let Some((pw, ph)) = picture else { bail!("WebP: frame {frames} has no picture") };
                if (pw, ph) != (fw, fh) {
                    bail!("WebP: frame {frames} is {fw} x {fh} but its picture is {pw} x {ph}");
                }
            }
            _ => {}
        }
    }
    Ok(Some((cw, ch, frames)))
}

pub(crate) fn webp_picture_size(bits: &[u8], lossy: bool) -> Option<(u32, u32)> {
    if lossy {
        let b = bits.get(..10)?;
        let side = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as u32 & 0x3FFF;
        (b[3..6] == [0x9D, 0x01, 0x2A]).then(|| (side(6), side(8)))
    } else {
        let b = bits.get(..5)?;
        let v = u32::from_le_bytes([b[1], b[2], b[3], b[4]]);
        (b[0] == 0x2F).then_some(((v & 0x3FFF) + 1, ((v >> 14) & 0x3FFF) + 1))
    }
}

fn webp_frames(bytes: &[u8], expected: (u32, u32, usize), sink: &mut dyn Sink) -> Result<bool> {
    use zenwebp::{
        decoder::LoopCount,
        mux::{BlendMethod, DisposeMethod, WebPDemuxer},
    };
    let demux = WebPDemuxer::new(bytes).map_err(|e| anyhow!("WebP: {e}"))?;
    let (w, h, n) = expected;
    if !demux.is_animated() || (demux.canvas_width(), demux.canvas_height(), demux.frame_count() as usize) != expected {
        bail!("WebP: the animation does not match its frame headers");
    }
    let plays = match demux.loop_count() {
        LoopCount::Forever => 0,
        LoopCount::Times(n) => n.get() as u32,
    };
    let mut canvas = pixel_buffer(w as usize * h as usize * 4, 0u8)?;
    let mut held = Held::new(sink, w, h, plays);
    let mut still = Vec::new();
    for f in demux.frames() {
        let rect = [f.x_offset, f.y_offset, f.width, f.height];
        if !held.contains_frame(rect) {
            bail!("WebP: frame {} of {n} is damaged", held.count + 1);
        }
        if webp_picture_size(f.bitstream, f.is_lossy).is_some_and(|s| s != (f.width, f.height)) {
            bail!("WebP: a frame differs from its header");
        }
        write_still_webp(&mut still, &f)?;
        let (px, fw, fh) = zenwebp::oneshot::decode_rgba(&still).map_err(|e| anyhow!("WebP: {e}"))?;
        if (fw, fh) != (f.width, f.height) || px.len() != fw as usize * fh as usize * 4 {
            bail!("WebP: a frame differs from its header");
        }
        let dispose = if f.dispose == DisposeMethod::Background { png::DisposeOp::Background } else { png::DisposeOp::None };
        held.push_region(&mut canvas, rect, &px, f.blend == BlendMethod::AlphaBlend, dispose, shown_ms(f.duration_ms))?;
    }
    if held.count != n {
        bail!("WebP: frame {} of {n} is damaged", held.count + 1);
    }
    Ok(held.animated())
}

fn write_still_webp(out: &mut Vec<u8>, f: &zenwebp::mux::DemuxFrame) -> Result<()> {
    let padded = |n: usize| n + n % 2;
    let chunk = |out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(tag);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out.resize(out.len() + data.len() % 2, 0);
    };
    let alpha_bytes = f.alpha_data.map_or(0, |alpha| 26 + padded(alpha.len()));
    out.clear();
    out.try_reserve(20 + alpha_bytes + padded(f.bitstream.len()))?;
    out.extend_from_slice(b"RIFF\0\0\0\0WEBP");
    if let Some(alpha) = f.alpha_data {
        let [w0, w1, w2] = u24(f.width - 1);
        let [h0, h1, h2] = u24(f.height - 1);
        chunk(out, b"VP8X", &[0x10, 0, 0, 0, w0, w1, w2, h0, h1, h2]);
        chunk(out, b"ALPH", alpha);
    }
    let data_start = out.len() + 8;
    chunk(out, if f.is_lossy { b"VP8 " } else { b"VP8L" }, f.bitstream);
    if !f.is_lossy && f.bitstream.len() >= 5 {
        out[data_start + 4] |= 0x10;
    }
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(())
}

fn blend_over(d: &mut [u8], s: &[u8]) {
    let (sa, da) = (s[3] as u32, d[3] as u32);
    if sa == 255 || da == 0 {
        d.copy_from_slice(s);
        return;
    }
    if sa == 0 {
        return;
    }
    let dw = da * (255 - sa);
    let a = sa * 255 + dw;
    for k in 0..3 {
        d[k] = ((s[k] as u32 * sa * 255 + d[k] as u32 * dw + a / 2) / a) as u8;
    }
    d[3] = ((a + 127) / 255) as u8;
}

fn avif_in_process(bytes: &[u8], sink: &mut dyn Sink) -> Result<bool> {
    let config = zenavif::DecoderConfig::new().threads(1).frame_size_limit(convert::MAX_DECODE_PIXELS.min(u32::MAX as u64) as u32);
    let mut dec = match zenavif::AnimationDecoder::new(bytes, &config) {
        Ok(dec) => dec,
        Err(e) if bytes.get(8..12) == Some(b"avis") => bail!("AVIF: {e}"),
        Err(_) => return Ok(false),
    };
    let n = dec.info().frame_count;
    if n < 2 {
        return Ok(false);
    }
    let stated = avif_canvas(&mut Cursor::new(bytes));
    let first = dec.next_frame(&zenavif::Unstoppable).map_err(|e| anyhow!("AVIF: {e}"))?.context("AVIF: missing first frame")?;
    let (px, w, h) = convert::pixels_to_rgba8(&first.pixels)?;
    match stated {
        None => bail!("AVIF: the file states no picture size"),
        Some((sw, sh)) if w as u64 * h as u64 > sw as u64 * sh as u64 => bail!("AVIF: the frames are {w} x {h} but the file states {sw} x {sh}"),
        Some(_) => {}
    }
    check(w, h, n)?;
    let plays = u32::try_from(dec.info().loop_count).unwrap_or(u32::MAX);
    let mut held = Held::new(sink, w, h, plays);
    held.push(px, shown_ms(first.duration_ms))?;
    loop {
        match dec.next_frame(&zenavif::Unstoppable) {
            Ok(Some(f)) => {
                let (px, fw, fh) = convert::pixels_to_rgba8(&f.pixels)?;
                if (fw, fh) != (w, h) {
                    bail!("AVIF: the frames differ in size");
                }
                held.push(px, shown_ms(f.duration_ms))?;
            }
            Ok(None) if held.count == n => break,
            Ok(None) => bail!("AVIF: expected {n} frames, decoded {}", held.count),
            Err(e) => bail!("AVIF: {e}"),
        }
    }
    Ok(held.animated())
}

#[derive(Debug)]
pub struct Stopped;

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the conversion was cancelled")
    }
}

impl Error for Stopped {}

pub type Stop<'a> = dyn Fn() -> bool + Sync + 'a;

pub fn convert<W: Write + Seek>(path: &Path, p: &Params, out: W, stop: &Stop) -> Result<Option<(u32, u32)>> {
    if !matches!(p.kind, Kind::Gif | Kind::Webp) {
        bail!("only GIF and WebP can hold an animation");
    }
    let mut writer = Writer { p, out: Some(out), enc: None, source: (0, 0), size: 0, stop };
    decode(path, &mut writer, stop)?.then(|| match writer.enc {
        Some(Encoding::Gif(g)) => g.finish(),
        Some(Encoding::Webp(mut w)) => {
            w.out.left += 4;
            w.finish()
        }
        None => bail!("the animation has no frames"),
    }).transpose()
}

struct Writer<'p, W: Write + Seek> {
    p: &'p Params,
    out: Option<W>,
    enc: Option<Encoding<'p, W>>,
    source: (u32, u32),
    size: usize,
    stop: &'p Stop<'p>,
}

enum Encoding<'p, W: Write + Seek> {
    Gif(GifWriter<'p, Capped<W>>),
    Webp(WebpWriter<Capped<W>>),
}

impl<W: Write + Seek> Sink for Writer<'_, W> {
    fn start(&mut self, w: u32, h: u32, plays: u32) -> Result<()> {
        self.source = (w, h);
        let (w, h) = if let Some((mode, _)) = self.p.resize {
            let (nw, nh) = convert::resized_size(w, h, mode);
            convert::check_resized(nw, nh)?;
            (nw, nh)
        } else {
            (w, h)
        };
        check(w, h, 0)?;
        let mut out = Capped { inner: self.out.take().context("the animation started twice")?, left: MAX_OUTPUT };
        self.size = w as usize * h as usize * 4;
        self.enc = Some(match self.p.kind {
            Kind::Gif => Encoding::Gif(GifWriter { p: self.p, enc: gif_encoder(out, w, h, plays)?, w: w as usize, h: h as usize, t: 0, written: 0, waiting: None, ready: None, canvas: Vec::new(), plays, first_clear: None }),
            _ => {
                let cfg = convert::webp_config(self.p, w, h)?;
                let head = webp_anim_head(w, h, plays);
                out.write_all(&head)?;
                Encoding::Webp(WebpWriter { out, cfg, w: w as usize, h: h as usize, prev: Vec::new(), len: head.len() as u64, written: 0 })
            }
        });
        Ok(())
    }

    fn frame(&mut self, rgba: Vec<u8>, ms: u32) -> Result<()> {
        let rgba = if let Some((mode, filter)) = self.p.resize { convert::resize(rgba, self.source.0, self.source.1, mode, filter)?.0 } else { rgba };
        if (self.stop)() {
            return Err(Stopped.into());
        }
        if rgba.len() != self.size {
            bail!("the animation's frames don't match its size");
        }
        match &mut self.enc {
            Some(Encoding::Gif(g)) => g.frame(rgba, ms),
            Some(Encoding::Webp(w)) => w.frame(rgba, ms),
            None => bail!("the animation's frames don't match its size"),
        }
    }
}

struct Capped<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(io::Error::other(format!("the result would be larger than {} GB", MAX_OUTPUT >> 30)));
        }
        let n = self.inner.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for Capped<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn gif_err(e: gif::EncodingError) -> anyhow::Error {
    match e {
        gif::EncodingError::Io(e) => e.into(),
        e => anyhow!("GIF: {e}"),
    }
}

fn gif_encoder<W: Write>(out: W, w: u32, h: u32, plays: u32) -> Result<gif::Encoder<W>> {
    use gif::Repeat;
    if w > u16::MAX as u32 || h > u16::MAX as u32 {
        bail!("GIF can't be larger than 65535 px");
    }
    let mut enc = gif::Encoder::new(out, w as u16, h as u16, &[]).map_err(gif_err)?;
    match plays {
        0 => enc.set_repeat(Repeat::Infinite).map_err(gif_err)?,
        1 => {}
        n => enc.set_repeat(Repeat::Finite((n - 1).min(u16::MAX as u32) as u16)).map_err(gif_err)?,
    }
    Ok(enc)
}

pub fn still_gif(p: &Params, w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut enc = gif_encoder(Vec::new(), w, h, 1)?;
    let mut frame = gif_picture(p, rgba, w as usize, [0, 0, w as usize, h as usize], None, false)?;
    frame.dispose = gif::DisposalMethod::Keep;
    frame.delay = 10;
    enc.write_frame(&frame).map_err(gif_err)?;
    enc.into_inner().map_err(gif_err)
}

fn gif_picture(p: &Params, pic: &[u8], w: usize, rect: [usize; 4], under: Option<&[u8]>, clears: bool) -> Result<gif::Frame<'static>> {
    let [x0, y0, x1, y1] = rect;
    let (rw, rh) = (x1 - x0, y1 - y0);
    let sub = if under.is_none() && rw == w && rw * rh * 4 == pic.len() {
        Cow::Borrowed(pic)
    } else {
        let mut sub = pixel_capacity(rw * rh * 4)?;
        if let Some(u) = under {
            for y in y0..y1 {
                let row = &pic[(y * w + x0) * 4..(y * w + x1) * 4];
                let old = &u[(y * w + x0) * 4..(y * w + x1) * 4];
                for (c, o) in row.as_chunks::<4>().0.iter().zip(old.as_chunks::<4>().0) {
                    sub.extend_from_slice(if c == o { &[0, 0, 0, 0] } else { c });
                }
            }
        } else {
            crate::recfmt::copy_subrect(pic, w, rect, &mut sub);
        }
        Cow::Owned(sub)
    };
    let mut q = crate::recfmt::quantize_animation(&sub, rw, rh, (p.gif_speed <= 3) as u8 + (p.gif_speed <= 15) as u8, clears);
    if clears && q.transparent.is_none() && q.palette.len() < 256 * 3 {
        q.transparent = Some((q.palette.len() / 3) as u8);
        q.palette.extend_from_slice(&[0, 0, 0]);
    }
    Ok(q.into_frame(rect))
}

struct GifWriter<'p, W: Write> {
    p: &'p Params,
    enc: gif::Encoder<W>,
    w: usize,
    h: usize,
    t: u64,
    written: usize,
    waiting: Option<(Vec<u8>, u64)>,
    ready: Option<(Vec<u8>, u64)>,
    canvas: Vec<u8>,
    plays: u32,
    first_clear: Option<Vec<u64>>,
}

fn gif_hold_frame() -> gif::Frame<'static> {
    gif::Frame { width: 1, height: 1, palette: Some(vec![0, 0, 0]), transparent: Some(0), buffer: Cow::Owned(vec![0]), ..gif::Frame::default() }
}

fn gif_frame_boundary(at: u64, start: u64, unchanged: bool) -> Option<u64> {
    (!unchanged && start.saturating_sub(at) >= 2).then_some(start)
}

impl<'p, W: Write> GifWriter<'p, W> {
    fn frame(&mut self, mut pic: Vec<u8>, ms: u32) -> Result<()> {
        for c in pic.as_chunks_mut::<4>().0 {
            if c[3] >= 128 {
                c[3] = 255;
            } else {
                c.fill(0);
            }
        }
        let start = (self.t + 5) / 10;
        self.t += u64::from(ms);
        let mut next = start;
        if let Some((prev, at)) = self.waiting.take() {
            if let Some(boundary) = gif_frame_boundary(at, start, prev == pic) {
                self.put(prev, boundary - at)?;
                next = boundary;
            } else {
                next = at;
            }
        }
        self.waiting = Some((pic, next));
        Ok(())
    }

    fn put(&mut self, pic: Vec<u8>, delay: u64) -> Result<()> {
        if let Some((prev, d)) = self.ready.take() {
            let gone = turned_clear(&prev, self.w, |i| pic[i * 4 + 3] == 0);
            self.write(prev, d, gone)?;
        }
        self.ready = Some((pic, delay));
        Ok(())
    }

    fn write(&mut self, mut pic: Vec<u8>, delay: u64, gone: Option<[usize; 4]>) -> Result<()> {
        use gif::DisposalMethod;
        let (w, h) = (self.w, self.h);
        if self.canvas.is_empty() && self.plays != 1 {
            let mut clear = pixel_buffer((w * h).div_ceil(64), 0u64)?;
            for (i, c) in pic.as_chunks::<4>().0.iter().enumerate() {
                if c[3] == 0 {
                    clear[i / 64] |= 1 << (i % 64);
                }
            }
            self.first_clear = clear.iter().any(|&b| b != 0).then_some(clear);
        }
        let changed = if self.canvas.is_empty() { Some([0, 0, w, h]) } else { changed_rect(&self.canvas, &pic, w, h) };
        let rect = changed.into_iter().chain(gone).reduce(merge_bounds);
        let under = (!self.canvas.is_empty()).then_some(&self.canvas[..]);
        let mut frame = match rect {
            Some(r) => gif_picture(self.p, &pic, w, r, under, gone.is_some())?,
            None => gif_hold_frame(),
        };
        let mut remaining = delay.max(2);
        let mut first = true;
        let mut hold = None;
        while remaining > 0 {
            self.written += 1;
            check(w as u32, h as u32, self.written)?;
            let cs = next_delay(&mut remaining, 2, u32::from(u16::MAX));
            let clear = remaining == 0 && gone.is_some();
            let part = if first || clear { &mut frame } else { hold.get_or_insert_with(gif_hold_frame) };
            part.delay = cs as u16;
            part.dispose = if clear { DisposalMethod::Background } else { DisposalMethod::Keep };
            self.enc.write_frame(part).map_err(gif_err)?;
            first = false;
        }
        if let (Some(_), Some([x0, y0, x1, y1])) = (gone, rect) {
            for y in y0..y1 {
                pic[(y * w + x0) * 4..(y * w + x1) * 4].fill(0);
            }
        }
        self.canvas = pic;
        Ok(())
    }

    fn finish(mut self) -> Result<(u32, u32)> {
        if let Some((prev, at)) = self.waiting.take() {
            let end = (self.t + 5) / 10;
            self.put(prev, end.saturating_sub(at))?;
        }
        if let Some((last, d)) = self.ready.take() {
            let gone = self.first_clear.as_ref().and_then(|clear| turned_clear(&last, self.w, |i| (clear[i / 64] >> (i % 64)) & 1 != 0));
            self.write(last, d, gone)?;
        }
        self.enc.into_inner().map_err(gif_err)?.flush()?;
        Ok((self.w as u32, self.h as u32))
    }
}

fn merge_bounds(a: [usize; 4], b: [usize; 4]) -> [usize; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn changed_rect(prev: &[u8], cur: &[u8], w: usize, h: usize) -> Option<[usize; 4]> {
    let differs = |(a, b): (&[u8; 4], &[u8; 4])| a != b;
    let changes = (0..h).filter_map(|y| {
        let row = y * w * 4..(y + 1) * w * 4;
        let (a, b) = (&prev[row.clone()], &cur[row]);
        if a == b {
            return None;
        }
        let mut pairs = a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0);
        let first = pairs.clone().position(differs)?;
        let last = pairs.rposition(differs).unwrap_or(first);
        Some([first, y, last + 1, y + 1])
    });
    change_bounds(changes, w)
}

fn change_bounds(mut changes: impl DoubleEndedIterator<Item = [usize; 4]>, w: usize) -> Option<[usize; 4]> {
    let mut bounds = changes.next()?;
    while bounds[0] != 0 || bounds[2] != w {
        let Some(next) = changes.next() else { return Some(bounds) };
        bounds = merge_bounds(bounds, next);
    }
    Some(changes.next_back().map_or(bounds, |last| merge_bounds(bounds, last)))
}

fn turned_clear(pic: &[u8], w: usize, clear: impl Fn(usize) -> bool) -> Option<[usize; 4]> {
    let changes = pic.chunks_exact(w * 4).enumerate().filter_map(|(y, row)| {
        let gone = |x: &usize| row[x * 4 + 3] != 0 && clear(y * w + x);
        let first = (0..w).find(gone)?;
        let last = (first..w).rfind(gone).unwrap_or(first);
        Some([first, y, last + 1, y + 1])
    });
    change_bounds(changes, w)
}

struct WebpWriter<W: Write + Seek> {
    out: W,
    cfg: zenwebp::EncoderConfig,
    w: usize,
    h: usize,
    prev: Vec<u8>,
    len: u64,
    written: usize,
}

impl<W: Write + Seek> WebpWriter<W> {
    fn frame(&mut self, rgba: Vec<u8>, ms: u32) -> Result<()> {
        let (w, h) = (self.w, self.h);
        let [x0, y0, x1, y1] = if self.prev.is_empty() {
            [0, 0, w, h]
        } else {
            match changed_rect(&self.prev, &rgba, w, h) {
                Some(bounds) => align_webp_bounds(bounds, (w, h)),
                None => [0, 0, 1, 1],
            }
        };
        let (fw, fh) = (x1 - x0, y1 - y0);
        let sub = if (fw, fh) == (w, h) {
            Cow::Borrowed(&rgba[..])
        } else {
            let mut s = pixel_capacity(fw * fh * 4)?;
            crate::recfmt::copy_subrect(&rgba, w, [x0, y0, x1, y1], &mut s);
            Cow::Owned(s)
        };
        let (pixels, layout) = convert::webp_pixels(&sub)?;
        let still = zenwebp::EncodeRequest::new(&self.cfg, &pixels, layout, fw as u32, fh as u32).encode().map_err(|e| anyhow!("WebP: {e}"))?;
        let chunks = webp_still_chunks(&still);
        let mut remaining = u64::from(shown_ms(ms));
        while remaining > 0 {
            self.written += 1;
            check(w as u32, h as u32, self.written)?;
            let span = next_delay(&mut remaining, 11, WEBP_MAX_MS);
            let head = webp_frame_head([x0, y0, fw, fh].map(|v| v as u32), span, chunks.len())?;
            self.out.write_all(&head)?;
            self.out.write_all(chunks)?;
            self.len += (head.len() + chunks.len()) as u64;
        }
        self.prev = rgba;
        Ok(())
    }

    fn finish(mut self) -> Result<(u32, u32)> {
        let size = u32::try_from(self.len - 8).map_err(|_| anyhow!("the result would be larger than 4 GB"))?;
        self.out.seek(SeekFrom::Start(4))?;
        self.out.write_all(&size.to_le_bytes())?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        Ok((self.w as u32, self.h as u32))
    }
}

pub(crate) fn align_webp_bounds([x0, y0, x1, y1]: [usize; 4], (w, h): (usize, usize)) -> [usize; 4] {
    [x0 & !1, y0 & !1, ((x1 + 1) & !1).min(w), ((y1 + 1) & !1).min(h)]
}

pub(crate) fn webp_anim_head(w: u32, h: u32, plays: u32) -> Vec<u8> {
    let mut head = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
    head.extend_from_slice(&10u32.to_le_bytes());
    head.extend_from_slice(&[0x12, 0, 0, 0]);
    head.extend_from_slice(&u24(w - 1));
    head.extend_from_slice(&u24(h - 1));
    head.extend_from_slice(b"ANIM");
    head.extend_from_slice(&6u32.to_le_bytes());
    head.extend_from_slice(&[0, 0, 0, 0]);
    head.extend_from_slice(&(plays.min(u16::MAX as u32) as u16).to_le_bytes());
    head
}

pub(crate) fn webp_still_chunks(still: &[u8]) -> &[u8] {
    let body = still.get(12..).unwrap_or_default();
    if body.starts_with(b"VP8X") { body.get(18..).unwrap_or_default() } else { body }
}

pub(crate) fn webp_frame_head([x, y, w, h]: [u32; 4], ms: u32, chunks: usize) -> Result<Vec<u8>> {
    let size = u32::try_from(chunks)?.checked_add(16).context("WebP: the frame is too large")?;
    if ms > WEBP_MAX_MS {
        bail!("WebP: the frame duration is too long");
    }
    let mut head = b"ANMF".to_vec();
    head.extend_from_slice(&size.to_le_bytes());
    for v in [x / 2, y / 2, w.saturating_sub(1), h.saturating_sub(1), ms] {
        head.extend_from_slice(&u24(v));
    }
    head.push(2);
    Ok(head)
}

fn u24(v: u32) -> [u8; 3] {
    let b = v.to_le_bytes();
    [b[0], b[1], b[2]]
}
