use crate::anim::{align_webp_bounds, webp_anim_head, webp_frame_head, webp_still_chunks};
use crate::convert::{Folders, PartFile};
use crate::mp4::Mp4Writer;
use crate::privacy::Coverage;
use crate::par::{parallel_pair, spawn_value, workers};
use anyhow::{Result, anyhow, bail};
use gif::{DisposalMethod, Encoder, Frame, Repeat};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

#[derive(Clone, Copy, PartialEq)]
pub struct Settings {
    pub webp: bool,
    pub mp4: bool,
    pub fps: u8,
    pub scale: u8,
    pub quality: u8,
    pub filter: u8,
    pub dither: bool,
    pub pointer: u8,
    pub max_secs: u32,
    pub countdown: u8,
}

pub const COUNTDOWN: [u8; 4] = [0, 3, 5, 10];
pub const FPS: [u8; 5] = [10, 15, 20, 30, 60];
pub const SCALE: [u8; 4] = [100, 75, 50, 25];
pub const MAX_SECS: [u32; 4] = [30, 60, 300, 600];

impl Default for Settings {
    fn default() -> Self {
        Self { webp: false, mp4: false, fps: 20, scale: 100, quality: 1, filter: 1, dither: true, pointer: 1, max_secs: 300, countdown: 3 }
    }
}

impl Settings {
    pub fn parse_line(&mut self, line: &str) -> bool {
        let Some((k, v)) = line.strip_prefix("rec_").and_then(|r| r.split_once('=')) else {
            return false;
        };
        let v = v.trim();
        let num = v.parse::<u32>().ok();
        let pick = |dst: &mut u8, allowed: &[u8]| {
            if let Some(n) = num.and_then(|n| u8::try_from(n).ok()).filter(|n| allowed.contains(n)) {
                *dst = n;
            }
        };
        let clamp = |dst: &mut u8, max: u32| {
            if let Some(n) = num {
                *dst = n.min(max) as u8;
            }
        };
        match k {
            "format" => {
                self.webp = v.eq_ignore_ascii_case("webp");
                self.mp4 = v.eq_ignore_ascii_case("mp4");
            }
            "fps" => pick(&mut self.fps, &FPS),
            "scale" => pick(&mut self.scale, &SCALE),
            "quality" => clamp(&mut self.quality, 2),
            "filter" => clamp(&mut self.filter, 3),
            "dither" => self.dither = v != "0",
            "pointer" => clamp(&mut self.pointer, 2),
            "max_seconds" => {
                if let Some(n) = num.filter(|n| MAX_SECS.contains(n)) {
                    self.max_secs = n;
                }
            }
            "countdown" => pick(&mut self.countdown, &COUNTDOWN),
            _ => return false,
        }
        true
    }

    pub fn lines(&self) -> String {
        format!(
            "rec_format={}\nrec_fps={}\nrec_scale={}\nrec_quality={}\nrec_filter={}\nrec_dither={}\nrec_pointer={}\nrec_max_seconds={}\nrec_countdown={}\n",
            self.ext(),
            self.fps,
            self.scale,
            self.quality,
            self.filter,
            if self.dither { 1 } else { 0 },
            self.pointer,
            self.max_secs,
            self.countdown
        )
    }

    pub fn ext(&self) -> &'static str {
        if self.mp4 {
            "mp4"
        } else if self.webp {
            "webp"
        } else {
            "gif"
        }
    }

    pub fn grab_fps(&self) -> u64 {
        if self.webp || self.mp4 { self.fps as u64 } else { (self.fps as u64).min(50) }
    }

    pub fn uses_filter(&self) -> bool {
        !self.mp4
    }

    pub fn uses_dither(&self) -> bool {
        !self.mp4 && !self.webp
    }

    fn tolerance(&self, coverage: Coverage) -> u8 {
        match coverage {
            Coverage::Clear => [0, 2, 5, 10][self.filter.min(3) as usize],
            Coverage::Masked => 0,
        }
    }

    pub fn out_size(&self, w: u32, h: u32) -> (u32, u32) {
        if self.scale >= 100 {
            return (w, h);
        }
        let f = |v: u32| ((v as u64 * self.scale as u64 / 100) as u32).max(16);
        (f(w), f(h))
    }
}

pub enum Flow {
    Continue,
    Full,
}

pub(crate) const BUDGET_BYTES: u64 = 1 << 30;
const RECORDING_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(250);
const MIN_ASYNC_PIXELS: usize = 16 * 1024;
const MAX_INFLIGHT_BYTES: usize = 64 << 20;

enum PendingJob<T> {
    Ready(T),
    Running(Receiver<T>),
}

struct Counting<W: Write> {
    inner: W,
    bytes: u64,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct Job<T, D> {
    task: PendingJob<T>,
    bytes: usize,
    meta: Option<D>,
}

struct OrderedQueue<T, D> {
    items: VecDeque<Job<T, D>>,
    inflight: usize,
}

impl<T, D> OrderedQueue<T, D> {
    fn set_last(&mut self, meta: D) {
        if let Some(last) = self.items.back_mut() {
            last.meta = Some(meta);
        }
    }

    fn drain_one(&mut self, emit: &mut impl FnMut(T, Option<D>) -> Result<()>) -> Result<()> {
        let Some(job) = self.items.pop_front() else { return Ok(()) };
        self.inflight = self.inflight.saturating_sub(job.bytes);
        let val = match job.task {
            PendingJob::Ready(v) => v,
            PendingJob::Running(rx) => rx.recv().map_err(|_| anyhow!("the encoder stopped unexpectedly"))?,
        };
        emit(val, job.meta)
    }

    fn drain_ready(&mut self, emit: &mut impl FnMut(T, Option<D>) -> Result<()>) -> Result<()> {
        while let Some(front) = self.items.front_mut() {
            if let PendingJob::Running(rx) = &front.task {
                match rx.try_recv() {
                    Ok(val) => front.task = PendingJob::Ready(val),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => bail!("the encoder stopped unexpectedly"),
                }
            }
            if front.meta.is_none() {
                break;
            }
            self.drain_one(emit)?;
        }
        Ok(())
    }

    fn wait_budget(&mut self, incoming: usize, max_jobs: usize, emit: &mut impl FnMut(T, Option<D>) -> Result<()>) -> Result<()> {
        while self.items.front().is_some_and(|j| j.meta.is_some())
            && (self.items.iter().filter(|j| matches!(j.task, PendingJob::Running(_))).count() >= max_jobs || self.inflight + incoming > MAX_INFLIGHT_BYTES)
        {
            self.drain_one(emit)?;
        }
        Ok(())
    }

    fn drain_all(&mut self, emit: &mut impl FnMut(T, Option<D>) -> Result<()>) -> Result<()> {
        while !self.items.is_empty() {
            self.drain_one(emit)?;
        }
        Ok(())
    }

