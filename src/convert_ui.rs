use crate::color::embeds;
use crate::convert::*;
use crate::convert_prefs::{ConvertPrefs, MAX_FIELD_CHARS, dimension};
use crate::deep::can_hold;
use crate::failmsg::plain;
use crate::menu::polyline;
use crate::settings::*;
use crate::text::{Text, needs_shaping, normalize_display};
use anyhow::Result;
use std::cell::OnceCell;
use std::collections::HashSet;
use std::io::{BufRead, Seek};
use std::mem::swap;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use std::time::Instant;
use tiny_skia::{Color, Pixmap};
use unicode_segmentation::UnicodeSegmentation;
use winit::event_loop::ActiveEventLoop;

pub const W: f32 = 820.0;
pub const H: f32 = 720.0;
const TOP: f32 = 52.0;
const LEFT_X: f32 = 16.0;
const LEFT_W: f32 = 296.0;
const RIGHT_X: f32 = 328.0;
const RIGHT_W: f32 = W - RIGHT_X - 16.0;
const ROW_H: f32 = 40.0;
const FILE_ROW_H: f32 = 42.0;
const BOTTOM_Y: f32 = H - 62.0;
const LIST_TOP: f32 = 74.0;
pub const MAX_FILES: usize = 10_000;
const LIST_H: f32 = BOTTOM_Y - 14.0 - TOP - LIST_TOP - 6.0;
const SLIDER_LABEL_W: f32 = 44.0;
const SLIDER_GAP: f32 = 10.0;
const SLIDER_MARGIN: f32 = 6.0;
const SLIDE_MS: f32 = 300.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wd {
    Close,
    AddFiles,
    Clear,
    Remove(usize),
    Page,
    Format,
    Lossless,
    Quality,
    Effort,
    Png,
    Deep,
    Profile,
    GifSpeed,
    Resize,
    RMode,
    RFilter,
    FPercent,
    FW,
    FH,
    Folder,
    Choose,
    FTemplate,
    Exists,
    DelOrig,
    Threads,
    Convert,
    Cancel,
    OpenFolder,
    Defaults,
}

pub enum Effect {
    AddFiles,
    ChooseFolder,
    FormatMenu([f32; 4]),
    FilterMenu([f32; 4]),
    Convert,
    Cancel,
    OpenFolder,
    Close,
}

fn file_rows(count: usize, scroll: f32) -> std::ops::Range<usize> {
    if count <= 16 { return 0..count; }
    let first = ((scroll / FILE_ROW_H) as usize).saturating_sub(1);
    let end = (((scroll + LIST_H) / FILE_ROW_H) as usize).saturating_add(2);
    first.min(count)..end.min(count)
}

pub struct FileRow {
    pub src: Source,
    pub name: String,
    pub info: String,
    slot: Option<usize>,
}

pub struct LineEdit {
    pub text: String,
    pub caret: usize,
    pub all: bool,
}

impl LineEdit {
    pub fn new(s: &str) -> Self {
        Self { text: s.to_string(), caret: s.len(), all: false }
    }

    pub fn insert_str(&mut self, s: &str) {
        let used = if self.all { 0 } else { self.text.chars().count() };
        let room = MAX_FIELD_CHARS.saturating_sub(used);
        let insert: String = s.chars().filter(|c| !c.is_control()).take(room).collect();
        if !insert.is_empty() {
            if std::mem::take(&mut self.all) {
                self.text.clear();
                self.caret = 0;
            }
            self.text.insert_str(self.caret, &insert);
            self.caret += insert.len();
        }
    }

    pub fn handle_key(&mut self, key: &winit::keyboard::Key, ctrl: bool) {
        use winit::keyboard::{Key, NamedKey};
        let prev = || self.text[..self.caret].grapheme_indices(true).next_back().map_or(0, |(i, _)| i);
        let next = || self.text[self.caret..].graphemes(true).next().map_or(self.caret, |g| self.caret + g.len());
        match key {
            Key::Named(NamedKey::Backspace | NamedKey::Delete) => {
                let range = if std::mem::take(&mut self.all) {
                    0..self.text.len()
                } else if matches!(key, Key::Named(NamedKey::Backspace)) {
                    prev()..self.caret
                } else {
                    self.caret..next()
                };
                self.caret = range.start;
                self.text.replace_range(range, "");
            }
            Key::Named(NamedKey::ArrowLeft) => (self.all, self.caret) = (false, prev()),
            Key::Named(NamedKey::ArrowRight) => (self.all, self.caret) = (false, next()),
            Key::Named(NamedKey::Home) => (self.all, self.caret) = (false, 0),
            Key::Named(NamedKey::End) => (self.all, self.caret) = (false, self.text.len()),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("a") => self.all = true,
            _ => {}
        }
    }
}

const EDITORS: [Wd; 4] = [Wd::FTemplate, Wd::FPercent, Wd::FW, Wd::FH];

fn edit_fields(prefs: &ConvertPrefs) -> [LineEdit; 4] {
    [prefs.template.as_str(), &prefs.percent, &prefs.width, &prefs.height].map(LineEdit::new)
}