    fn push(&mut self, task: PendingJob<T>, bytes: usize) {
        self.inflight += bytes;
        self.items.push_back(Job { task, bytes, meta: None });
    }
}

struct WebpOut {
    out: Option<BufWriter<File>>,
    path: PathBuf,
    cfg: zenwebp::EncoderConfig,
    size: (u32, u32),
    first: Option<WebpFrame>,
    queue: OrderedQueue<Result<WebpFrame>, u32>,
    last_ms: u32,
    len: u64,
    budget: u64,
}

struct WebpFrame {
    still: Vec<u8>,
    chunks: usize,
    rect: [u32; 4],
    ms: u32,
}

impl WebpFrame {
    fn len(&self) -> u64 {
        (8 + 16 + self.still.len() - self.chunks) as u64
    }
}

fn encode_webp_still(cfg: &zenwebp::EncoderConfig, rgb: &[u8], [x, y, w, h]: [u32; 4], ms: u32) -> Result<WebpFrame> {
    let still = zenwebp::EncodeRequest::new(cfg, rgb, zenwebp::PixelLayout::Rgb8, w, h).encode().map_err(|e| anyhow!("WebP: {e}"))?;
    let chunks = still.len() - webp_still_chunks(&still).len();
    Ok(WebpFrame { still, chunks, rect: [x, y, w, h], ms })
}

pub(crate) fn copy_subrect(src: &[u8], stride: usize, [x0, y0, x1, y1]: [usize; 4], out: &mut Vec<u8>) {
    for y in y0..y1 {
        out.extend_from_slice(&src[(y * stride + x0) * 4..(y * stride + x1) * 4]);
    }
}

fn copy_subrect_rgb(src: &[u8], stride: usize, [x0, y0, x1, y1]: [usize; 4], out: &mut Vec<u8>) {
    let w = x1 - x0;
    let h = y1 - y0;
    let needed = w * h * 3;
    out.clear();
    out.reserve_exact(needed);
    for y in y0..y1 {
        let row = &src[(y * stride + x0) * 4..(y * stride + x1) * 4];
        for p in row.as_chunks::<4>().0.iter() {
            out.extend_from_slice(&[p[0], p[1], p[2]]);
        }
    }
}

impl WebpOut {
    fn new(file: File, path: &Path, cfg: zenwebp::EncoderConfig, size: (u32, u32)) -> Self {
        Self {
            out: Some(BufWriter::with_capacity(1 << 20, file)),
            path: path.to_path_buf(),
            cfg,
            size,
            first: None,
            queue: OrderedQueue { items: VecDeque::new(), inflight: 0 },
            last_ms: 0,
            len: 0,
            budget: BUDGET_BYTES,
        }
    }

    fn writer_mut(out: &mut Option<BufWriter<File>>) -> Result<&mut BufWriter<File>> {
        out.as_mut().ok_or_else(|| anyhow!("the WebP recording is closed"))
    }

    fn frame(&mut self, rgba: &[u8], rect: [u32; 4], ms: u32) -> Result<Flow> {
        let mut rgb = Vec::new();
        copy_subrect_rgb(rgba, self.size.0 as usize, [rect[0] as usize, rect[1] as usize, (rect[0] + rect[2]) as usize, (rect[1] + rect[3]) as usize], &mut rgb);
        if self.first.is_none() && self.len == 0 {
            let first = encode_webp_still(&self.cfg, &rgb, rect, ms)?;
            let out = Self::writer_mut(&mut self.out)?;
            out.write_all(&first.still)?;
            out.flush()?;
            self.first = Some(first);
            return Ok(self.flow());
        }
        if let Some(first) = self.first.take() {
            self.write_anim_start(&first, ms.saturating_sub(first.ms))?;
        } else {
            self.queue.set_last(ms.saturating_sub(self.last_ms));
        }
        let (out, len) = (&mut self.out, &mut self.len);
        let mut emit = |res: Result<WebpFrame>, shown: Option<u32>| Self::write_chunk(out, len, &res?, shown.unwrap_or(100));
        self.queue.drain_ready(&mut emit)?;
        let max_jobs = workers();
        let incoming = rgb.len();
        self.queue.wait_budget(incoming, max_jobs, &mut emit)?;
        let async_encode = (rect[2] as usize) * (rect[3] as usize) >= MIN_ASYNC_PIXELS && max_jobs > 1;
        let (task, bytes) = if async_encode {
            let cfg = self.cfg.clone();
            (PendingJob::Running(spawn_value(move || encode_webp_still(&cfg, &rgb, rect, ms))), incoming)
        } else {
            (PendingJob::Ready(encode_webp_still(&self.cfg, &rgb, rect, ms)), 0)
        };
        self.last_ms = ms;
        self.queue.push(task, bytes);
        Ok(self.flow())
    }

    fn flow(&self) -> Flow {
        let est = if self.len == 0 {
            self.first.as_ref().map_or(0, |f| f.still.len() as u64)
        } else {
            self.len
        };
        if est > self.budget { Flow::Full } else { Flow::Continue }
    }

    fn flush_completed(&mut self) -> Result<()> {
        let (out, len) = (&mut self.out, &mut self.len);
        self.queue.drain_ready(&mut |res, shown| Self::write_chunk(out, len, &res?, shown.unwrap_or(100)))?;
        if let Ok(out) = Self::writer_mut(&mut self.out) && !out.buffer().is_empty() {
            out.flush()?;
        }
        Ok(())
    }

    fn write_chunk(out: &mut Option<BufWriter<File>>, len: &mut u64, f: &WebpFrame, ms: u32) -> Result<()> {
        let chunks = &f.still[f.chunks..];
        let frame_head = webp_frame_head(f.rect, ms, chunks.len())?;
        let out = Self::writer_mut(out)?;
        out.write_all(&frame_head)?;
        out.write_all(chunks)?;
        *len += f.len();
        Ok(())
    }

    fn write_anim_start(&mut self, f: &WebpFrame, ms: u32) -> Result<()> {
        let chunks = &f.still[f.chunks..];
        let frame_head = webp_frame_head(f.rect, ms, chunks.len())?;
        let head = webp_anim_head(self.size.0, self.size.1, 0);
        let folders = Folders::default();
        let mut part = PartFile::new(self.path.clone(), Some(&folders));
        part.write_all(&head)?;
        part.write_all(&frame_head)?;
        part.write_all(chunks)?;
        let len = head.len() as u64 + f.len();
        drop(self.out.take());
        part.replace(None)?;
        let mut file = OpenOptions::new().write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(&self.path)?;
        file.seek(SeekFrom::Start(len))?;
        self.out = Some(BufWriter::with_capacity(1 << 20, file));
        self.len = len;
        Ok(())
    }

    fn finish(mut self, end_ms: u32) -> Result<()> {
        if self.len == 0 {
            if self.first.is_none() {
                bail!("nothing was recorded");
            }
            return Ok(());
        }
        self.queue.set_last(end_ms.saturating_sub(self.last_ms).max(100));
        let (out, len) = (&mut self.out, &mut self.len);
        self.queue.drain_all(&mut |res, shown| Self::write_chunk(out, len, &res?, shown.unwrap_or(100)))?;
        let size = u32::try_from(self.len - 8).map_err(|_| anyhow!("WebP: the recording would be larger than 4 GB"))?;
        let out = Self::writer_mut(&mut self.out)?;
        out.seek(SeekFrom::Start(4))?;
        out.write_all(&size.to_le_bytes())?;
        out.flush()?;
        Ok(())
    }
}

type GifEncoder = Encoder<Counting<BufWriter<File>>>;
const GIF_CONTROL_DELAY_OFFSET: u64 = 4;

struct GifOut {
    enc: GifEncoder,
    started: bool,
    first_delay_offset: Option<u64>,
    queue: OrderedQueue<(Frame<'static>, bool), u16>,
    emitted_cs: u64,
    sub: Vec<u8>,
}

fn patch_gif_delay(enc: &mut GifEncoder, delay_offset: u64, delay: u16) -> Result<()> {
    let writer = enc.get_mut();
    writer.inner.seek(SeekFrom::Start(delay_offset))?;
    let written = writer.inner.write_all(&delay.to_le_bytes());
    let restored = writer.inner.seek(SeekFrom::Start(writer.bytes));
    written?;
    restored?;
    Ok(())
}

impl GifOut {
    fn new(file: File, (w, h): (u32, u32)) -> Result<Self> {
        let out = Counting { inner: BufWriter::with_capacity(1 << 20, file), bytes: 0 };
        let mut enc = Encoder::new(out, w as u16, h as u16, &[])?;
        enc.set_repeat(Repeat::Infinite)?;
        Ok(Self {
            enc,
            started: false,
            first_delay_offset: None,
            queue: OrderedQueue { items: VecDeque::new(), inflight: 0 },
            emitted_cs: 0,
            sub: Vec::new(),
        })
    }

    fn write_frame(enc: &mut GifEncoder, (mut frame, pre_encoded): (Frame<'static>, bool), delay: u16) -> Result<()> {
        frame.delay = delay;
        if pre_encoded {
            enc.write_lzw_pre_encoded_frame(&frame)?;
        } else {
            enc.write_frame(&frame)?;
        }
        Ok(())
    }

    fn flow(&self) -> Flow {
        if self.enc.get_ref().bytes > BUDGET_BYTES { Flow::Full } else { Flow::Continue }
    }

    fn flush_completed(&mut self) -> Result<()> {
        let enc = &mut self.enc;
        self.queue.drain_ready(&mut |built, delay| Self::write_frame(enc, built, delay.unwrap_or(10)))?;
        let inner = &mut self.enc.get_mut().inner;
        if !inner.buffer().is_empty() {
            inner.flush()?;
        }
        Ok(())
    }

    fn frame(&mut self, shown: &[u8], mask: &[u8], stride: usize, rect: [usize; 4], elapsed: Duration, (quality, dither): (u8, bool)) -> Result<Flow> {
        let [x0, y0, x1, y1] = rect;
        let (rw, rh) = (x1 - x0, y1 - y0);
        if !self.started {
            let direct = gif_pixels(shown, mask, stride, rect, &mut self.sub);
            let rgba = direct.unwrap_or(&self.sub);
            let mut frame = quantize_inner(rgba, rw, rh, quality, dither, false, true).into_frame(rect);
            frame.dispose = DisposalMethod::Keep;
            let delay_offset = self.enc.get_ref().bytes + GIF_CONTROL_DELAY_OFFSET;
            frame.delay = 10;
            self.enc.write_frame(&frame)?;
            self.enc.get_mut().flush()?;
            self.first_delay_offset = Some(delay_offset);
            self.started = true;
            return Ok(self.flow());
        }
        let target = elapsed.as_millis() as u64 / 10;
        let cs = target.saturating_sub(self.emitted_cs).clamp(2, u16::MAX as u64);
        self.emitted_cs += cs;
        if let Some(offset) = self.first_delay_offset.take() {
            patch_gif_delay(&mut self.enc, offset, cs as u16)?;
        } else {
            self.queue.set_last(cs as u16);
        }
        let enc = &mut self.enc;
        let mut emit = |built, delay: Option<u16>| Self::write_frame(enc, built, delay.unwrap_or(10));
        self.queue.drain_ready(&mut emit)?;
        let max_jobs = workers();
        let async_encode = rw * rh >= MIN_ASYNC_PIXELS && max_jobs > 1;
        let incoming = rw * rh * 4;
        self.queue.wait_budget(incoming, max_jobs, &mut emit)?;
        let direct = gif_pixels(shown, mask, stride, rect, &mut self.sub);
        let (task, bytes) = if async_encode {
            let owned = direct.map_or_else(|| std::mem::take(&mut self.sub), <[u8]>::to_vec);
            let len = owned.len();
            let rx = spawn_value(move || {
                let mut frame = quantize_inner(&owned, rw, rh, quality, dither, false, false).into_frame(rect);
                frame.dispose = DisposalMethod::Keep;
                let pre = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| frame.make_lzw_pre_encoded())).is_ok();
                (frame, pre)
            });
            (PendingJob::Running(rx), len)
        } else {
            let pixels = direct.unwrap_or(&self.sub);
            let mut frame = quantize_inner(pixels, rw, rh, quality, dither, false, false).into_frame(rect);
            frame.dispose = DisposalMethod::Keep;
            (PendingJob::Ready((frame, false)), 0)
        };
        self.queue.push(task, bytes);
        Ok(self.flow())
    }

    fn finish(mut self, elapsed: Option<Duration>) -> Result<()> {
        if !self.started {
            bail!("nothing was recorded");
        }
        let held = elapsed.map_or(10, |d| (d.as_millis() as u64 / 10).saturating_sub(self.emitted_cs)).clamp(10, u16::MAX as u64) as u16;
        if let Some(offset) = self.first_delay_offset.take() {
            patch_gif_delay(&mut self.enc, offset, held)?;
        } else {
            self.queue.set_last(held);
        }
        let enc = &mut self.enc;
        self.queue.drain_all(&mut |built, delay| Self::write_frame(enc, built, delay.unwrap_or(10)))?;
        let mut w = self.enc.into_inner()?;
        w.flush()?;
        Ok(())
    }
}

enum Sink {
    Mp4(crate::mp4::Mp4Writer),
    Gif(GifOut),
    Webp(WebpOut),
}

struct Scaler {
    resizer: fast_image_resize::Resizer,
    out: fast_image_resize::images::Image<'static>,
    options: fast_image_resize::ResizeOptions,
}

impl Scaler {
    fn new((w, h): (u32, u32)) -> Self {
        use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image};
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear)).use_alpha(false);
        Self { resizer: Resizer::new(), out: Image::new(w, h, PixelType::U8x4), options }
    }

    fn scale_mut(&mut self, px: &[u8], w: u32, h: u32) -> Result<&mut [u8]> {
        use fast_image_resize::{IntoImageViewMut, images::TypedImageRef, pixels::U8x4};
        let src = TypedImageRef::<U8x4>::from_buffer(w, h, px).map_err(|e| anyhow!("resize: {e}"))?;
        let mut out = self.out.image_view_mut::<U8x4>().ok_or_else(|| anyhow!("resize: pixel type"))?;
        self.resizer.resize_typed(&src, &mut out, &self.options).map_err(|e| anyhow!("resize: {e}"))?;
        drop(out);
        Ok(self.out.buffer_mut())
    }
}

pub struct Pipeline {
    s: Settings,
    in_size: (u32, u32),
    out_size: (u32, u32),
    scaler: Option<Scaler>,
    shown: Vec<u8>,
    mask: Vec<u8>,
    first: bool,
    t0: Option<Instant>,
    last_at: Option<Instant>,
    checkpoint_at: Option<Instant>,
    sink: Sink,
}