fn draft<'a>(params: &Params, [template, percent, width, height]: &'a [LineEdit; 4], resize: bool, mode: u8, filter: ResizeFilter) -> Result<(Params, &'a str), &'static str> {
    let mut params = params.clone();
    params.resize = if resize {
        let mode = if mode == 0 {
            ResizeMode::Percent(dimension(&percent.text).ok_or("Enter a percentage between 1 and 65535")?)
        } else {
            let w = dimension(&width.text).ok_or("Enter a width between 1 and 65535")? as u32;
            let h = dimension(&height.text).ok_or("Enter a height between 1 and 65535")? as u32;
            if mode == 1 { ResizeMode::Fit(w, h) } else { ResizeMode::Exact(w, h) }
        };
        Some((mode, filter))
    } else {
        None
    };
    let template = template.text.trim();
    if template.is_empty() {
        return Err("The file name can't be empty");
    }
    Ok((params, template))
}

pub enum Ctl {
    Chip(String),
    Drop(String),
    Switch(bool),
    Seg(Vec<String>, usize),
    Slider(f32, String, bool),
    Field,
    Button { label: &'static str, primary: bool, enabled: bool },
}

pub struct Placed {
    pub id: Wd,
    pub rect: [f32; 4],
    pub ctl: Ctl,
}

pub struct RowText {
    pub x: f32,
    pub y: f32,
    pub h: f32,
    pub title: &'static str,
    pub desc: String,
}

#[derive(Default)]
pub struct Layout {
    pub cards: Vec<[f32; 4]>,
    pub rows: Vec<RowText>,
    pub items: Vec<Placed>,
    pub heads: Vec<(f32, f32, String)>,
    pub list: [f32; 4],
}


impl Layout {
    fn place(&mut self, id: Wd, rect: [f32; 4], ctl: Ctl) {
        self.items.push(Placed { id, rect, ctl });
    }

    fn card(&mut self, top: f32) {
        self.cards.push([RIGHT_X, top, RIGHT_W, 0.0]);
    }

    fn end_card(&mut self, top: &mut f32) {
        *top += self.cards.last().unwrap()[3] + 12.0;
    }

    fn option(&mut self, title: &'static str, desc: impl Into<String>, id: Wd, ctl: Ctl, width: f32) {
        self.option_row(title, desc, [(id, ctl, width)]);
    }

    fn sw(&mut self, title: &'static str, on: bool, d: [&str; 2], id: Wd) {
        self.option(title, d[usize::from(!on)], id, Ctl::Switch(on), 34.0);
    }

    fn option_row(&mut self, title: &'static str, desc: impl Into<String>, controls: impl IntoIterator<Item = (Wd, Ctl, f32)>) {
        let card = self.cards.last_mut().unwrap();
        let y = card[1] + card[3];
        card[3] += ROW_H;
        self.rows.push(RowText { x: RIGHT_X + 14.0, y, h: ROW_H, title, desc: desc.into() });
        let mut right = RIGHT_X + RIGHT_W - 14.0;
        for (id, ctl, width) in controls {
            let height = match &ctl {
                Ctl::Switch(_) => 20.0,
                Ctl::Field => 26.0,
                _ => 24.0,
            };
            let top = y + (ROW_H - height) / 2.0;
            self.place(id, [right - width, top, width, height], ctl);
            right -= width + 8.0;
        }
    }
}

struct EstimateJob {
    params: Params,
    round: u64,
    value: Option<Result<Estimate, String>>,
}

impl EstimateJob {
    fn text(&self, params: &Params) -> Option<String> {
        if self.params != *params {
            return None;
        }
        Some(match &self.value {
            None => "Measuring on the first picture\u{2026}".to_string(),
            Some(Err(_)) => "Couldn't measure this picture".to_string(),
            Some(Ok(e)) => {
                let mut s = human_size(e.bytes);
                if let Some(o) = e.original.filter(|o| *o > 0) {
                    s += &format!(" ({}% of the original)", (e.bytes * 100 + o / 2) / o);
                }
                match e.comparison {
                    PixelComparison::Unavailable => {}
                    PixelComparison::Identical => s += " \u{b7} identical 8-bit pixels",
                    PixelComparison::Psnr(db) => s += &format!(" \u{b7} {db:.1} dB"),
                }
                s
            }
        })
    }

}
struct Page {
    files: Vec<FileRow>,
    params: Params,
    scroll: f32,
    progress: Option<Arc<Progress>>,
    status: Option<(String, bool)>,
}

pub struct ConvertWindow {
    pub(crate) base: PanelBase,
    list_layer: Option<Pixmap>,
    pub animation: bool,
    other: Page,
    pub files: Vec<FileRow>,
    listed: HashSet<Vec<u16>>,
    pub params: Params,
    pub out_dir: Option<PathBuf>,
    editors: [LineEdit; 4],
    pub exists: IfExists,
    pub delete_original: bool,
    pub threads: usize,
    pub resize_on: bool,
    pub resize_mode: u8,
    pub filter: ResizeFilter,
    pub scroll: f32,
    pub hover: Option<Wd>,
    pub drag: Option<Wd>,
    pub focus: Option<Wd>,
    pub progress: Option<Arc<Progress>>,
    counts: OnceCell<(usize, usize, usize)>,
    pub status: Option<(String, bool)>,
    pub dropped: Vec<PathBuf>,
    hovers: HoverFades<Wd>,
    anims: Vec<(Wd, Tween)>,
    pub(crate) presses: Presses<Wd>,
    bar: Option<(usize, Tween)>,
    est: Option<EstimateJob>,
    body: Option<Pixmap>,
    fixed: Option<Pixmap>,
    xfade: Option<Xfade>,
    page_alpha: f32,
    desc_fx: DescFx<&'static str>,
    desc_page: Option<bool>,
}

impl std::ops::Deref for ConvertWindow {
    type Target = PanelBase;
    fn deref(&self) -> &PanelBase {
        &self.base
    }
}

impl std::ops::DerefMut for ConvertWindow {
    fn deref_mut(&mut self) -> &mut PanelBase {
        &mut self.base
    }
}

pub fn filter_label(f: ResizeFilter) -> &'static str {
    match f {
        ResizeFilter::Lanczos => "Lanczos-3",
        ResizeFilter::CatmullRom => "Catmull-Rom",
        ResizeFilter::Bilinear => "Bilinear",
        ResizeFilter::Nearest => "Nearest neighbour",
    }
}

fn human_size(bytes: u64) -> String {
    if bytes >= 10 << 20 {
        format!("{:.0} MB", bytes as f64 / (1 << 20) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

pub(crate) type Facts = (u64, bool, Option<(u32, u32)>);

pub(crate) type Looked = Vec<(PathBuf, Option<Facts>)>;

pub(crate) fn look_up(paths: Vec<PathBuf>) -> Looked {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|p| seen.insert(list_key(p)))
        .take(MAX_FILES + 1)
        .map(|p| {
            let facts = match std::fs::metadata(&p) {
                Ok(m) if m.is_file() => {
                    if m.len() > MAX_FILE_BYTES {
                        Some((m.len(), false, None))
                    } else {
                        match std::fs::File::open(&p) {
                            Ok(f) => {
                                let mut r = std::io::BufReader::new(f);
                                let animated = crate::anim::animated_in(&mut r);
                                let back = r.stream_position().ok().and_then(|at| r.seek_relative(-(at as i64)).ok());
                                Some((m.len(), animated, back.and_then(|()| picture_size(r, &p))))
                            }
                            Err(_) => Some((m.len(), false, None)),
                        }
                    }
                }
                Ok(_) => None,
                Err(_) => Some((0, false, None)),
            };
            (p, facts)
        })
        .collect()
}

pub(crate) fn list_key(p: &Path) -> Vec<u16> {
    let mut key = Vec::with_capacity(p.as_os_str().len());
    for unit in char::decode_utf16(p.as_os_str().encode_wide()) {
        match unit {
            Ok(c) if c.is_ascii() => key.push(u16::from(c.to_ascii_uppercase() as u8)),
            Ok(c) => {
                let mut upper = c.to_uppercase();
                let first = upper.next().unwrap_or(c);
                let mapped = if upper.next().is_some() { c } else { first };
                key.extend_from_slice(mapped.encode_utf16(&mut [0; 2]));
            }
            Err(e) => key.push(e.unpaired_surrogate()),
        }
    }
    if key.starts_with(&br"\\?\UNC\".map(u16::from)) {
        key.drain(1..7);
    } else if key.starts_with(&br"\\?\".map(u16::from)) {
        key.drain(..4);
    }
    key
}

fn picture_size<R: BufRead + Seek>(r: R, path: &Path) -> Option<(u32, u32)> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| image_dimensions(r, path))).ok().flatten()
}

fn unlist(listed: &mut HashSet<Vec<u16>>, src: &Source) {
    if let Source::File(p) = src {
        listed.remove(&list_key(p));
    }
}

fn slider_track(rect: [f32; 4], s: f32) -> (f32, f32) {
    (rect[0] + (SLIDER_LABEL_W + SLIDER_GAP) * s, rect[0] + rect[2] - SLIDER_MARGIN * s)
}

fn seg_at(x: f32, rect: [f32; 4], n: usize) -> usize {
    ((x - rect[0]) / rect[2].max(1.0) * n as f32).floor().clamp(0.0, n.saturating_sub(1) as f32) as usize
}