impl Pipeline {
    pub fn new(s: Settings, size: (u32, u32), path: &Path) -> Result<Self> {
        let out_size = s.out_size(size.0, size.1);
        let sink = if s.mp4 {
            Sink::Mp4(Mp4Writer::new(path.to_path_buf(), out_size, s.fps as u32, s.quality)?)
        } else {
            let file = OpenOptions::new().write(true).create_new(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)
                .map_err(|e| anyhow!("can't create the recording file: {e}"))?;
            if s.webp {
                use zenwebp::{EncoderConfig, LosslessConfig, LossyConfig};
                let cfg = match s.quality {
                    0 => EncoderConfig::Lossy(LossyConfig::new().with_quality(70.0).with_method(0)),
                    1 => EncoderConfig::Lossy(LossyConfig::new().with_quality(82.0).with_method(2)),
                    _ => EncoderConfig::Lossless(LosslessConfig::new().with_quality(100.0).with_method(2)),
                };
                Sink::Webp(WebpOut::new(file, path, cfg, out_size))
            } else {
                match GifOut::new(file, out_size) {
                    Ok(g) => Sink::Gif(g),
                    Err(e) => {
                        let _ = std::fs::remove_file(path);
                        return Err(e);
                    }
                }
            }
        };
        let pixels = if s.mp4 { 0 } else { out_size.0 as usize * out_size.1 as usize };
        Ok(Self {
            s,
            in_size: size,
            out_size,
            scaler: (out_size != size).then(|| Scaler::new(out_size)),
            shown: vec![0; pixels * 4],
            mask: vec![0; pixels],
            first: true,
            t0: None,
            last_at: None,
            checkpoint_at: None,
            sink,
        })
    }

    pub fn frame(&mut self, at: Instant, bgra: &mut [u8], coverage: Coverage) -> Result<Flow> {
        let flow = self.encode_frame(at, bgra, coverage)?;
        self.checkpoint(at)?;
        Ok(flow)
    }

    fn checkpoint(&mut self, at: Instant) -> Result<()> {
        if self.checkpoint_at.is_some_and(|last| at.saturating_duration_since(last) < RECORDING_CHECKPOINT_INTERVAL) {
            return Ok(());
        }
        match &mut self.sink {
            Sink::Gif(out) if out.started => {
                out.flush_completed()?;
                self.checkpoint_at = Some(at);
            }
            Sink::Webp(out) if out.len != 0 => {
                out.flush_completed()?;
                self.checkpoint_at = Some(at);
            }
            _ => {}
        }
        Ok(())
    }

    fn encode_frame(&mut self, at: Instant, bgra: &mut [u8], coverage: Coverage) -> Result<Flow> {
        let (iw, ih) = self.in_size;
        let (ow, oh) = (self.out_size.0 as usize, self.out_size.1 as usize);
        if bgra.len() != iw as usize * ih as usize * 4 {
            bail!("a picture of the wrong size");
        }
        let t0 = *self.t0.get_or_insert(at);
        self.last_at = Some(at);
        let src: &[u8] = match self.scaler.as_mut() {
            Some(sc) => sc.scale_mut(bgra, iw, ih)?,
            None => bgra,
        };
        if let Sink::Mp4(w) = &mut self.sink {
            w.write(at.saturating_duration_since(t0), src)?;
            return Ok(Flow::Continue);
        }
        if src.is_empty() {
            return Ok(Flow::Continue);
        }
        let [x0, y0, x1, y1] = if self.first {
            for (&[b, g, r, _], stored) in src.as_chunks::<4>().0.iter().zip(self.shown.as_chunks_mut::<4>().0) {
                *stored = [r, g, b, 255];
            }
            self.mask.fill(1);
            [0, 0, ow, oh]
        } else if let Some(bounds) = changed_recording_bounds(src, &mut self.shown, &mut self.mask, ow, self.s.tolerance(coverage)) {
            bounds
        } else {
            return Ok(Flow::Continue);
        };
        self.first = false;
        let elapsed = at.saturating_duration_since(t0);
        match &mut self.sink {
            Sink::Mp4(_) => unreachable!(),
            Sink::Gif(out) => out.frame(&self.shown, &self.mask, ow, [x0, y0, x1, y1], elapsed, (self.s.quality, self.s.dither)),
            Sink::Webp(out) => {
                let ts = elapsed.as_millis().min(u32::MAX as u128) as u32;
                let [x0, y0, x1, y1] = align_webp_bounds([x0, y0, x1, y1], (ow, oh));
                out.frame(&self.shown, [x0, y0, x1 - x0, y1 - y0].map(|v| v as u32), ts)
            }
        }
    }

    pub fn finish(self) -> Result<()> {
        let elapsed = self.last_at.zip(self.t0).map(|(end, start)| end.saturating_duration_since(start));
        drop(self.scaler);
        match self.sink {
            Sink::Mp4(w) => w.finish(),
            Sink::Gif(out) => out.finish(elapsed),
            Sink::Webp(out) => {
                let end_ms = elapsed.map_or(0, |d| d.as_millis().min(u32::MAX as u128) as u32);
                out.finish(end_ms)
            }
        }
    }
}

fn changed_recording_bounds(bgra: &[u8], shown: &mut [u8], mask: &mut [u8], width: usize, tolerance: u8) -> Option<[usize; 4]> {
    if bgra.is_empty() {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    let vectorized = bgra.len() >= 128 * 1024 && std::arch::is_x86_feature_detected!("avx2");
    let mut bounds: Option<[usize; 4]> = None;
    for (y, ((row, shown), mask)) in bgra.chunks_exact(width * 4).zip(shown.chunks_exact_mut(width * 4)).zip(mask.chunks_exact_mut(width)).enumerate() {
        #[cfg(target_arch = "x86_64")]
        let [left, right] = if vectorized {
            unsafe { compare_recorded_row_avx2(row, shown, mask, tolerance) }
        } else {
            compare_recorded_row(row, shown, mask, tolerance)
        };
        #[cfg(not(target_arch = "x86_64"))]
        let [left, right] = compare_recorded_row(row, shown, mask, tolerance);
        if right > left {
            let [x0, y0, x1, _] = bounds.get_or_insert([left, y, right, y + 1]);
            bounds = Some([left.min(*x0), *y0, right.max(*x1), y + 1]);
        }
    }
    bounds
}


fn compare_recorded_row(src: &[u8], shown: &mut [u8], mask: &mut [u8], tolerance: u8) -> [usize; 2] {
    let (mut left, mut right) = (mask.len(), 0);
    for (x, ((&[b, g, r, _], stored), changed)) in src.as_chunks::<4>().0.iter().zip(shown.as_chunks_mut::<4>().0).zip(mask).enumerate() {
        let [old_r, old_g, old_b, _] = *stored;
        let differs = r.abs_diff(old_r) > tolerance || g.abs_diff(old_g) > tolerance || b.abs_diff(old_b) > tolerance;
        *changed = u8::from(differs);
        if differs {
            *stored = [r, g, b, 255];
            left = left.min(x);
            right = x + 1;
        }
    }
    [left, right]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn compare_recorded_row_avx2(src: &[u8], shown: &mut [u8], mask: &mut [u8], tolerance: u8) -> [usize; 2] {
    use std::arch::x86_64::*;
    let width = mask.len();
    let (src, tail_src) = src.as_chunks::<32>();
    let (shown, tail_shown) = shown.as_chunks_mut::<32>();
    let (mask, tail_mask) = mask.as_chunks_mut::<8>();
    let swizzle = _mm256_setr_epi8(2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15,
        2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15);
    let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let threshold = _mm256_set1_epi8(tolerance as i8);
    let all = _mm256_set1_epi32(-1);
    let one = _mm256_set1_epi32(1);
    let zero = _mm256_setzero_si256();
    let (mut left, mut right) = (width, 0);
    for (block, ((raw, shown), flags)) in src.iter().zip(shown).zip(mask).enumerate() {
        let raw = unsafe { _mm256_loadu_si256(raw.as_ptr().cast()) };
        let previous = unsafe { _mm256_loadu_si256(shown.as_ptr().cast()) };
        let rgb = _mm256_or_si256(_mm256_shuffle_epi8(raw, swizzle), alpha);
        let diff = _mm256_or_si256(_mm256_subs_epu8(rgb, previous), _mm256_subs_epu8(previous, rgb));
        let within = _mm256_cmpeq_epi8(_mm256_subs_epu8(diff, threshold), zero);
        let same = _mm256_cmpeq_epi32(_mm256_or_si256(within, alpha), all);
        let changed = !(_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u8);
        if changed == 0 {
            *flags = [0; 8];
            continue;
        }
        let pixels = _mm256_blendv_epi8(rgb, previous, same);
        unsafe { _mm256_storeu_si256(shown.as_mut_ptr().cast(), pixels) };
        let changed_lanes = _mm256_andnot_si256(same, one);
        let words = _mm_packs_epi32(_mm256_castsi256_si128(changed_lanes), _mm256_extracti128_si256::<1>(changed_lanes));
        *flags = _mm_cvtsi128_si64(_mm_packus_epi16(words, words)).to_le_bytes();
        left = left.min(block * 8 + changed.trailing_zeros() as usize);
        right = block * 8 + (8 - changed.leading_zeros()) as usize;
    }
    let [tail_left, tail_right] = compare_recorded_row(tail_src, tail_shown, tail_mask, tolerance);
    if tail_right != 0 {
        let start = width - tail_mask.len();
        left = left.min(start + tail_left);
        right = start + tail_right;
    }
    [left, right]
}

fn gif_pixels<'a>(shown: &'a [u8], mask: &[u8], stride: usize, [x0, y0, x1, y1]: [usize; 4], sub: &mut Vec<u8>) -> Option<&'a [u8]> {
    let width = x1 - x0;
    sub.clear();
    if width == stride {
        let (blocks, tail) = mask[y0 * stride..y1 * stride].as_chunks::<32>();
        if blocks.iter().all(|&block| block == [1; 32]) && tail.iter().all(|&pixel| pixel == 1) {
            return Some(&shown[y0 * stride * 4..y1 * stride * 4]);
        }
    }
    let pixels = shown.as_chunks::<4>().0;
    sub.reserve(width * (y1 - y0) * 4);
    for y in y0..y1 {
        let row = y * stride + x0..y * stride + x1;
        sub.extend(pixels[row.clone()].iter().zip(&mask[row]).flat_map(|(&pixel, &changed)| if changed == 0 { [0; 4] } else { pixel }));
    }
    None
}

pub struct Quantized {
    pub palette: Vec<u8>,
    pub indices: Vec<u8>,
    pub transparent: Option<u8>,
}

impl Quantized {
    pub(crate) fn into_frame(self, [x0, y0, x1, y1]: [usize; 4]) -> Frame<'static> {
        Frame {
            left: x0 as u16,
            top: y0 as u16,
            width: (x1 - x0) as u16,
            height: (y1 - y0) as u16,
            palette: Some(self.palette),
            transparent: self.transparent,
            buffer: Cow::Owned(self.indices),
            ..Frame::default()
        }
    }
}