fn batch_line(total: usize, finished: usize, ended: bool, cancelling: bool, (done, skipped, failed): (usize, usize, usize)) -> String {
    if !ended {
        return if cancelling { "Cancelling\u{2026}".to_string() } else { format!("Converting {} of {total}\u{2026}", (finished + 1).min(total)) };
    }
    if finished < total {
        return format!("Cancelled: {done} of {total} converted");
    }
    let mut parts = Vec::new();
    if done > 0 || skipped == 0 {
        parts.push(format!("{done} converted"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    format!("Done: {}", parts.join(", "))
}

const EFFORT_RANGE: (i32, i32) = (0, 6);

impl ConvertWindow {
    pub fn new(el: &ActiveEventLoop, dark: bool, prefs: &ConvertPrefs) -> Result<Self> {
        let base = PanelBase::new(el, W, H, dark)?;
        Ok(Self {
            base,
            list_layer: None,
            animation: false,
            other: Page { files: Vec::new(), params: prefs.anim.clone(), scroll: 0.0, progress: None, status: None },
            files: Vec::new(),
            listed: HashSet::new(),
            params: prefs.params.clone(),
            out_dir: prefs.out_dir.clone(),
            editors: edit_fields(prefs),
            exists: prefs.exists,
            delete_original: false,
            threads: prefs.threads,
            resize_on: prefs.resize_on,
            resize_mode: prefs.resize_mode,
            filter: prefs.filter,
            scroll: 0.0,
            hover: None,
            drag: None,
            focus: None,
            progress: None,
            counts: OnceCell::new(),
            status: None,
            dropped: Vec::new(),
            hovers: HoverFades::new(),
            anims: Vec::new(),
            presses: Presses::new(),
            bar: None,
            body: None,
            fixed: None,
            xfade: None,
            page_alpha: 1.0,
            desc_fx: DescFx::new(),
            desc_page: None,
            est: None,
        })
    }

    pub fn running(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| !p.ended.load(Ordering::Acquire))
    }

    pub fn begin_batch(&mut self, batch: Arc<Progress>) {
        for (i, file) in self.files.iter_mut().enumerate() {
            file.slot = Some(i);
        }
        self.status = None;
        self.bar = None;
        self.counts.take();
        self.progress = Some(batch);
    }

    fn outcome(&self, row: &FileRow) -> Option<&Outcome> {
        self.progress.as_ref()?.outcome(row.slot?)
    }

    pub fn first_output(&self) -> Option<&Path> {
        self.files.iter().find_map(|row| match self.outcome(row)? {
            Outcome::Done(path) | Outcome::Kept(path, _) => Some(path.as_path()),
            _ => None,
        })
    }

    fn counts(&self) -> (usize, usize, usize) {
        if self.progress.is_none() || self.running() { return (0, 0, 0); }
        *self.counts.get_or_init(|| {
            let mut counts = (0, 0, 0);
            for outcome in self.files.iter().filter_map(|file| self.outcome(file)) {
                match outcome {
                    Outcome::Done(_) | Outcome::Kept(..) => counts.0 += 1,
                    Outcome::Skipped => counts.1 += 1,
                    Outcome::Failed(_) => counts.2 += 1,
                }
            }
            counts
        })
    }

    fn file_slots(&self) -> usize {
        MAX_FILES.saturating_sub(self.files.len() + self.other.files.len())
    }

    pub fn add_looked(&mut self, looked: Looked, incomplete: bool) {
        let (mut on_show, mut on_other) = (0, 0);
        let mut room = self.file_slots();
        let mut full = false;
        for (p, facts) in looked {
            let Some((size, animated, dims)) = facts else {
                continue;
            };
            let key = list_key(&p);
            if self.listed.contains(&key) {
                continue;
            }
            if room == 0 {
                full = true;
                break;
            }
            self.listed.insert(key);
            room -= 1;
            let mut info = match dims {
                Some((w, h)) => format!("{w} x {h}  \u{b7}  {}", human_size(size)),
                None => human_size(size),
            };
            if animated {
                info += "  \u{b7}  animated";
            }
            let name = p.file_name().map_or_else(|| "image".into(), |n| n.to_string_lossy().into_owned());
            let row = FileRow { src: Source::File(p), name, info, slot: None };
            if animated == self.animation {
                self.files.push(row);
                on_show += 1;
            } else {
                self.other.files.push(row);
                on_other += 1;
            }
        }
        if on_other > 0 && on_show == 0 && !self.running() {
            self.xfade = None;
            self.swap_page();
        }
        if full {
            self.status = Some((format!("The list holds {MAX_FILES} files at most"), true));
        } else if incomplete {
            self.status = Some(("Some folders could not be read in full. Check the file list.".into(), true));
        }
    }

    pub fn swap_page(&mut self) {
        if self.running() {
            return;
        }
        self.animation = !self.animation;
        swap(&mut self.files, &mut self.other.files);
        swap(&mut self.params, &mut self.other.params);
        swap(&mut self.scroll, &mut self.other.scroll);
        swap(&mut self.progress, &mut self.other.progress);
        self.counts.take();
        swap(&mut self.status, &mut self.other.status);
        self.focus = None;
        self.drag = None;
        self.anims.retain(|a| a.0 == Wd::Page);
        let now = Instant::now();
        let (to, s) = (usize::from(self.animation), self.scale());
        if let Some(xf) = self.xfade.as_mut().filter(|xf| xf.new.is_some() && !xf.over(now) && animations_on()) {
            if let Some(new) = xf.new.take()
                && let Some(mut shown) = Pixmap::new(xf.old.width(), xf.old.height())
            {
                let (fade_in, rise) = xf.look(now);
                xf.composite(&mut shown, &new, fade_in, rise, s);
                (xf.old, xf.base, xf.t0, xf.seen) = (shown, None, now, 1.0);
                if let Some(p) = &mut xf.page {
                    p.2 = to;
                }
            }
        } else {
            self.xfade = self.body.as_ref().filter(|_| animations_on()).cloned().map(|old| Xfade::new(old, now, self.page_alpha));
        }
        self.window.request_redraw();
    }

    pub fn add_pixels(&mut self, rgba: Arc<Vec<u8>>, w: u32, h: u32, name: String, dir: Option<PathBuf>) {
        if self.file_slots() == 0 {
            self.status = Some((format!("The list holds {MAX_FILES} files at most"), true));
            return;
        }
        let info = format!("{w} x {h}  \u{b7}  pinned image");
        let row = FileRow { src: Source::Pixels { rgba, w, h, name: name.clone(), dir }, name, info, slot: None };
        if self.animation {
            self.other.files.push(row);
            self.xfade = None;
            self.swap_page();
        } else {
            self.files.push(row);
        }
    }

    fn range_of(wd: Wd) -> (i32, i32) {
        match wd {
            Wd::Quality => (1, 100),
            Wd::Effort => EFFORT_RANGE,
            Wd::GifSpeed => (1, 30),
            Wd::Threads => (1, std::thread::available_parallelism().map_or(4, |n| n.get()) as i32),
            _ => (0, 1),
        }
    }

    pub fn slider_from_x(&mut self, wd: Wd, rect: [f32; 4], x: f32) {
        let (lo, hi) = Self::range_of(wd);
        let (t0, t1) = slider_track(rect, 1.0);
        let t = ((x / self.scale() - t0) / (t1 - t0)).clamp(0.0, 1.0);
        let v = (lo + (t * (hi - lo) as f32).round() as i32).clamp(lo, hi);
        self.xfade = None;
        match wd {
            Wd::Quality => self.params.quality = v as u8,
            Wd::Effort => self.params.effort = v as u8,
            Wd::GifSpeed => self.params.gif_speed = v as u8,
            Wd::Threads => self.threads = v as usize,
            _ => {}
        }
    }

    fn estimate_params(&self) -> Option<Params> {
        if self.animation || self.files.is_empty() || !(self.params.kind.has_quality() || self.params.kind.has_lossless_switch()) {
            return None;
        }
        self.draft().ok().map(|(params, _)| params)
    }

    pub fn estimate_wanted(&mut self) -> Option<(u64, Source, Params)> {
        if self.drag.is_some() || self.running() {
            return None;
        }
        let params = self.estimate_params()?;
        if self.est.as_ref().is_some_and(|job| job.value.is_none() || job.params == params) {
            return None;
        }
        let src = self.files.first()?.src.clone();
        static ROUND: AtomicU64 = AtomicU64::new(0);
        let round = ROUND.fetch_add(1, Ordering::Relaxed) + 1;
        self.est = Some(EstimateJob { params: params.clone(), round, value: None });
        self.window.request_redraw();
        Some((round, src, params))
    }

    pub fn set_estimate(&mut self, round: u64, res: Result<Estimate, String>) {
        if let Some(job) = &mut self.est
            && round == job.round
        {
            job.value = Some(res);
        }
        self.window.request_redraw();
    }

    fn slider_ctl(&self, wd: Wd) -> Ctl {
        let (lo, hi) = Self::range_of(wd);
        let val = match wd {
            Wd::Quality => self.params.quality as i32,
            Wd::Effort => self.params.effort as i32,
            Wd::GifSpeed => self.params.gif_speed as i32,
            Wd::Threads => self.threads as i32,
            _ => 0,
        };
        Ctl::Slider((val - lo) as f32 / (hi - lo).max(1) as f32, val.to_string(), false)
    }

    pub fn set_kind(&mut self, k: Kind) {
        self.xfade = None;
        self.params = Params { resize: self.params.resize, background: self.params.background, animation: self.params.animation, ..Params::new(k) };
    }

    pub fn layout(&self, t: &Text) -> Layout {
        let mut lay = Layout::default();
        let rc = [W - 40.0, 6.0, 28.0, 28.0];
        lay.place(Wd::Close, rc, Ctl::Chip(String::new()));
        let (px, ch) = (12.0, BOTTOM_Y - 14.0 - TOP);
        lay.cards.push([LEFT_X, TOP, LEFT_W, ch]);
        lay.heads.push((LEFT_X + 14.0, TOP + 11.0, "Files".into()));
        let (add_w, clr_w, by, right) = (t.measure("Add\u{2026}", px) + 22.0, 54.0, TOP + 8.0, LEFT_X + LEFT_W - 12.0);
        let r_clear = [right - clr_w, by, clr_w, 24.0];
        let r_add = [right - clr_w - 8.0 - add_w, by, add_w, 24.0];
        lay.place(Wd::Clear, r_clear, Ctl::Chip("Clear".into()));
        lay.place(Wd::AddFiles, r_add, Ctl::Chip("Add\u{2026}".into()));
        let (pics, anims) = if self.animation { (self.other.files.len(), self.files.len()) } else { (self.files.len(), self.other.files.len()) };
        let tab = |n, name: &str| if n > 0 { format!("{name}  {n}") } else { name.into() };
        let tabs = Ctl::Seg(vec![tab(pics, "Pictures"), tab(anims, "Animations")], usize::from(self.animation));
        let pr = [LEFT_X + 12.0, TOP + 40.0, LEFT_W - 24.0, 26.0];
        lay.place(Wd::Page, pr, tabs);
        lay.list = [LEFT_X + 6.0, TOP + LIST_TOP, LEFT_W - 12.0, LIST_H];
        let [lx, ly, lw, lh] = lay.list;
        let running = self.running();
        if !running {
            for i in file_rows(self.files.len(), self.scroll) {
                let y = ly + i as f32 * FILE_ROW_H - self.scroll + 9.0;
                let (top, bot) = (y.max(ly), (y + 24.0).min(ly + lh));
                if bot > top {
                    let r = [lx + lw - 30.0, top, 24.0, bot - top];
                    lay.place(Wd::Remove(i), r, Ctl::Chip("x".into()));
                }
            }
        }
        let (mut y, p) = (TOP, &self.params);
        let (k, kl) = (p.kind, p.kind.label());
        let dw = |lbl: &str| t.measure(lbl, px) + 46.0;
        let sl = |k| self.slider_ctl(k);
        let sg = |ls: &[&str], sel| Ctl::Seg(ls.iter().map(|l| l.to_string()).collect(), sel);

        lay.card(y);
        let blurb = match k {
            Kind::Png => "Lossless; universal compatibility",
            Kind::Jpeg => "Lossy; best suited to photographs",
            Kind::Webp if self.animation => "Animated; far smaller than GIF, with full colour and transparency",
            Kind::Webp => "Lossy or lossless; efficient for the web",
            Kind::Gif => "Plays everywhere; up to 256 colours per frame",
            Kind::Ico => "Windows icon, up to 256 \u{d7} 256 px",
        };
        let (fmt_ctl, fmt_w) = (Ctl::Drop(kl.into()), dw(kl));
        lay.option("Format", blurb, Wd::Format, fmt_ctl, fmt_w);
        if k.has_lossless_switch() {
            let d = ["Identical pixels, larger file", "Smaller file, a little loss"];
            lay.sw("Lossless", p.lossless, d, Wd::Lossless);
        }
        if k.has_quality() {
            let lock = k.has_lossless_switch() && p.lossless;
            let tip = if lock { "Locked at Max while Lossless is on" } else if k == Kind::Jpeg { "Recommended: 85" } else { "Recommended: 80" };
            let d = self.est.as_ref().and_then(|e| self.estimate_params().and_then(|q| e.text(&q))).unwrap_or_else(|| tip.into());
            let ctl = if lock { Ctl::Slider(1.0, "Max".into(), true) } else { sl(Wd::Quality) };
            lay.option("Quality", d, Wd::Quality, ctl, 200.0);
        }
        if k.has_lossless_switch() {
            let (d, ctl) = ("Higher values compress better but take longer", sl(Wd::Effort));
            lay.option("Effort", d, Wd::Effort, ctl, 200.0);
        }
        if k == Kind::Png {
            let lv = match p.png_level { PngLevel::Fast => 0, PngLevel::Default => 1, PngLevel::Best => 2 };
            let ctl = sg(&["Fast", "Default", "Best"], lv);
            let d = "Higher levels reduce size at the cost of encoding time";
            lay.option("Compression", d, Wd::Png, ctl, 168.0);
        }
        if embeds(k) && !self.animation {
            let d = ["Keeps wide-gamut colours (Display P3, Adobe RGB)", "Converts colours to sRGB"];
            lay.sw("Keep colour profile", p.keep_profile, d, Wd::Profile);
        }
        if can_hold(k) && !self.animation {
            let d = ["Keeps 10/16-bit depth. HDR is converted to SDR", "Reduces to 8-bit. HDR is converted to SDR"];
            lay.sw("High bit depth", p.deep, d, Wd::Deep);
        }
        if k == Kind::Gif {
            let (d, ctl) = ("A slower search improves colour accuracy", sl(Wd::GifSpeed));
            lay.option("Palette search", d, Wd::GifSpeed, ctl, 200.0);
        }
        lay.end_card(&mut y);

        lay.card(y);
        let rd = ["Scales each output image", "Keeps the original size"];
        lay.sw("Resize", self.resize_on, rd, Wd::Resize);
        if self.resize_on {
            let ctl = sg(&["Percent", "Fit", "Exact"], self.resize_mode as usize);
            lay.option("Mode", "", Wd::RMode, ctl, 186.0);
            if self.resize_mode == 0 {
                let d = "Percentage of the original dimensions";
                lay.option("Scale", d, Wd::FPercent, Ctl::Field, 84.0);
            } else {
                let d = if self.resize_mode == 1 { "Fit within these dimensions, preserving aspect ratio" } else { "Output exactly these dimensions" };
                let fs = [(Wd::FH, Ctl::Field, 76.0), (Wd::FW, Ctl::Field, 76.0)];
                lay.option_row("Size", d, fs);
            }
            let lbl = filter_label(self.filter);
            let (c, w) = (Ctl::Drop(lbl.into()), dw(lbl));
            lay.option("Filter", "", Wd::RFilter, c, w);
        }
        lay.end_card(&mut y);

        lay.card(y);
        let d = self.out_dir.as_ref().map_or_else(|| "Same folder as each source file".into(), |d| d.display().to_string());
        let custom = self.out_dir.is_some();
        let fol = (Wd::Folder, sg(&["Source", "Custom"], usize::from(custom)), 120.0);
        let ch = custom.then(|| (Wd::Choose, Ctl::Chip("Choose\u{2026}".into()), 76.0));
        lay.option_row("Folder", d, std::iter::once(fol).chain(ch));
        let td = "Tokens: {name} {n} {w} {h} {date} {time}";
        lay.option("File name", td, Wd::FTemplate, Ctl::Field, 170.0);
        let ex = match self.exists { IfExists::Rename => 0, IfExists::Overwrite => 1, IfExists::Skip => 2 };
        let ec = sg(&["Rename", "Overwrite", "Skip"], ex);
        lay.option("If it exists", "", Wd::Exists, ec, 204.0);
        let dd = ["Moves the source file to the Recycle Bin", "Keeps the source file"];
        lay.sw("Delete original", self.delete_original, dd, Wd::DelOrig);
        let (dt, ct) = ("Number of files converted concurrently", sl(Wd::Threads));
        lay.option("Threads", dt, Wd::Threads, ct, 200.0);
        lay.end_card(&mut y);

        let btn = |label, primary, enabled| Ctl::Button { label, primary, enabled };
        let (act, lbl) = if running { (Wd::Cancel, "Cancel") } else { (Wd::Convert, "Convert") };
        let c1 = btn("Restore defaults", false, true);
        lay.place(Wd::Defaults, [16.0, BOTTOM_Y + 14.0, 128.0, 28.0], c1);
        let c2 = btn(lbl, !running, running || !self.files.is_empty());
        lay.place(act, [W - 146.0, BOTTOM_Y + 8.0, 130.0, 36.0], c2);
        if !running && self.counts().0 > 0 {
            let c3 = btn("Open folder", false, true);
            lay.place(Wd::OpenFolder, [W - 258.0, BOTTOM_Y + 11.0, 104.0, 30.0], c3);
        }
        lay
    }

    pub fn hit(&self, t: &Text, x: f32, y: f32) -> Option<(Wd, [f32; 4])> {
        let s = self.scale();
        let (lx, ly) = (x / s, y / s);
        self.layout(t)
            .items
            .into_iter()
            .rev()
            .find(|p| lx >= p.rect[0] && lx < p.rect[0] + p.rect[2] && ly >= p.rect[1] && ly < p.rect[1] + p.rect[3])
            .map(|p| (p.id, self.scale_rect(p.rect)))
    }

    pub fn click(&mut self, wd: Wd, rect: [f32; 4]) -> Option<Effect> {
        self.focus = None;
        if wd != Wd::Page {
            self.xfade = None;
        }
        match wd {
            Wd::Close => return Some(Effect::Close),
            Wd::AddFiles => return Some(Effect::AddFiles),
            Wd::Clear | Wd::Remove(_) if self.running() => {}
            Wd::Clear => {
                self.presses.clear();
                self.files.drain(..).for_each(|f| unlist(&mut self.listed, &f.src));
                self.scroll = 0.0;
                if !self.animation { self.est = None; }
                (self.progress, self.status) = (None, None);
            }
            Wd::Remove(i) if i < self.files.len() => {
                self.presses.clear();
                self.counts.take();
                let removed = self.files.remove(i);
                unlist(&mut self.listed, &removed.src);
                if i == 0 && !self.animation { self.est = None; }
                self.scroll_by(0.0);
                if self.files.is_empty() { self.progress = None; }
            }
            Wd::Remove(_) => {}
            Wd::Page if (seg_at(self.cursor.0, rect, 2) == 1) != self.animation => self.swap_page(),
            Wd::Page => {}
            Wd::Format => return Some(Effect::FormatMenu(rect)),
            Wd::RFilter => return Some(Effect::FilterMenu(rect)),
            Wd::Lossless => self.params.lossless = !self.params.lossless,
            Wd::Deep => self.params.deep = !self.params.deep,
            Wd::Profile => self.params.keep_profile = !self.params.keep_profile,
            Wd::Png => self.params.png_level = [PngLevel::Fast, PngLevel::Default, PngLevel::Best][seg_at(self.cursor.0, rect, 3)],
            Wd::Resize => self.resize_on = !self.resize_on,
            Wd::RMode => self.resize_mode = seg_at(self.cursor.0, rect, 3) as u8,
            Wd::Folder if seg_at(self.cursor.0, rect, 2) == 0 => self.out_dir = None,
            Wd::Folder if self.out_dir.is_none() => return Some(Effect::ChooseFolder),
            Wd::Folder => {}
            Wd::Choose => return Some(Effect::ChooseFolder),
            Wd::Exists => self.exists = [IfExists::Rename, IfExists::Overwrite, IfExists::Skip][seg_at(self.cursor.0, rect, 3)],
            Wd::DelOrig => self.delete_original = !self.delete_original,
            Wd::FPercent | Wd::FW | Wd::FH | Wd::FTemplate => {
                self.focus = Some(wd);
                if let Some(e) = self.editor_mut() {
                    (e.all, e.caret) = (true, e.text.len());
                }
            }
            Wd::Quality if self.params.kind.has_lossless_switch() && self.params.lossless => {}
            Wd::Quality | Wd::Effort | Wd::GifSpeed | Wd::Threads => {
                self.drag = Some(wd);
                self.slider_from_x(wd, rect.map(|v| v / self.scale()), self.cursor.0);
            }
            Wd::Convert => return Some(Effect::Convert),
            Wd::Cancel => return Some(Effect::Cancel),
            Wd::OpenFolder => return Some(Effect::OpenFolder),
            Wd::Defaults => {
                let p = ConvertPrefs::default();
                [self.params, self.other.params] = if self.animation { [p.anim.clone(), p.params.clone()] } else { [p.params.clone(), p.anim.clone()] };
                (self.threads, self.editors, self.exists) = (p.threads, edit_fields(&p), p.exists);
                (self.resize_on, self.resize_mode, self.filter, self.out_dir) = (p.resize_on, p.resize_mode, p.filter, p.out_dir);
                (self.delete_original, self.status, self.focus) = (false, None, None);
            }
        }
        None
    }

    pub fn prefs(&self) -> ConvertPrefs {
        let (pics, anims) = if self.animation { (&self.other.params, &self.params) } else { (&self.params, &self.other.params) };
        let [template, percent, width, height] = self.editors.each_ref().map(|editor| editor.text.clone());
        ConvertPrefs {
            params: pics.clone(),
            anim: anims.clone(),
            threads: self.threads,
            template,
            exists: self.exists,
            resize_on: self.resize_on,
            resize_mode: self.resize_mode,
            percent,
            width,
            height,
            filter: self.filter,
            out_dir: self.out_dir.clone(),
        }
    }

    pub fn editor_mut(&mut self) -> Option<&mut LineEdit> {
        let f = self.focus?;
        Some(&mut self.editors[EDITORS.iter().position(|&field| field == f)?])
    }

    fn draft(&self) -> Result<(Params, &str), &'static str> {
        draft(&self.params, &self.editors, self.resize_on, self.resize_mode, self.filter)
    }

    pub fn build(&self) -> Result<(Params, Output), String> {
        let (p, template) = self.draft()?;
        let out = Output { dir: self.out_dir.clone(), template: template.to_string(), if_exists: self.exists, delete_original: self.delete_original };
        Ok((p, out))
    }

    fn hv(&self, wd: Wd, now: Instant) -> f32 {
        self.hovers.value(&wd, now)
    }

    fn draw_seg_ctl(&self, pix: &mut Pixmap, r: [f32; 4], (labels, v): (&[String], f32), id: Wd, now: Instant, semibold: &Text) {
        let s = self.scale();
        let (hv, pr) = (self.hv(id, now), self.presses.value(&id, now));
        let seg_w = r[2] / labels.len().max(1) as f32;
        let hot_i = ((self.cursor.0 - r[0]) / seg_w).floor().clamp(0.0, (labels.len() - 1) as f32) as usize;
        draw_seg(pix, r, labels, v, pr, false, |i| if i == hot_i { hv } else { 0.0 }, Some(semibold), 11.0 * s, &self.pal, s);
    }

    pub fn draw(&mut self, text: Option<&Text>, dark: bool) {
        if let Some(p) = &self.progress { p.begin_draw(); }
        if self.base.draw_opening() { return; }
        let (Some(t), size) = (text, self.window.inner_size()) else { return };
        if size.width == 0 || size.height == 0 { return; }
        let (s, now) = (self.scale(), Instant::now());
        self.base.prepare_paint(dark, (size.width, size.height));
        let pal = self.pal;
        let pressing = self.presses.step(now, self.drag);
        let mut anim_on = self.hovers.update(self.hover, now) | pressing;
        if self.draw_switch_frame(t, now) {
            if pressing { self.window.request_redraw(); }
            return;
        }
        for slot in [&mut self.base.canvas, &mut self.body, &mut self.fixed] {
            ensure_pixmap(slot, size.width, size.height);
        }
        let lay = self.layout(t);
        let fx_rows: Vec<_> = lay.rows.iter().map(|r| (r.title, r.desc.as_str(), !(r.title == "Quality" && !self.files.is_empty()))).collect();
        self.desc_fx.update(&fx_rows, now, self.desc_page != Some(self.animation));
        self.desc_page = Some(self.animation);
        anim_on |= self.desc_fx.active(now);
        self.anims.retain(|a| lay.items.iter().any(|p| p.id == a.0));
        self.presses.retain(|k| lay.items.iter().any(|p| p.id == *k));
        let lpx = [(lay.list[0] * s) as u32, (lay.list[1] * s) as u32, (lay.list[2] * s).ceil() as u32, (lay.list[3] * s).ceil() as u32];
        ensure_pixmap(&mut self.list_layer, lpx[2].max(1), lpx[3].max(1));
        let Some(mut pix) = self.base.canvas.take().filter(|_| self.base.bg.is_some()) else { return };
        let (Some(mut body), Some(mut fixed), Some(mut list)) = (self.body.take(), self.fixed.take(), self.list_layer.take()) else {
            self.base.canvas = Some(pix);
            return;
        };
        self.base.paint_chrome(&mut pix, "Convert", (W, self.hv(Wd::Close, now), self.presses.value(&Wd::Close, now)), Some(t));
        body.fill(Color::TRANSPARENT);
        fixed.fill(Color::TRANSPARENT);
        let sb_arc = self.semibold.clone();
        let sb = sb_arc.as_deref().unwrap_or(t);
        let running = self.running();
        for c in &lay.cards {
            glass_card(&mut body, c.map(|v| v * s), 14.0 * s, s, &pal);
        }
        for (x, y, ttl) in &lay.heads {
            if !ttl.is_empty() { sb.draw(&mut body, ttl, x * s, y * s, 12.5 * s, pal.text); }
        }
        for r in &lay.rows {
            let cl = lay.items.iter().filter(|p| p.rect[0] >= RIGHT_X && p.rect[1] >= r.y && p.rect[1] < r.y + r.h).map(|p| p.rect[0]).fold(f32::MAX, f32::min);
            let room = ((cl.min(RIGHT_X + RIGHT_W) - r.x - 10.0) * s).max(20.0);
            let (tx, ty, fh) = (r.x * s, (r.y + 6.0) * s, (r.h - 15.6) / 2.0 * s);
            if r.desc.is_empty() {
                sb.draw(&mut body, r.title, tx, (r.y * s) + fh, 12.5 * s, pal.text);
                continue;
            }
            sb.draw(&mut body, r.title, tx, ty, 12.5 * s, pal.text);
            let (px, dy) = (10.5 * s, (r.y + 22.0) * s);
            if let Some((from, p)) = self.desc_fx.fading(r.title, now) && !needs_shaping(from) && !needs_shaping(&r.desc) {
                let (a, b) = (fit_text(t, &normalize_display(from), px, room), fit_text(t, &normalize_display(&r.desc), px, room));
                fade_text(t, &mut body, &a, &b, p, tx, dy, px, room, pal.dim, s);
            } else {
                let txt = fit_text(t, &r.desc, px, room);
                t.draw(&mut body, &txt, tx, dy, px, pal.dim);
            }
        }
        list.fill(Color::TRANSPARENT);
        let (lw, lh) = (lpx[2] as f32, lpx[3] as f32);
        if self.files.is_empty() {
            let msg = if self.animation { "Drop animations here" } else { "Drop pictures here" };
            sb.draw_centered(&mut list, msg, lw / 2.0, lh / 2.0, 13.0 * s, mix(pal.dim, pal.text, 0.35));
        }
        let room = (lay.list[2] - 52.0) * s;
        let fname = |p: &Path| p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        for i in file_rows(self.files.len(), self.scroll) {
            let f = &self.files[i];
            let y = i as f32 * FILE_ROW_H - self.scroll;
            if y + FILE_ROW_H < 0.0 || y > lay.list[3] { continue; }
            if i % 2 == 0 {
                let rr = [0.0, y * s, lw, (FILE_ROW_H - 4.0) * s];
                let p = paint(pal.text, if pal.dark { 8 } else { 10 });
                fill_round_rect(&mut list, rr, 9.0 * s, &p);
            }
            let (sub, col) = match self.outcome(f) {
                None => (f.info.clone(), pal.dim),
                Some(Outcome::Done(p)) => (format!("\u{2192} {}", fname(p)), [52, 190, 140]),
                Some(Outcome::Kept(p, w)) => (format!("\u{2192} {} (original kept: {w})", fname(p)), pal.dim),
                Some(Outcome::Skipped) => ("Skipped: the output file already exists".into(), pal.dim),
                Some(Outcome::Failed(e)) => (plain(e), pal.danger),
            };
            for (dt, raw_s, dy, px, c) in [(sb, f.name.as_str(), 5.0, 12.0, pal.text), (t, sub.as_str(), 22.0, 10.5, col)] {
                let (txt, yy, pxs) = (normalize_display(raw_s), (y + dy) * s, px * s);
                if dt.draw_system(&mut list, &txt, 10.0 * s, yy, pxs, room, c).is_none() {
                    dt.draw(&mut list, &fit_text(dt, &txt, pxs, room), 10.0 * s, yy, pxs, c);
                }
            }
            if running { continue; }
            let (rm, rp) = (self.hv(Wd::Remove(i), now), self.presses.value(&Wd::Remove(i), now));
            let (cx, cy, k) = ((lay.list[2] - 18.0) * s, (y + 19.0) * s, 3.6 * s * (1.0 - 0.18 * rp));
            if rp > 0.0 {
                let [lr, lg, lb, la] = pal.lift;
                let rad = 11.0 * s * (1.0 - 0.1 * rp);
                let p = paint([lr, lg, lb], (la as f32 * rp.min(1.0)) as u8);
                list.fill_circle(cx, cy, rad, &p);
            }
            let kc = mix(pal.dim, pal.text, (rm + rp.clamp(0.0, 1.0)).min(1.0));
            stroke_cross(&mut list, [cx, cy], k, kc, &cap_stroke(1.3 * s));
        }
        let (mut fixed_rect, mut page_from) = (None, None);
        let pill = |pix: &mut Pixmap, r: [f32; 4], (hv, pr, a): (f32, f32, f32), prim: bool| {
            let rr = pressed_rect(r, pr);
            if prim { fill_accent_pill(pix, rr, (255.0 * a * (0.9 + 0.1 * hv)) as u8); } else { glass_chip(pix, rr, hv.max(pr.clamp(0.0, 1.0)) * a, false, s, &pal); }
            press_wash(pix, rr, rr[3] / 2.0, pr * a, pal.dark && !prim);
        };
        for it in &lay.items {
            let r = self.scale_rect(it.rect);
            let (cy, hv, pr) = (r[1] + r[3] / 2.0, self.hv(it.id, now), self.presses.value(&it.id, now));
            match &it.ctl {
                Ctl::Chip(_) if matches!(it.id, Wd::Remove(_) | Wd::Close) => {}
                Ctl::Chip(_) | Ctl::Button { .. } => {
                    let (lbl, a, prim, px) = match &it.ctl {
                        Ctl::Button { label, primary, enabled } => (*label, if *enabled { 1.0 } else { 0.45 }, *primary, if *primary { 13.0 } else { 12.5 }),
                        Ctl::Chip(l) => (l.as_str(), if running && it.id == Wd::Clear { 0.45 } else { 1.0 }, false, 11.5),
                        _ => unreachable!(),
                    };
                    pill(&mut body, r, (hv, pr, a), prim);
                    let col = if prim { [255; 3] } else { mix(pal.dim, pal.text, a) };
                    sb.draw_centered(&mut body, lbl, r[0] + r[2] / 2.0, cy, px * s, col);
                }
                Ctl::Drop(lbl) => {
                    pill(&mut body, r, (hv, pr, 1.0), false);
                    let (px, aw, gap) = (11.5 * s, 7.0 * s, 7.0 * s);
                    let lw = sb.measure(lbl, px);
                    let left = r[0] + (r[2] - lw - gap - aw) / 2.0;
                    sb.draw_centered(&mut body, lbl, left + lw / 2.0, cy, px, pal.text);
                    let ax = left + lw + gap;
                    body.fill_opt(polyline(&[(ax, cy - 1.8 * s), (ax + aw, cy - 1.8 * s), (ax + aw / 2.0, cy + 2.2 * s)], true), &paint(pal.text, 255));
                }
                Ctl::Switch(on) => {
                    let (v, m) = anim(&mut self.anims, it.id, f32::from(u8::from(*on)), KNOB_MS, EASE_SPRING, now);
                    anim_on |= m;
                    draw_switch_track(&mut body, r, v, hv, 235, s, &pal);
                    draw_switch_knob(&mut body, r, v, pr, false, s);
                }
                Ctl::Seg(labels, sel) => {
                    let starts = self.anims.iter().any(|(id, tw)| *id == it.id && tw.target_differs(*sel as f32));
                    let (v, m) = anim(&mut self.anims, it.id, *sel as f32, PILL_MS, EASE_PILL, now);
                    anim_on |= m;
                    if it.id == Wd::Page && starts { page_from = Some(v); }
                    let tgt = if it.id == Wd::Page {
                        fixed_rect = tiny_skia::IntRect::from_xywh(r[0] as i32 - 3, r[1] as i32 - 3, r[2].ceil() as u32 + 6, r[3].ceil() as u32 + 6);
                        &mut fixed
                    } else { &mut body };
                    self.draw_seg_ctl(tgt, r, (labels, v), it.id, now, sb);
                }
                Ctl::Slider(pos, lbl, locked) => {
                    let (pos, m) = anim(&mut self.anims, it.id, *pos, SLIDE_MS, EASE_PAGE, now);
                    anim_on |= m;
                    let (pos, px) = (pos.clamp(0.0, 1.0), 11.5 * s);
                    let lx = r[0] + (SLIDER_LABEL_W * s - t.measure(lbl, px)).max(0.0);
                    let ly = r[1] + (r[3] - t.line_height(px)) / 2.0;
                    t.draw(&mut body, lbl, lx, ly, px, pal.text);
                    let (t0, t1) = slider_track(r, s);
                    let (track, kx) = (cap_stroke(3.0 * s), t0 + (t1 - t0) * pos);
                    let surf = paint(if pal.dark { [255; 3] } else { [20, 32, 64] }, if pal.dark { 55 } else { 45 });
                    let fill = accent_paint([t0, cy, (kx - t0).max(1.0), 1.0]);
                    for (end, p) in [(t1, surf), (kx.max(t0 + 0.1), fill)] {
                        let ln = polyline(&[(t0, cy), (end, cy)], false);
                        body.stroke_opt(ln, &p, &track);
                    }
                    if !*locked {
                        let kr = (5.5 + hv + 1.5 * pr) * s;
                        if pr > 0.0 {
                            let ga = (70.0 * pr.min(1.0)) as u8;
                            let g = accent_paint_a([kx - kr, cy - kr, 2.0 * kr, 2.0 * kr], ga);
                            body.fill_circle(kx, cy, kr + 4.0 * s * pr, &g);
                        }
                        body.fill_circle(kx, cy + 0.8 * s, kr, &paint([0, 6, 20], 60));
                        body.fill_circle(kx, cy, kr, &paint([255; 3], 255));
                    }
                }
                Ctl::Field => {
                    let ed_on = self.focus == Some(it.id);
                    let ed = &self.editors[EDITORS.iter().position(|&f| f == it.id).unwrap_or(0)];
                    draw_panel_field(&mut body, r, ed_on, hv, s, &pal);
                    let (px, tx, fr) = (12.0 * s, r[0] + 9.0 * s, r[2] - 18.0 * s);
                    let (lh, fit) = (t.line_height(px), fit_text_left(t, &ed.text, px, fr));
                    let ty = r[1] + r[3] / 2.0 - lh / 2.0;
                    if ed_on && ed.all && !ed.text.is_empty() {
                        let sel = [r[0] + 8.0 * s, r[1] + 4.0 * s, t.measure(&fit, px).min(fr) + 2.0 * s, r[3] - 8.0 * s];
                        fill_round_rect(&mut body, sel, 4.0 * s, &paint([59, 120, 245], 70));
                    }
                    t.draw(&mut body, &fit, tx, ty, px, pal.text);
                    if it.id == Wd::FPercent {
                        t.draw(&mut body, "%", tx + t.measure(&fit, px) + 3.0 * s, ty, px, pal.dim);
                    }
                    if ed_on && !ed.all {
                        let bef = &ed.text[..ed.caret.min(ed.text.len())];
                        draw_caret(&mut body, (tx + t.measure(&fit_text_left(t, bef, px, fr), px) + s).round(), ty, lh, s, pal.text);
                    }
                }
            }
        }
        let (bx, bw) = (162.0 * s, (W - 162.0 - 16.0 - 130.0 - 8.0 - 112.0 - 12.0) * s);
        let mut st = self.status.as_ref().map(|(m, e)| (m.clone(), if *e { pal.danger } else { pal.dim }));
        if let Some(pr) = &self.progress {
            let fin = pr.finished.load(Ordering::Relaxed);
            let frac = if pr.total == 0 { 0.0 } else { fin as f32 / pr.total as f32 };
            fill_round_rect(&mut body, [bx, (BOTTOM_Y + 30.0) * s, bw, 5.0 * s], 2.5 * s, &paint4(pal.field));
            let batch = Arc::as_ptr(pr) as usize;
            let (_, tw) = match &mut self.bar { Some(e) if e.0 == batch => e, _ => self.bar.insert((batch, Tween::at(frac))) };
            let (shown, m) = tw.step(frac, PAGE_RISE_MS, EASE_PAGE, now);
            let shown = shown.clamp(0.0, 1.0);
            anim_on |= m;
            if shown > 0.0 {
                let fw = (bw * shown).max(5.0 * s);
                let br = [bx, (BOTTOM_Y + 30.0) * s, fw, 5.0 * s];
                fill_round_rect(&mut body, br, 2.5 * s, &accent_paint([bx, 0.0, fw, 1.0]));
            }
            if st.is_none() {
                let counts = self.counts();
                let msg = batch_line(pr.total, fin, !running, pr.cancel.load(Ordering::Relaxed), counts);
                st = Some((msg, if counts.2 > 0 { pal.danger } else { pal.dim }));
            }
        } else {
            self.bar = None;
        }
        if let Some((msg, col)) = st {
            t.draw(&mut body, &fit_text(t, &msg, 11.5 * s, bw), bx, (BOTTOM_Y + 10.0) * s, 11.5 * s, col);
        }
        body.draw_layer(lpx[0] as i32, lpx[1] as i32, &list, 1.0);
        let mut began = false;
        let active_xf = self.xfade.as_mut().filter(|xf| xf.new.is_none() && !xf.over(now) && xf.old.width() == pix.width() && xf.old.height() == pix.height());
        if let Some(xf) = active_xf {
            anim_on = true;
            let (fade_in, rise) = xf.look(now);
            self.page_alpha = through(fade_in).1;
            (xf.base, xf.new, xf.dark) = (Some(pix.clone()), Some(body.clone()), pal.dark);
            xf.page = lay.items.iter().find(|it| it.id == Wd::Page).and_then(|it| match &it.ctl { Ctl::Seg(ls, sel) => Some((it.rect, ls.clone(), *sel)), _ => None });
            xf.composite(&mut pix, &body, fade_in, rise, s);
            began = true;
        } else {
            (self.xfade, self.page_alpha) = (None, 1.0);
            pix.draw_layer(0, 0, &body, 1.0);
        }
        if let Some(rc) = fixed_rect && let Some(part) = fixed.as_ref().clone_rect(rc) {
            pix.draw_layer(rc.x(), rc.y(), &part, 1.0);
        }
        self.base.blit(&pix);
        if let Some(start) = began.then(Instant::now) {
            if let Some(xf) = self.xfade.as_mut() { xf.t0 = start; }
            if let Some(from) = page_from && let Some((_, tw)) = self.anims.iter_mut().find(|a| a.0 == Wd::Page) {
                tw.restart_from(from, start, PILL_MS, EASE_PILL);
            }
        }
        (self.base.canvas, self.body, self.fixed, self.list_layer) = (Some(pix), Some(body), Some(fixed), Some(list));
        if anim_on {
            self.window.request_redraw();
        }
    }

    fn draw_switch_frame(&mut self, t: &Text, now: Instant) -> bool {
        let Some(xf) = self.xfade.as_ref().filter(|xf| !xf.over(now) && xf.dark == self.pal.dark) else {
            return false;
        };
        let (Some(base), Some(new)) = (&xf.base, &xf.new) else {
            return false;
        };
        let Some(mut pix) = self.base.canvas.take_if(|pix| base.width() == pix.width() && base.height() == pix.height()) else {
            return false;
        };
        let s = self.scale();
        let (fade_in, rise) = xf.look(now);
        pix.data_mut().copy_from_slice(base.data());
        xf.composite(&mut pix, new, fade_in, rise, s);
        if let Some((rect, labels, sel)) = &xf.page {
            let (v, _) = anim(&mut self.anims, Wd::Page, *sel as f32, PILL_MS, EASE_PILL, now);
            let semibold_arc = self.semibold.clone();
            let semibold = semibold_arc.as_deref().unwrap_or(t);
            self.draw_seg_ctl(&mut pix, self.scale_rect(*rect), (labels, v), Wd::Page, now, semibold);
        }
        self.page_alpha = through(fade_in).1;
        self.base.blit(&pix);
        self.base.canvas = Some(pix);
        self.window.request_redraw();
        true
    }

    pub fn scroll_by(&mut self, dy: f32) {
        if dy.is_finite() {
            let max = (self.files.len() as f32 * FILE_ROW_H - LIST_H).max(0.0);
            self.scroll = (self.scroll + dy).clamp(0.0, max);
        }
    }
}

struct Xfade {
    old: Pixmap,
    base: Option<Pixmap>,
    new: Option<Pixmap>,
    t0: Instant,
    seen: f32,
    page: Option<([f32; 4], Vec<String>, usize)>,
    dark: bool,
}

impl Xfade {
    fn new(old: Pixmap, t0: Instant, seen: f32) -> Self {
        Self { old, base: None, new: None, t0, seen, page: None, dark: false }
    }

    fn look(&self, now: Instant) -> (f32, f32) {
        let ms = now.saturating_duration_since(self.t0).as_secs_f32() * 1000.0;
        (bezier(EASE_OUT, (ms / PAGE_FADE_MS).clamp(0.0, 1.0)), PAGE_RISE_PX * (1.0 - bezier(EASE_PAGE, (ms / PAGE_RISE_MS).clamp(0.0, 1.0))))
    }

    fn composite(&self, pix: &mut Pixmap, new: &Pixmap, fade_in: f32, rise: f32, s: f32) {
        let (out, inn) = through(fade_in);
        if self.seen * out > 0.0 {
            pix.draw_layer(0, 0, &self.old, self.seen * out);
        }
        if inn > 0.0 {
            pix.draw_layer(0, (rise * s).round() as i32, new, inn);
        }
    }

    fn over(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.t0).as_secs_f32() * 1000.0 >= PAGE_RISE_MS.max(PAGE_FADE_MS)
    }
}

fn through(fade_in: f32) -> (f32, f32) {
    let f = fade_in.clamp(0.0, 1.0);
    (1.0 - (f / 0.45).min(1.0), ((f - 0.35) / 0.65).max(0.0))
}

fn anim(anims: &mut Vec<(Wd, Tween)>, id: Wd, target: f32, ms: f32, ease: crate::settings::Ease, now: Instant) -> (f32, bool) {
    let i = match anims.iter().position(|a| a.0 == id) {
        Some(i) => i,
        None => {
            anims.push((id, Tween::at(target)));
            anims.len() - 1
        }
    };
    anims[i].1.step(target, ms, ease, now)
}