#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0.rotate_left(5) ^ *b as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    fn write_u32(&mut self, v: u32) {
        self.0 = (self.0.rotate_left(5) ^ v as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

const BAYER8: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

pub fn quantize_with(rgba: &[u8], w: usize, h: usize, quality: u8, dither: bool, spare: bool) -> Quantized {
    quantize_inner(rgba, w, h, quality, dither, spare, true)
}

fn quantize_inner(rgba: &[u8], w: usize, h: usize, quality: u8, dither: bool, spare: bool, parallel: bool) -> Quantized {
    let opaque = |p: &[u8]| p[3] >= 128;
    let mut indices = vec![0u8; w * h];
    let pixels = rgba.as_chunks::<4>().0;
    let pixels = &pixels[..pixels.len().min(indices.len())];
    if let Some(&color) = pixels.first() {
        let (blocks, tail) = pixels.as_chunks::<16>();
        if blocks.iter().all(|block| *block == [color; 16]) && tail.iter().all(|&pixel| pixel == color) {
            let clear = !opaque(&color);
            let palette = if clear { vec![0, 0, 0] } else { color[..3].to_vec() };
            return Quantized { palette, indices, transparent: clear.then_some(0) };
        }
    }
    let mut map: HashMap<u32, u8, BuildHasherDefault<Fx>> = HashMap::default();
    let mut palette: Vec<u8> = Vec::new();
    let mut has_clear = false;
    use std::collections::hash_map::Entry::{Occupied, Vacant};
    let mut at = 0;
    let exact = pixels.chunk_by(|a, b| {
        (u32::from_le_bytes(*a) ^ u32::from_le_bytes(*b)) & 0x80ff_ffff == 0
    }).all(|run| {
        let out = &mut indices[at..at + run.len()];
        at += run.len();
        let px = &run[0];
        if !opaque(px) {
            has_clear = true;
            return map.len() < 256;
        }
        let key = u32::from_le_bytes(*px) & 0x00ff_ffff;
        let next = map.len();
        let index = match map.entry(key) {
            Occupied(entry) => *entry.get(),
            Vacant(entry) if next < 256 - usize::from(has_clear || spare) => {
                palette.extend_from_slice(&px[..3]);
                *entry.insert(next as u8)
            }
            Vacant(_) => return false,
        };
        out.fill(index);
        true
    });
    if exact {
        let transparent = has_clear.then(|| {
            let t = (palette.len() / 3) as u8;
            palette.extend_from_slice(&[0, 0, 0]);
            t
        });
        if let Some(t) = transparent {
            for (px, out) in pixels.iter().zip(indices.iter_mut()) {
                if !opaque(px) {
                    *out = t;
                }
            }
        }
        if palette.is_empty() {
            palette.extend_from_slice(&[0, 0, 0]);
        }
        return Quantized { palette, indices, transparent };
    }

    let sample_cap = [48_000usize, 128_000, 256_000][quality.min(2) as usize];
    let total = pixels.iter().filter(|&p| opaque(p)).count();
    let mut entries = color_entries(pixels, total, sample_cap);
    let centers = median_cut(&mut entries, 255, [0usize, 1, 2][quality.min(2) as usize], parallel);
    let n = centers.len().max(1);
    let mut palette: Vec<u8> = centers.iter().flatten().copied().collect();
    if palette.is_empty() {
        palette.extend_from_slice(&[0, 0, 0]);
    }
    let transparent = (has_clear || total < pixels.len()).then(|| {
        let t = n as u8;
        palette.extend_from_slice(&[0, 0, 0]);
        t
    });
    let amp = if dither { [6i32, 10, 14][quality.min(2) as usize] } else { 0 };
    let colors = palette[..n * 3].as_chunks::<3>().0;
    let scores: Vec<_> = colors.iter().map(|c| {
        let [r, g, b] = c.map(i32::from);
        [6 * r, 8 * g, 4 * b, 3 * r * r + 4 * g * g + 2 * b * b]
    }).collect();
    let starts: [usize; 256] = std::array::from_fn(|g| colors.partition_point(|p| p[1] < g as u8));
    let grid = ColorGrid::new(&colors.iter().map(|p| p.map(f64::from)).collect::<Vec<_>>());
    #[cfg(target_arch = "x86_64")]
    let vectors = PaletteVectors::new(&grid, &scores, rgba.len());
    let nearest = |color, start| {
        #[cfg(target_arch = "x86_64")]
        if let Some(vectors) = &vectors {
            return vectors.nearest(color, start);
        }
        grid.nearest(&scores, color, start)
    };
    let (threads, rows) = if parallel { crate::par::row_bands(h, rgba.len()) } else { (1, h.max(1)) };
    let rows = rows.min(16);
    let width = w.max(1);
    crate::par::each_band(indices.chunks_mut(width * rows), threads, |band, chunk| {
        let mut cache = [u32::MAX; 4096];
        let mut find = |c: [u8; 3]| -> usize {
            let key = u32::from_le_bytes([c[0], c[1], c[2], 0]);
            let slot = (key.wrapping_mul(0x9E37_79B1) >> 20) as usize;
            let cached = cache[slot];
            if cached != u32::MAX && cached & 0x00ff_ffff == key {
                return (cached >> 24) as usize;
            }
            let i = nearest(c, starts[c[1] as usize]);
            cache[slot] = key | ((i as u32) << 24);
            i
        };
        let first_row = band * rows;
        for (dy, row) in chunk.chunks_exact_mut(width).enumerate() {
            let y = first_row + dy;
            let pixels = &pixels[y * w..][..row.len()];
            for (x, (&[r, g, b, a], out)) in pixels.iter().zip(row).enumerate() {
                if a < 128 {
                    *out = transparent.unwrap_or(0);
                    continue;
                }
                let color = [r, g, b];
                let first = find(color);
                *out = first as u8;
                if amp > 0 {
                    let [nr, ng, nb] = colors[first];
                    let err = i32::from(r.abs_diff(nr).max(g.abs_diff(ng)).max(b.abs_diff(nb)));
                    if err > 3 {
                        let t = BAYER8[y & 7][x & 7] as i32 * 2 - 63;
                        let d = t * err.min(amp) / 63;
                        if d != 0 {
                            *out = find(color.map(|v| (i32::from(v) + d).clamp(0, 255) as u8)) as u8;
                        }
                    }
                }
            }
        }
    });
    Quantized { palette, indices, transparent }
}

#[derive(Clone)]
struct Entry {
    c: [u8; 3],
    w: f32,
}

const CW: [f64; 3] = [3.0, 4.0, 2.0];

fn varied_colors(pixels: &[[u8; 4]]) -> bool {
    let mut probe = [u32::MAX; 1024];
    let quarter = pixels.len() / 4;
    for (part, sample) in probe.as_chunks_mut::<256>().0.iter_mut().enumerate() {
        let middle = part * quarter + quarter / 2;
        for (&[r, g, b, a], key) in pixels[middle..].iter().step_by(4).zip(sample) {
            if a >= 128 {
                *key = u32::from_le_bytes([r, g, b, 0]);
            }
        }
    }
    probe.sort_unstable();
    probe.chunk_by(|a, b| a == b).take_while(|run| run[0] != u32::MAX).take(512).count() == 512
}

fn color_entries(pixels: &[[u8; 4]], opaque: usize, sample_cap: usize) -> Vec<Entry> {
    let stride = opaque.div_ceil(sample_cap).max(1);
    let count = opaque.div_ceil(stride);
    let packed_key = |&[r, g, b, _]: &[u8; 4]| u32::from_le_bytes([r, g, b, 0]);
    let dense = count >= 8192 && varied_colors(pixels);
    if opaque == pixels.len() {
        return histogram_entries(pixels.iter().step_by(stride).map(packed_key), count, dense);
    }
    let samples = pixels.iter().filter(|p| p[3] >= 128).step_by(stride).map(packed_key);
    histogram_entries(samples, count, dense)
}

fn histogram_entries(samples: impl Iterator<Item = u32>, count: usize, dense: bool) -> Vec<Entry> {
    if dense {
        let mut sorted = Vec::with_capacity(count);
        let mut counts = [[0usize; 256]; 3];
        for key in samples {
            let [r, g, b, _] = key.to_le_bytes();
            counts[0][b as usize] += 1;
            counts[1][g as usize] += 1;
            counts[2][r as usize] += 1;
            sorted.push(key);
        }
        let mut output = vec![0; sorted.len()];
        for (shift, mut offsets) in [16, 8, 0].into_iter().zip(counts) {
            let digit = |key: u32| ((key >> shift) & 255) as usize;
            let mut start = 0;
            for size in &mut offsets {
                let end = start + *size;
                *size = start;
                start = end;
            }
            for &key in &sorted {
                let slot = &mut offsets[digit(key)];
                output[*slot] = key;
                *slot += 1;
            }
            std::mem::swap(&mut sorted, &mut output);
        }
        let mut entries = Vec::with_capacity(sorted.len());
        entries.extend(sorted.chunk_by(|a, b| a == b).map(|run| {
            let [r, g, b, _] = run[0].to_le_bytes();
            let w = match run.len() {
                1 => 1.0,
                2 => std::f32::consts::SQRT_2,
                3 => 1.732_050_8,
                4 => 2.0,
                n => (n as f32).sqrt(),
            };
            Entry { c: [r, g, b], w }
        }));
        return entries;
    }
    let mut hist: HashMap<u32, u32, BuildHasherDefault<Fx>> = HashMap::default();
    for key in samples {
        *hist.entry(key).or_default() += 1;
    }
    let mut entries: Vec<_> = hist.into_iter().map(|(key, count)| {
        let [r, g, b, _] = key.to_le_bytes();
        Entry { c: [r, g, b], w: (count as f32).sqrt() }
    }).collect();
    entries.sort_unstable_by_key(|e| u32::from_be_bytes([e.c[0], e.c[1], e.c[2], 0]));
    entries
}

fn median_cut(entries: &mut [Entry], max: usize, refine: usize, parallel: bool) -> Vec<[u8; 3]> {
    struct Cell {
        lo: usize,
        hi: usize,
        err: f64,
        axis: u8,
        sorted: Option<u8>,
        weight: f64,
        center: [f64; 3],
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn vector_moments<const PREFIX: bool>(entries: &[Entry], limit: f64) -> (f64, [f64; 3], [f64; 3], usize) {
        use std::arch::x86_64::*;
        let mut weight = 0.0;
        let mut sum = _mm256_setzero_pd();
        let mut squares = _mm256_setzero_pd();
        let mut taken = 0;
        for entry in entries {
            let [r, g, b] = entry.c;
            let rgb = u32::from_le_bytes([r, g, b, 0]);
            let color = _mm256_cvtepi32_pd(_mm_cvtepu8_epi32(_mm_cvtsi32_si128(rgb as i32)));
            let w = f64::from(entry.w);
            weight += w;
            let weighted = _mm256_mul_pd(_mm256_set1_pd(w), color);
            sum = _mm256_add_pd(sum, weighted);
            squares = _mm256_add_pd(squares, _mm256_mul_pd(weighted, color));
            if PREFIX {
                taken += 1;
                if weight >= limit {
                    break;
                }
            }
        }
        let mut first = [0.0; 4];
        let mut second = [0.0; 4];
        unsafe {
            _mm256_storeu_pd(first.as_mut_ptr(), sum);
            _mm256_storeu_pd(second.as_mut_ptr(), squares);
        }
        (
            weight,
            [first[0], first[1], first[2]],
            [second[0], second[1], second[2]],
            if PREFIX { taken } else { entries.len() },
        )
    }

    fn measure<const PREFIX: bool>(entries: &[Entry], lo: usize, limit: f64, sorted: Option<u8>) -> Cell {
        let scalar = || {
            let (mut sw, mut s, mut s2) = (0f64, [0f64; 3], [0f64; 3]);
            let mut taken = 0;
            for x in entries {
                let w = x.w as f64;
                sw += w;
                for k in 0..3 {
                    let v = x.c[k] as f64;
                    s[k] += w * v;
                    s2[k] += w * v * v;
                }
                if PREFIX {
                    taken += 1;
                    if sw >= limit {
                        break;
                    }
                }
            }
            (sw, s, s2, if PREFIX { taken } else { entries.len() })
        };
        #[cfg(target_arch = "x86_64")]
        let (sw, s, s2, taken) = if entries.len() >= 256 && std::arch::is_x86_feature_detected!("avx2") {
            unsafe { vector_moments::<PREFIX>(entries, limit) }
        } else {
            scalar()
        };
        #[cfg(not(target_arch = "x86_64"))]
        let (sw, s, s2, taken) = scalar();
        let (mut total, mut best, mut axis) = (0f64, -1f64, 0u8);
        let sw = sw.max(1e-9);
        for k in 0..3 {
            let var = CW[k] * (s2[k] - s[k] * s[k] / sw).max(0.0);
            total += var;
            if var > best {
                best = var;
                axis = k as u8;
            }
        }
        Cell { lo, hi: lo + taken, err: total, axis, sorted, weight: sw, center: s.map(|sum| sum / sw) }
    }
    const PREFETCH_COLORS: usize = 1_024;
    const PREFETCH_DEPTH: u8 = 8;
    const PREFETCH_ROOTS: usize = 16;

    struct Prepared {
        children: [Cell; 2],
        original: Vec<Entry>,
    }

    fn split(entries: &mut [Entry], c: &Cell) -> [Cell; 2] {
        if c.sorted != Some(c.axis) {
            match c.axis {
                0 => entries.sort_unstable_by_key(|e| e.c[0]),
                1 => entries.sort_unstable_by_key(|e| e.c[1]),
                _ => entries.sort_unstable_by_key(|e| e.c[2]),
            }
        }
        let left = measure::<true>(&entries[..entries.len() - 1], c.lo, c.weight / 2.0, Some(c.axis));
        let right = measure::<false>(&entries[left.hi - c.lo..], left.hi, 0.0, Some(c.axis));
        [left, right]
    }


    fn prepare(entries: &mut [Entry], cell: &Cell, depth: u8, parallel: bool) -> Vec<Prepared> {
        if depth == 0 || entries.len() < 720 || cell.err <= 0.0 {
            return Vec::new();
        }
        let original = if cell.sorted == Some(cell.axis) { Vec::new() } else { entries.to_vec() };
        let children = split(entries, cell);
        let cut = children[0].hi - cell.lo;
        let paired = parallel && depth > 1 && cut.min(entries.len() - cut) >= 1536;
        let (left, right) = entries.split_at_mut(cut);
        let mut left = || prepare(left, &children[0], depth - 1, parallel);
        let mut right = || prepare(right, &children[1], depth - 1, parallel);
        let (mut all, more) = if paired {
            parallel_pair(left, right, true)
        } else {
            (left(), right())
        };
        all.extend(more);
        all.push(Prepared { children, original });
        all
    }

    let workers = if parallel && entries.len() >= PREFETCH_COLORS { crate::par::workers() } else { 1 };
    let mut cells = Vec::with_capacity(max);
    let mut pending = Vec::<Prepared>::new();
    if !entries.is_empty() {
        cells.push(measure::<false>(entries, 0, 0.0, None));
    }
    while cells.len() < max {
        let Some((at, _)) = cells.iter().enumerate().filter(|(_, c)| c.hi - c.lo > 1 && c.err > 0.0).reduce(|a, b| if a.1.err > b.1.err { a } else { b }) else {
            break;
        };
        let c = cells.swap_remove(at);
        if pending.is_empty() && c.hi - c.lo >= PREFETCH_COLORS && cells.len() + 2 < max && workers >= 3 {
            let ready = std::iter::once(&c).chain(cells.iter().filter(|node| node.hi - node.lo >= PREFETCH_COLORS && node.err > 0.0)).take(PREFETCH_ROOTS).collect::<Vec<_>>();
            let mut ready = ready;
            ready.sort_unstable_by_key(|cell| cell.lo);
            let threads = workers.min(ready.len());
            let mut results = (0..ready.len()).map(|_| Vec::new()).collect::<Vec<_>>();
            let mut start = 0;
            let mut remaining = &mut *entries;
            let assignments = ready.into_iter().zip(&mut results).map(move |(node, output)| {
                let (span, rest) = std::mem::take(&mut remaining).split_at_mut(node.hi - start);
                let part = &mut span[node.lo - start..];
                start = node.hi;
                remaining = rest;
                (node, part, output)
            });
            crate::par::each_band(assignments, threads, |_, (node, part, output)| {
                *output = prepare(part, node, PREFETCH_DEPTH, true);
            });
            pending = results.into_iter().flatten().collect();
        }
        let children = if let Some(slot) = pending.iter().position(|p| p.children[0].lo == c.lo && p.children[1].hi == c.hi) {
            let p = pending.swap_remove(slot);
            p.children
        } else {
            split(&mut entries[c.lo..c.hi], &c)
        };
        cells.extend(children);
    }
    pending.sort_unstable_by_key(|p| p.children[1].hi - p.children[0].lo);
    for p in pending {
        if !p.original.is_empty() {
            entries[p.children[0].lo..p.children[1].hi].clone_from_slice(&p.original);
        }
    }
    let mut centers: Vec<[f64; 3]> = cells.into_iter().map(|c| c.center).collect();
    if refine > 0 && centers.len() > 1 {
        let step = entries.len().div_ceil(12_000).max(1);
        for _ in 0..refine {
            let mut acc = vec![(0f64, [0f64; 3]); centers.len()];
            let grid = ColorGrid::new(&centers);
            for e in entries.iter().step_by(step) {
                let c = e.c.map(f64::from);
                let best = grid.candidates(e.c).iter().map(|&i| {
                    (palette_distance(centers[i as usize], c), i as usize)
                }).reduce(|a, b| if b.0 < a.0 { b } else { a }).unwrap();
                let a = &mut acc[best.1];
                a.0 += e.w as f64;
                for k in 0..3 {
                    a.1[k] += e.w as f64 * e.c[k] as f64;
                }
            }
            for (m, a) in centers.iter_mut().zip(&acc) {
                if a.0 > 0.0 {
                    *m = [a.1[0] / a.0, a.1[1] / a.0, a.1[2] / a.0];
                }
            }
        }
    }
    let mut out: Vec<[u8; 3]> = centers.iter().map(|m| [m[0].round() as u8, m[1].round() as u8, m[2].round() as u8]).collect();
    out.sort_unstable_by_key(|c| (c[1], c[0], c[2]));
    out.dedup();
    out
}

fn palette_distance(p: [f64; 3], q: [f64; 3]) -> f64 {
    CW[0] * (p[0] - q[0]).powi(2) + CW[1] * (p[1] - q[1]).powi(2) + CW[2] * (p[2] - q[2]).powi(2)
}

struct ColorGrid {
    cells: [[u32; 2]; 512],
    choices: Vec<u8>,
}

impl ColorGrid {
    fn new(palette: &[[f64; 3]]) -> Self {
        let all: Vec<_> = (0..palette.len()).map(|i| i as u8).collect();
        let groups = |parents: std::ops::Range<usize>| {
            let mut parts = Vec::with_capacity(parents.len() * 8);
            let mut choices = Vec::new();
            let mut coarse = Vec::new();
            for parent in parents {
                let origin = [(parent >> 4) * 64, ((parent >> 2) & 3) * 64, (parent & 3) * 64].map(|c| c as u8);
                coarse.clear();
                Self::restrict(palette, &all, origin, 64, &mut coarse);
                for child in 0..8 {
                    let offset = [(child >> 2) * 32, ((child >> 1) & 1) * 32, (child & 1) * 32];
                    let start = std::array::from_fn(|i| origin[i] + offset[i]);
                    let lo = choices.len() as u32;
                    Self::restrict(palette, &coarse, start, 32, &mut choices);
                    parts.push((Self::index(start), [lo, choices.len() as u32]));
                }
            }
            (parts, choices)
        };
        let mut cells = [[0; 2]; 512];
        let mut choices = Vec::new();
        let parents_per_worker = if palette.len() >= 96 { 8 } else { 64 };
        for (parts, group) in crate::par::ranges(64, parents_per_worker, groups) {
            let offset = choices.len() as u32;
            for (cell, [a, b]) in parts {
                cells[cell] = [offset + a, offset + b];
            }
            choices.extend(group);
        }
        Self { cells, choices }
    }

    fn restrict(palette: &[[f64; 3]], candidates: &[u8], origin: [u8; 3], size: u8, out: &mut Vec<u8>) {
        let mid = origin.map(|v| f64::from(v) + (f64::from(size) - 1.0) / 2.0);
        let reference = candidates.iter().map(|&i| {
            let color = palette[i as usize];
            (palette_distance(color, mid), color)
        }).min_by(|a, b| a.0.total_cmp(&b.0)).unwrap().1;
        let low = origin.map(f64::from);
        let span = f64::from(size - 1);
        out.extend(candidates.iter().copied().filter(|&i| {
            let color = palette[i as usize];
            let lower = |k: usize| {
                let diff = color[k] - reference[k];
                let extreme = low[k] + if diff > 0.0 { span } else { 0.0 };
                CW[k] * diff * (color[k] + reference[k] - 2.0 * extreme)
            };
            lower(0) + lower(1) + lower(2) <= 1e-7
        }));
    }

    fn nearest(&self, scores: &[[i32; 4]], color: [u8; 3], start: usize) -> usize {
        let [r, g, b] = color.map(i32::from);
        let index = self.candidates(color).iter().copied().min_by_key(|&i| {
            let [red, green, blue, bias] = scores[i as usize];
            let distance = bias - (red * r + green * g + blue * b);
            let offset = i32::from(i) - start as i32;
            let order = if offset < 0 { -2 * offset - 1 } else { 2 * offset };
            512 * distance + order
        }).unwrap();
        usize::from(index)
    }

    fn index([r, g, b]: [u8; 3]) -> usize {
        usize::from(r >> 5) * 64 + usize::from(g >> 5) * 8 + usize::from(b >> 5)
    }

    fn candidates(&self, color: [u8; 3]) -> &[u8] {
        let [start, end] = self.cells[Self::index(color)];
        &self.choices[start as usize..end as usize]
    }
}

#[cfg(target_arch = "x86_64")]
struct PaletteVectors {
    cells: [[u32; 2]; 512],
    groups: Vec<[[i32; 8]; 4]>,
}

#[cfg(target_arch = "x86_64")]
impl PaletteVectors {
    fn new(grid: &ColorGrid, scores: &[[i32; 4]], bytes: usize) -> Option<Self> {
        if bytes < 256 * 1024 || !std::arch::is_x86_feature_detected!("avx2") {
            return None;
        }
        let mut groups = Vec::with_capacity(grid.choices.len().div_ceil(8) + 512);
        let cells = grid.cells.map(|[a, b]| {
            let start = groups.len() as u32;
            for one in grid.choices[a as usize..b as usize].chunks(8) {
                let mut columns = [[0; 8]; 4];
                columns[2] = [1 << 20; 8];
                for (lane, &i) in one.iter().enumerate() {
                    let [r, g, b, bias] = scores[i as usize];
                    columns[0][lane] = r | (g << 16);
                    columns[1][lane] = b;
                    columns[2][lane] = bias;
                    columns[3][lane] = i32::from(i);
                }
                groups.push(columns);
            }
            [start, groups.len() as u32]
        });
        Some(Self { cells, groups })
    }

    fn nearest(&self, color: [u8; 3], start: usize) -> usize {
        let [a, b] = self.cells[ColorGrid::index(color)];
        let score = unsafe { Self::min_score(&self.groups[a as usize..b as usize], color, start as i32) };
        let relative = score & 511;
        (start as i32 + ((relative >> 1) ^ -(relative & 1))) as usize
    }

    #[target_feature(enable = "avx2")]
    unsafe fn min_score(groups: &[[[i32; 8]; 4]], color: [u8; 3], first: i32) -> i32 {
        use std::arch::x86_64::*;
        let [r, g, b] = color.map(i32::from);
        let rg = _mm256_set1_epi32(r | (g << 16));
        let blue = _mm256_set1_epi32(b);
        let first = _mm256_set1_epi32(first);
        let mut best = _mm256_set1_epi32(i32::MAX);
        for columns in groups {
            let [rg_weights, b_weights, bias, index] = columns.each_ref().map(|c| unsafe { _mm256_loadu_si256(c.as_ptr().cast()) });
            let dot = _mm256_add_epi32(_mm256_madd_epi16(rg, rg_weights), _mm256_madd_epi16(blue, b_weights));
            let relative = _mm256_slli_epi32::<1>(_mm256_sub_epi32(index, first));
            let zigzag = _mm256_xor_si256(relative, _mm256_srai_epi32::<31>(relative));
            let key = _mm256_add_epi32(_mm256_slli_epi32::<9>(_mm256_sub_epi32(bias, dot)), zigzag);
            best = _mm256_min_epi32(best, key);
        }
        let m4 = _mm_min_epi32(_mm256_castsi256_si128(best), _mm256_extracti128_si256::<1>(best));
        let m2 = _mm_min_epi32(m4, _mm_shuffle_epi32::<0b01_00_11_10>(m4));
        let m1 = _mm_min_epi32(m2, _mm_shuffle_epi32::<0b00_00_00_01>(m2));
        _mm_cvtsi128_si32(m1)
    }
}
