use crate::capture::{Frame, virtual_screen};
use crate::menu::{self, Entry, LayeredDib, Open};
use crate::recfmt::{self, Settings};
use crate::record::{self, Border};
use crate::settings::{self, *};
use crate::text::Text;
use std::cell::{Cell as StdCell, RefCell};
use std::ffi::c_void;
use std::mem::take;
use std::rc::Rc;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
use windows::core::{PCWSTR, w};

#[derive(PartialEq)]
pub enum Ev {
    Begin,
    TooSmall(u32, u32),
    Stop,
    Pause(bool),
    Discard,
    Cancel,
    Reselect,
    Area([i32; 4]),
    Change(Settings),
}

#[derive(PartialEq)]
enum Phase {
    Ready,
    Countdown,
    Recording,
    Paused,
}

#[derive(Clone, Copy, PartialEq)]
enum Chip {
    Format,
    Fps,
    Size,
    Pointer,
    Delay,
    More,
}

#[derive(Clone, Copy, PartialEq)]
enum Item {
    Record,
    Stop,
    Pause,
    Discard,
    Cancel,
    Chip(Chip),
    Size,
    Grip,
    Text,
    Dot,
    Sep,
}

impl Item {
    fn clickable(self) -> bool {
        !matches!(self, Item::Text | Item::Dot | Item::Sep)
    }
}

const HIT_L: u8 = 1;
const HIT_R: u8 = 2;
const HIT_T: u8 = 4;
const HIT_B: u8 = 8;
const HIT_MOVE: u8 = 16;

fn region_hit(area: [i32; 4], p: (i32, i32)) -> u8 {
    const GRAB: i32 = 12;
    let [x, y, w, h] = area;
    let (r, b) = (x + w, y + h);
    if p.0 < x - GRAB || p.0 > r + GRAB || p.1 < y - GRAB || p.1 > b + GRAB {
        return 0;
    }
    let mut hit = 0;
    if (p.0 - x).abs() <= GRAB && (p.0 - x).abs() <= (p.0 - r).abs() {
        hit |= HIT_L;
    } else if (p.0 - r).abs() <= GRAB {
        hit |= HIT_R;
    }
    if (p.1 - y).abs() <= GRAB && (p.1 - y).abs() <= (p.1 - b).abs() {
        hit |= HIT_T;
    } else if (p.1 - b).abs() <= GRAB {
        hit |= HIT_B;
    }
    if hit == 0 && p.0 >= x && p.0 < r && p.1 >= y && p.1 < b {
        hit = HIT_MOVE;
    }
    hit
}

struct Drag {
    hit: u8,
    last: StdCell<[i32; 4]>,
    cursor: (i32, i32),
    area: [i32; 4],
    body: [i32; 4],
}

struct SizeEdit {
    w: String,
    h: String,
    on_h: bool,
    fresh: bool,
}

impl SizeEdit {
    fn input(&mut self) -> &mut String {
        let field = if self.on_h { &mut self.h } else { &mut self.w };
        if take(&mut self.fresh) {
            field.clear();
        }
        field
    }
}

struct Slot {
    item: Item,
    rect: [f32; 4],
    label: String,
}

const BAR_H: f32 = 48.0;
const BTN_H: f32 = 32.0;
const PAD: f32 = 10.0;
const GAP: f32 = 6.0;
const MARGIN: f32 = 2.0;
const TEXT_PX: f32 = 13.5;
const SPACE: f32 = 8.0;
const FRAME_GAP: i32 = 5;
const FADE_MS: f32 = 140.0;

const TEAL: [u8; 3] = [44, 178, 132];
const RED: [u8; 3] = [235, 64, 52];
const AMBER: [u8; 3] = [240, 170, 40];

struct St {
    hwnd: HWND,
    dib: LayeredDib,
    body: [i32; 4],
    backdrop: Option<(Pixmap, [i32; 4])>,
    area: [i32; 4],
    scale: f32,
    dark: bool,
    text: Arc<Text>,
    settings: Settings,
    phase: Phase,
    cells: Vec<Slot>,
    hover: Option<usize>,
    pressed: Option<usize>,
    body_y: i32,
    centre_x: i32,
    work: [i32; 4],
    started: Instant,
    paused_total: Duration,
    paused_since: Option<Instant>,
    countdown_end: Instant,
    shown: i64,
    border: Option<Border>,
    on_event: Rc<dyn Fn(Ev)>,
    alpha: u8,
    edit: Option<SizeEdit>,
    drag: Option<Drag>,
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut St) -> R) -> Option<R> {
    menu::with_tls(&STATE, f)
}

pub fn is_open() -> bool {
    STATE.with(|c| c.try_borrow().map_or(true, |g| g.is_some()))
}

pub fn open(area: [i32; 4], settings: Settings, scale: f32, dark: bool, text: Arc<Text>, shot: Option<&Frame>, on_event: impl Fn(Ev) + 'static) -> bool {
    close();
    let Some(st) = St::new(area, settings, scale, dark, text, shot, Rc::new(on_event)) else {
        return false;
    };
    STATE.with(|c| *c.borrow_mut() = Some(st));
    let animate = settings::refresh_motion();
    with(|st| st.show_and_fade(animate));
    true
}

pub fn close() {
    drop(menu::take_tls(&STATE));
}

pub fn shortcut() {
    let ev = with(|st| match st.phase {
        Phase::Ready => st.press_record(),
        Phase::Countdown => vec![Ev::Cancel],
        Phase::Recording | Phase::Paused => vec![Ev::Stop],
    });
    emit(ev);
}

fn emit(evs: Option<Vec<Ev>>) {
    let Some(evs) = evs.filter(|e| !e.is_empty()) else {
        return;
    };
    let Some(f) = with(|st| st.on_event.clone()) else {
        return;
    };
    for e in evs {
        f(e);
    }
}

pub fn set_settings(s: Settings) {
    with(|st| {
        if matches!(st.phase, Phase::Ready | Phase::Countdown) && st.settings != s {
            st.settings = s;
            st.refresh_layout();
        }
    });
}

fn set_opt<T>(dst: &mut T, v: Option<T>, ok: impl FnOnce(&T) -> bool) -> bool {
    match v.filter(ok) {
        Some(x) => {
            *dst = x;
            true
        }
        None => false,
    }
}

fn pick(id: String) {
    if with(|st| matches!(st.phase, Phase::Ready | Phase::Countdown)) != Some(true) {
        return;
    }
    if id == "reselect" {
        return emit(Some(vec![Ev::Reselect]));
    }
    let ev = with(|st| {
        let mut s = st.settings;
        let (key, val) = id.split_once(':').unwrap_or((id.as_str(), ""));
        let n = val.parse::<u32>().ok();
        let byte = n.and_then(|n| u8::try_from(n).ok());
        let ok = match key {
            "fmt" => {
                (s.webp, s.mp4) = (n == Some(1), n == Some(2));
                true
            }
            "fps" => set_opt(&mut s.fps, byte, |v| recfmt::FPS.contains(v)),
            "scale" => set_opt(&mut s.scale, byte, |v| recfmt::SCALE.contains(v)),
            "ptr" => set_opt(&mut s.pointer, byte, |v| *v <= 2),
            "delay" => set_opt(&mut s.countdown, byte, |v| recfmt::COUNTDOWN.contains(v)),
            "q" => set_opt(&mut s.quality, byte, |v| *v <= 2),
            "f" if s.uses_filter() => set_opt(&mut s.filter, byte, |v| *v <= 3),
            "max" => set_opt(&mut s.max_secs, n, |v| recfmt::MAX_SECS.contains(v)),
            "dither" if s.uses_dither() => {
                s.dither = !s.dither;
                true
            }
            _ => false,
        };
        if !ok {
            return None;
        }
        st.settings = s;
        st.refresh_layout();
        unsafe {
            let _ = SetForegroundWindow(st.hwnd);
        }
        Some(vec![Ev::Change(s)])
    })
    .flatten();
    emit(ev);
}

fn item(id: impl Into<String>, label: impl Into<String>, on: bool) -> Entry {
    Entry::item(id, label).checked(on)
}

fn indexed(p: &str, labels: &[&str], cur: u8, en: bool) -> Vec<Entry> {
    labels.iter().enumerate().map(|(i, &l)| item(format!("{p}:{i}"), l, cur as usize == i).enabled(en)).collect()
}

fn opt_items<T: Copy + PartialEq + std::fmt::Display>(p: &str, vals: &[T], cur: T, fmt: impl Fn(T) -> String) -> Vec<Entry> {
    vals.iter().map(|&v| item(format!("{p}:{v}"), fmt(v), cur == v)).collect()
}

fn entries_for(chip: Chip, s: &Settings) -> Vec<Entry> {
    let sub = Entry::sub;
    match chip {
        Chip::Format => {
            let names = ["GIF  \u{2014}  plays everywhere", "WebP  \u{2014}  full colour, smaller", "MP4  \u{2014}  video, smooth and small"];
            indexed("fmt", &names, (usize::from(s.webp) + 2 * usize::from(s.mp4)) as u8, true)
        }
        Chip::Fps => opt_items("fps", &recfmt::FPS, s.fps, |f| {
            let got = Settings { fps: f, ..*s }.grab_fps();
            let note = if got == f as u64 { "" } else { "  \u{2014}  the GIF maximum" };
            format!("{got} frames per second{note}")
        }),
        Chip::Size => opt_items("scale", &recfmt::SCALE, s.scale, |v| if v == 100 { "100%  (original size)".into() } else { format!("{v}%") }),
        Chip::Pointer => indexed("ptr", &["Hide the mouse pointer", "Show the mouse pointer", "Show it and highlight clicks"], s.pointer, true),
        Chip::Delay => opt_items("delay", &recfmt::COUNTDOWN, s.countdown, |d| if d == 0 { "Start at once".into() } else { format!("Count down {d} seconds") }),
        Chip::More => {
            let q = ["Fast  \u{2014}  lightest on the CPU", "Balanced", "Best  \u{2014}  needs a fast PC"];
            let max = opt_items("max", &recfmt::MAX_SECS, s.max_secs, |m| if m < 60 { format!("{m} seconds") } else { format!("{} min", m / 60) });
            vec![
                Entry::item("reselect", "Select another region\u{2026}"),
                Entry::Sep,
                sub("Quality", indexed("q", &q, s.quality, true)),
                sub("Noise filter", indexed("f", &["Off", "Low", "Medium", "High"], s.filter, s.uses_filter())),
                item("dither", "Dithering (GIF)", s.dither).enabled(s.uses_dither()),
                sub("Maximum length", max),
            ]
        }
    }
}

fn chip_label(chip: Chip, s: &Settings) -> String {
    match chip {
        Chip::Format => if s.mp4 { "MP4" } else if s.webp { "WebP" } else { "GIF" }.into(),
        Chip::Fps => format!("{} fps", s.grab_fps()),
        Chip::Size => format!("{}%", s.scale),
        Chip::Pointer => ["No pointer", "Pointer", "Clicks"][s.pointer.min(2) as usize].into(),
        Chip::Delay => if s.countdown == 0 { "No delay".into() } else { format!("{} s delay", s.countdown) },
        Chip::More => "\u{2026}".into(),
    }
}

fn chip_labels(chip: Chip) -> Vec<String> {
    let s = Settings::default();
    let lbl = |d| chip_label(chip, &d);
    match chip {
        Chip::Format => (0..3).map(|i| lbl(Settings { webp: i == 1, mp4: i == 2, ..s })).collect(),
        Chip::Fps => [false, true].into_iter().flat_map(|w| recfmt::FPS.iter().map(move |&fps| lbl(Settings { webp: w, fps, ..s }))).collect(),
        Chip::Size => recfmt::SCALE.iter().map(|&scale| lbl(Settings { scale, ..s })).collect(),
        Chip::Pointer => (0..3).map(|pointer| lbl(Settings { pointer, ..s })).collect(),
        Chip::Delay => recfmt::COUNTDOWN.iter().map(|&countdown| lbl(Settings { countdown, ..s })).collect(),
        Chip::More => vec![lbl(s)],
    }
}

fn fmt_time(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn area_work(a: [i32; 4]) -> [i32; 4] {
    menu::work_area(POINT { x: a[0] + a[2] / 2, y: a[1] + a[3] / 2 })
}

fn open_chip(chip: Chip) {
    if let Some((entries, at, down, scale, dark, text)) = with(|st| {
        let i = st.cells.iter().position(|c| c.item == Item::Chip(chip))?;
        let r = st.cells[i].rect;
        let entries = entries_for(chip, &st.settings);
        let gap = (4.0 * st.scale) as i32;
        let below = st.body[1] + st.body[3] + gap;
        let down = below + menu::height(&entries, &st.text, st.scale) <= st.work[3];
        let at = (st.body[0] + r[0] as i32, if down { below } else { st.body[1] - gap });
        Some((entries, at, down, st.scale, st.dark, st.text.clone()))
    })
    .flatten()
    {
        menu::show_with(at, entries, scale, dark, text, pick, if down { Open::Plain } else { Open::Above });
    }
}

impl St {
    fn new(area: [i32; 4], settings: Settings, scale: f32, dark: bool, text: Arc<Text>, shot: Option<&Frame>, on_event: Rc<dyn Fn(Ev)>) -> Option<Self> {
        static ONCE: Once = Once::new();
        let hinst = menu::register_class(&ONCE, w!("SnippingRecBar"), Some(wndproc), Some(IDC_ARROW), false)?;
        let ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let hwnd = unsafe { CreateWindowExW(ex, w!("SnippingRecBar"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None) }.ok()?;
        let work = area_work(area);
        let mut st = St {
            hwnd,
            dib: LayeredDib::default(),
            body: [0; 4],
            backdrop: None,
            area,
            scale,
            dark,
            text,
            settings,
            phase: Phase::Ready,
            cells: Vec::new(),
            hover: None,
            pressed: None,
            body_y: 0,
            centre_x: area[0] + area[2] / 2,
            work,
            started: Instant::now(),
            paused_total: Duration::ZERO,
            paused_since: None,
            countdown_end: Instant::now(),
            shown: -1,
            border: None,
            on_event,
            alpha: 255,
            edit: None,
            drag: None,
        };
        let built = st.build();
        let (bw, bh) = (built.1.ceil() as i32, (BAR_H * scale).round() as i32);
        let (x, y, inside) = place(area, bw, bh, work, scale);
        st.body_y = y;
        st.centre_x = x + bw / 2;
        st.body = [x, y, bw, bh];
        st.cells = built.0;
        let box_r = [x, y, bw, bh];
        st.backdrop = shot.and_then(|f| menu::backdrop_from_frame(f, x, y, bw, bh, scale)).or_else(|| menu::grab_backdrop(x, y, bw, bh, scale)).map(|p| (p, box_r));
        if inside {
            unsafe {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
        }
        record::set_border_hook(border_mouse);
        st.border = Border::editable(area, TEAL);
        st.raise();
        st.resize_dib()?;
        Some(st)
    }

    fn resize_dib(&mut self) -> Option<()> {
        let m = (MARGIN * self.scale).round() as i32;
        self.dib.resize(self.body[2].checked_add(2 * m)?, self.body[3].checked_add(2 * m)?)
    }

    fn build(&self) -> (Vec<Slot>, f32) {
        let s = self.scale;
        let px = TEXT_PX * s;
        let t = &*self.text;
        let (h, y) = (BTN_H * s, (BAR_H - BTN_H) * s / 2.0);
        let mut cells = Vec::new();
        let mut x = PAD * s;
        let add = |cells: &mut Vec<Slot>, x: &mut f32, item: Item, label: String, w: f32| {
            cells.push(Slot { item, rect: [*x, y, w, h], label });
            *x += w + GAP * s;
        };
        let chip_w = |label: &str| t.measure(label, px) + 34.0 * s;
        let button = |cells: &mut Vec<Slot>, x: &mut f32, item, label: &str, padding| {
            add(cells, x, item, label.into(), t.measure(label, px) + padding * s);
        };
        let s_ = &self.settings;
        let sep = |cells: &mut Vec<Slot>, x: &mut f32| {
            *x += 2.0 * s;
            cells.push(Slot { item: Item::Sep, rect: [*x, y + 4.0 * s, 1.0, h - 8.0 * s], label: String::new() });
            *x += 1.0 + (GAP + 2.0) * s;
        };
        match self.phase {
            Phase::Ready => {
                add(&mut cells, &mut x, Item::Grip, String::new(), 16.0 * s);
                button(&mut cells, &mut x, Item::Record, "Record", 52.0);
                let (ow, oh) = self.out_size();
                let size = format!("{ow} \u{d7} {oh}");
                let w = t.measure(&size, px).max(t.measure("0000 \u{d7} 0000", px)) + 24.0 * s;
                add(&mut cells, &mut x, Item::Size, size, w);
                sep(&mut cells, &mut x);
                for c in [Chip::Format, Chip::Fps, Chip::Size, Chip::Pointer, Chip::Delay] {
                    let w = chip_labels(c).iter().map(|l| chip_w(l)).fold(0.0, f32::max);
                    add(&mut cells, &mut x, Item::Chip(c), chip_label(c, s_), w);
                }
                add(&mut cells, &mut x, Item::Chip(Chip::More), "\u{2026}".into(), 36.0 * s);
                sep(&mut cells, &mut x);
                add(&mut cells, &mut x, Item::Cancel, String::new(), BTN_H * s);
            }
            Phase::Countdown => {
                let left = self.countdown_end.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u32;
                let label = format!("Recording starts in {left}");
                let widest = format!("Recording starts in {}", s_.countdown);
                let w = t.measure(&label, px).max(t.measure(&widest, px)) + 14.0 * s;
                add(&mut cells, &mut x, Item::Text, label, w);
                button(&mut cells, &mut x, Item::Record, "Start now", 28.0);
                button(&mut cells, &mut x, Item::Discard, "Cancel", 28.0);
            }
            Phase::Recording | Phase::Paused => {
                add(&mut cells, &mut x, Item::Dot, String::new(), 14.0 * s);
                let label = format!("{} / {}", fmt_time(self.elapsed().as_secs()), fmt_time(s_.max_secs as u64));
                let w = t.measure("00:00 / 00:00", px) + 8.0 * s;
                add(&mut cells, &mut x, Item::Text, label, w);
                sep(&mut cells, &mut x);
                let pause = if self.phase == Phase::Paused { "Resume" } else { "Pause" };
                let w = t.measure("Resume", px) + 44.0 * s;
                add(&mut cells, &mut x, Item::Pause, pause.into(), w);
                button(&mut cells, &mut x, Item::Stop, "Stop", 44.0);
                button(&mut cells, &mut x, Item::Discard, "Discard", 24.0);
            }
        }
        (cells, x - GAP * s + PAD * s)
    }

    fn elapsed(&self) -> Duration {
        let now = self.paused_since.unwrap_or_else(Instant::now);
        let limit = Duration::from_secs(self.settings.max_secs as u64);
        now.saturating_duration_since(self.started).saturating_sub(self.paused_total).min(limit)
    }

    fn full_width(&self) -> i32 {
        self.backdrop.as_ref().map_or(self.body[2], |b| b.1[2])
    }

    fn refresh_layout(&mut self) {
        self.relayout();
        self.render();
    }

    fn relayout(&mut self) {
        let (cells, w) = self.build();
        let bh = self.body[3];
        let bw = (w.ceil() as i32).min(self.full_width()).max(1);
        let x = (self.centre_x - bw / 2).clamp(self.work[0], (self.work[2] - bw).max(self.work[0]));
        if !(self.cells.len() == cells.len() && self.cells.iter().zip(&cells).all(|(x, y)| x.item == y.item)) {
            self.hover = None;
            self.pressed = None;
        }
        self.cells = cells;
        self.body = [x, self.body_y, bw, bh];
        let _ = self.resize_dib();
    }

    fn out_size(&self) -> (u32, u32) {
        self.settings.out_size(self.area[2] as u32, self.area[3] as u32)
    }

    fn crop_backdrop(&self) -> Option<Pixmap> {
        let (full, r) = self.backdrop.as_ref()?;
        let (bw, bh) = (self.body[2], self.body[3]);
        if bw > r[2] || bh > r[3] {
            return None;
        }
        let bx = (self.body[0] - r[0]).clamp(0, r[2] - bw);
        let by = (self.body[1] - r[1]).clamp(0, r[3] - bh);
        let mut out = Pixmap::new(bw as u32, bh as u32)?;
        let (fw, ow) = (full.width() as usize * 4, bw as usize * 4);
        for y in 0..bh as usize {
            let src = (by as usize + y) * fw + bx as usize * 4;
            out.data_mut()[y * ow..(y + 1) * ow].copy_from_slice(&full.data()[src..src + ow]);
        }
        Some(out)
    }

    fn render(&mut self) {
        let Some(pix) = self.draw() else { return };
        if self.dib.blit(&pix) {
            self.present();
        }
    }

    fn show_and_fade(&mut self, animate: bool) {
        self.alpha = if animate { 0 } else { 255 };
        self.render();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        let start = Instant::now();
        let mut frame = None;
        while self.alpha < 255 {
            let t = (start.elapsed().as_secs_f32() * 1000.0 / FADE_MS).clamp(0.0, 1.0);
            let done = t >= 1.0;
            self.alpha = if done { 255 } else { (255.0 * (1.0 - (1.0 - t) * (1.0 - t))) as u8 };
            self.present();
            if !done {
                settings::wait_frame(&mut frame);
            }
        }
    }

    fn present(&self) {
        let m = (MARGIN * self.scale).round() as i32;
        let pos = POINT { x: self.body[0] - m, y: self.body[1] - m };
        let size = SIZE { cx: self.dib.size.0, cy: self.dib.size.1 };
        self.dib.push(self.hwnd, self.alpha, Some((pos, size)));
    }

    fn draw(&self) -> Option<Pixmap> {
        let s = self.scale;
        let m = (MARGIN * s).round();
        let c = menu::pal(self.dark);
        let mut pix = Pixmap::new(self.dib.size.0 as u32, self.dib.size.1 as u32)?;
        let (bw, bh) = (self.body[2] as f32, self.body[3] as f32);
        let backdrop = self.crop_backdrop();
        menu::paint_glass(&mut pix, m, bw, bh, bh / 2.0, s, backdrop.as_ref(), self.dark)?;
        let px = TEXT_PX * s;
        let lh = self.text.line_height(px);
        let stroke = round_stroke(1.8 * s);
        for (i, cell) in self.cells.iter().enumerate() {
            let [rx, ry, rw, rh] = cell.rect;
            let (x, y) = (m + rx, m + ry);
            let hot = self.hover == Some(i) && cell.item.clickable();
            let down = hot && self.pressed == Some(i);
            let (cx, cy) = (x + rw / 2.0, y + rh / 2.0);
            let centered = x + (rw - self.text.measure(&cell.label, px)) / 2.0;
            let pill = |pix: &mut Pixmap, rgb, alpha| fill_round_rect(pix, [x, y, rw, rh], rh / 2.0, &paint(rgb, alpha));
            let [hr, hg, hb, ha] = c.hover;
            let ghost = |pix: &mut Pixmap, always: bool| {
                let a = if down { ha as u32 * 2 } else if hot { ha as u32 } else if always { ha as u32 / 3 } else { 0 };
                if a > 0 {
                    pill(pix, [hr, hg, hb], a.min(255) as u8);
                }
            };
            let solid = |pix: &mut Pixmap, rgb: [u8; 3]| {
                let k = if down { 0.82 } else if hot { 1.08 } else { 1.0 };
                pill(pix, rgb.map(|ch| (f32::from(ch) * k).min(255.0) as u8), 255);
            };
            let label = |pix: &mut Pixmap, text: &str, tx: f32, ink: [u8; 3]| self.text.draw(pix, text, tx, y + (rh - lh) / 2.0, px, ink);
            match cell.item {
                Item::Sep => pix.fill_box([x, y, 1.0, rh], &paint4(c.sep)),
                Item::Text => label(&mut pix, &cell.label, x + 4.0 * s, c.ink),
                Item::Grip => {
                    let p = paint(if hot || self.drag.is_some() { c.ink } else { c.hint }, 255);
                    for dx in [-2.5f32, 2.5] {
                        for dy in [-5.0f32, 0.0, 5.0] {
                            pix.fill_circle(cx + dx * s, cy + dy * s, 1.3 * s, &p);
                        }
                    }
                }
                Item::Size => {
                    ghost(&mut pix, self.edit.is_some());
                    let tx = x + 12.0 * s;
                    if let Some(e) = &self.edit {
                        let text = format!("{} \u{d7} {}", e.w, e.h);
                        label(&mut pix, &text, tx, c.ink);
                        let upto = if e.on_h { text.as_str() } else { e.w.as_str() };
                        let cx = tx + self.text.measure(upto, px) + 1.0 * s;
                        pix.fill_box([cx, y + (rh - lh) / 2.0, 1.5 * s, lh], &paint(TEAL, 255));
                    } else {
                        label(&mut pix, &cell.label, tx, c.ink);
                    }
                }
                Item::Dot => pix.fill_circle(cx, cy, 5.0 * s, &paint(if self.phase == Phase::Paused { AMBER } else { RED }, 255)),
                Item::Record => {
                    solid(&mut pix, RED);
                    let tx = if cell.label == "Record" {
                        pix.fill_circle(centered - 12.0 * s, cy, 4.5 * s, &paint([255; 3], 255));
                        centered + 2.0 * s
                    } else {
                        centered
                    };
                    label(&mut pix, &cell.label, tx, [255; 3]);
                }
                Item::Stop | Item::Pause => {
                    let start = centered + 8.0 * s;
                    let ink = if cell.item == Item::Stop {
                        solid(&mut pix, RED);
                        pix.fill_box([start - 18.0 * s, cy - 4.5 * s, 9.0 * s, 9.0 * s], &paint([255; 3], 255));
                        [255; 3]
                    } else {
                        ghost(&mut pix, true);
                        let ix = start - 14.0 * s;
                        if self.phase == Phase::Paused {
                            let tri = [(ix - 3.0 * s, cy - 5.0 * s), (ix + 5.0 * s, cy), (ix - 3.0 * s, cy + 5.0 * s)];
                            pix.fill_opt(menu::polyline(&tri, true), &paint(c.ink, 255));
                        } else {
                            for dx in [-3.0f32, 3.0] {
                                pix.fill_box([ix + dx * s - 1.4 * s, cy - 5.0 * s, 2.8 * s, 10.0 * s], &paint(c.ink, 255));
                            }
                        }
                        c.ink
                    };
                    label(&mut pix, &cell.label, start - 4.0 * s, ink);
                }
                Item::Discard => {
                    ghost(&mut pix, false);
                    label(&mut pix, &cell.label, centered, c.hint);
                }
                Item::Cancel => {
                    ghost(&mut pix, false);
                    stroke_cross(&mut pix, [cx, cy], 4.2 * s, c.hint, &stroke);
                }
                Item::Chip(chip) => {
                    ghost(&mut pix, true);
                    if chip == Chip::More {
                        for dx in [-6.0f32, 0.0, 6.0] {
                            pix.fill_circle(cx + dx * s, cy, 1.5 * s, &paint(c.ink, 255));
                        }
                    } else {
                        label(&mut pix, &cell.label, x + 12.0 * s, c.ink);
                        let ax = x + rw - 14.0 * s;
                        let pts = [(ax - 3.6 * s, cy - 1.6 * s), (ax, cy + 2.0 * s), (ax + 3.6 * s, cy - 1.6 * s)];
                        pix.stroke_opt(menu::polyline(&pts, false), &paint4(c.arrow), &round_stroke(1.5 * s));
                    }
                }
            }
        }
        Some(pix)
    }

    fn present_phase(&mut self) {
        let (color, interval) = match self.phase {
            Phase::Countdown => (TEAL, Some(100)),
            Phase::Recording => (RED, Some(200)),
            Phase::Paused => (AMBER, None),
            Phase::Ready => return,
        };
        self.border = Border::new(self.area, color);
        if self.phase == Phase::Countdown {
            self.raise();
        }
        self.refresh_layout();
        unsafe {
            if let Some(ms) = interval {
                SetTimer(Some(self.hwnd), 1, ms, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), 1);
            }
        }
    }

    fn press_record(&mut self) -> Vec<Ev> {
        match self.phase {
            Phase::Ready => {
                let mut evs = self.finish_edit();
                if self.drag.is_some() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    evs.extend(self.drop_drag());
                }
                let size = self.out_size();
                if self.settings.mp4 && crate::mp4::too_small(size).is_some() {
                    evs.push(Ev::TooSmall(size.0, size.1));
                } else {
                    menu::dismiss();
                    if self.settings.countdown > 0 {
                        self.phase = Phase::Countdown;
                        self.countdown_end = Instant::now() + Duration::from_secs(self.settings.countdown as u64);
                        self.shown = -1;
                        self.present_phase();
                    } else {
                        evs.extend(self.begin());
                    }
                }
                evs
            }
            Phase::Countdown => self.begin(),
            _ => vec![],
        }
    }

    fn drop_drag(&mut self) -> Vec<Ev> {
        if self.drag.is_none() {
            return vec![];
        }
        self.pressed = None;
        self.end_drag()
    }

    fn lose_capture(&mut self) -> Vec<Ev> {
        if self.drag.is_none() {
            return vec![];
        }
        let evs = self.drop_drag();
        self.render();
        evs
    }

    fn begin(&mut self) -> Vec<Ev> {
        self.phase = Phase::Recording;
        self.started = Instant::now();
        self.paused_total = Duration::ZERO;
        self.paused_since = None;
        self.shown = 0;
        self.present_phase();
        vec![Ev::Begin]
    }

    fn click(&mut self, item: Item) -> Vec<Ev> {
        match item {
            Item::Record => self.press_record(),
            Item::Stop => vec![Ev::Stop],
            Item::Discard if self.phase == Phase::Countdown => vec![Ev::Cancel],
            Item::Discard => vec![Ev::Discard],
            Item::Cancel => vec![Ev::Cancel],
            Item::Pause => {
                let pause = self.phase != Phase::Paused;
                if pause {
                    self.paused_since = Some(Instant::now());
                    self.phase = Phase::Paused;
                } else {
                    self.paused_total += self.paused_since.take().map_or(Duration::ZERO, |t| t.elapsed());
                    self.phase = Phase::Recording;
                }
                self.present_phase();
                vec![Ev::Pause(pause)]
            }
            Item::Size => {
                if self.phase == Phase::Ready && self.edit.is_none() {
                    let (w, h) = self.out_size();
                    self.edit = Some(SizeEdit { w: w.to_string(), h: h.to_string(), on_h: false, fresh: true });
                    self.render();
                }
                vec![]
            }
            Item::Grip | Item::Chip(_) | Item::Text | Item::Dot | Item::Sep => vec![],
        }
    }

    fn typed(&mut self, ch: char) {
        let Some(e) = self.edit.as_mut() else { return };
        if ch.is_ascii_digit() {
            let f = e.input();
            if f.len() < 4 {
                f.push(ch);
            }
        } else if matches!(ch, 'x' | 'X' | '*' | ',' | '\u{d7}') {
            e.on_h = true;
            e.fresh = true;
        } else {
            return;
        }
        self.render();
    }

    fn edit_key(&mut self, k: u16) -> Vec<Ev> {
        let Some(e) = self.edit.as_mut() else {
            return vec![];
        };
        if k == VK_ESCAPE.0 {
            self.edit = None;
        } else if k == VK_RETURN.0 {
            return self.finish_edit();
        } else if k == VK_BACK.0 {
            e.input().pop();
        } else if k == VK_TAB.0 {
            e.on_h = !e.on_h;
            e.fresh = true;
        } else if k == VK_LEFT.0 || k == VK_RIGHT.0 {
            e.on_h = k == VK_RIGHT.0;
            e.fresh = true;
        } else {
            return vec![];
        }
        self.render();
        vec![]
    }

    fn finish_edit(&mut self) -> Vec<Ev> {
        let Some(e) = self.edit.take() else {
            return vec![];
        };
        let parse = |v: &str| v.parse::<u32>().ok().filter(|n| *n > 0);
        let (Some(ow), Some(oh)) = (parse(&e.w), parse(&e.h)) else {
            self.render();
            return vec![];
        };
        let pct = self.settings.scale.max(1) as u32;
        let region = |o: u32| {
            if pct >= 100 { o } else { (o * 100).div_ceil(pct) }
        };
        let (vx, vy, vw, vh) = virtual_screen();
        let w = (region(ow) as i32).clamp(16, vw.clamp(16, 4096));
        let h = (region(oh) as i32).clamp(16, vh.clamp(16, 4096));
        let x = self.area[0].min(vx + vw - w).max(vx);
        let y = self.area[1].min(vy + vh - h).max(vy);
        let area = [x, y, w, h];
        if area == self.area || record::check_area(area).is_err() {
            self.render();
            return vec![];
        }
        self.move_to(area);
        vec![Ev::Area(area)]
    }

    fn raise(&self) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    fn start_drag(&mut self, hit: u8) -> Vec<Ev> {
        let evs = self.finish_edit();
        let p = menu::cursor();
        self.drag = Some(Drag { hit, last: StdCell::new(self.area), cursor: (p.x, p.y), area: self.area, body: self.body });
        evs
    }

    fn dragged_area(&self) -> Option<[i32; 4]> {
        let d = self.drag.as_ref()?;
        let p = menu::cursor();
        let (vx, vy, vw, vh) = virtual_screen();
        let [x, y, w, h] = d.area;
        let (dx, dy) = (p.x - d.cursor.0, p.y - d.cursor.1);
        if d.hit == HIT_MOVE {
            let nx = (x + dx).clamp(vx, (vx + vw - w).max(vx));
            let ny = (y + dy).clamp(vy, (vy + vh - h).max(vy));
            return Some([nx, ny, w, h]);
        }
        let min = 16;
        let (mut x0, mut y0, mut x1, mut y1) = (x, y, x + w, y + h);
        if d.hit & HIT_L != 0 {
            x0 = (x + dx).max(vx).min(x1 - min);
        }
        if d.hit & HIT_R != 0 {
            x1 = (x + w + dx).min(vx + vw).max(x0 + min);
        }
        if d.hit & HIT_T != 0 {
            y0 = (y + dy).max(vy).min(y1 - min);
        }
        if d.hit & HIT_B != 0 {
            y1 = (y + h + dy).min(vy + vh).max(y0 + min);
        }
        let a = [x0, y0, x1 - x0, y1 - y0];
        if record::check_area(a).is_err() {
            return Some(d.last.get());
        }
        d.last.set(a);
        Some(a)
    }

    fn update_drag(&mut self) -> bool {
        let Some(d) = self.drag.as_ref() else {
            return false;
        };
        if let Some(area) = self.dragged_area() {
            if d.hit != HIT_MOVE {
                if area != self.area {
                    if let Some(b) = &self.border {
                        b.set_area(area);
                    }
                    self.place_bar(area, false);
                    self.refresh_layout();
                }
            } else {
                let (dx, dy) = (area[0] - d.area[0], area[1] - d.area[1]);
                let m = (MARGIN * self.scale).round() as i32;
                if let Some(b) = &self.border {
                    b.move_to(area);
                }
                unsafe {
                    let _ = SetWindowPos(self.hwnd, None, d.body[0] - m + dx, d.body[1] - m + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
        }
        true
    }

    fn place_bar(&mut self, area: [i32; 4], reset_width: bool) -> ([i32; 4], bool) {
        self.area = area;
        self.work = area_work(area);
        let (w, h) = (self.full_width(), self.body[3]);
        let (x, y, inside) = place(area, w, h, self.work, self.scale);
        let placement = [x, y, w, h];
        self.body_y = y;
        self.centre_x = x + w / 2;
        self.body = [x, y, if reset_width { w } else { self.body[2] }, h];
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, if inside { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
        }
        (placement, inside)
    }

    fn end_drag(&mut self) -> Vec<Ev> {
        let Some(area) = self.dragged_area() else {
            return vec![];
        };
        if !self.drag.take().is_some_and(|d| d.area != area) {
            return vec![];
        }
        self.move_to(area);
        vec![Ev::Area(area)]
    }

    fn move_to(&mut self, area: [i32; 4]) {
        let preview = place(area, self.full_width(), self.body[3], area_work(area), self.scale);
        if preview.2 {
            self.border = None;
        } else if let Some(b) = &self.border {
            b.set_area(area);
        } else {
            self.border = Border::editable(area, TEAL);
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            let _ = DwmFlush();
        }
        let ([x, y, bw, bh], _) = self.place_bar(area, true);
        self.backdrop = menu::grab_backdrop(x, y, bw, bh, self.scale).map(|p| (p, [x, y, bw, bh]));
        if self.border.is_none() {
            self.border = Border::editable(area, TEAL);
        }
        self.relayout();
        self.raise();
        self.show_and_fade(settings::animations_on());
    }

    fn tick(&mut self) -> Vec<Ev> {
        let shown = match self.phase {
            Phase::Countdown => {
                if Instant::now() >= self.countdown_end {
                    return self.begin();
                }
                self.countdown_end.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as i64
            }
            Phase::Recording => self.elapsed().as_secs() as i64,
            _ => return vec![],
        };
        if shown != self.shown {
            self.shown = shown;
            self.refresh_layout();
        }
        vec![]
    }

    fn cell_at(&self, x: i32, y: i32) -> Option<usize> {
        let m = (MARGIN * self.scale).round();
        let (fx, fy) = (x as f32 - m, y as f32 - m);
        self.cells.iter().position(|c| c.item.clickable() && rect_contains(c.rect, fx, fy))
    }
}

impl Drop for St {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), 1);
        }
        menu::destroy_window(self.hwnd);
    }
}


fn set_cursor(id: PCWSTR) {
    unsafe {
        SetCursor(LoadCursorW(None, id).ok());
    }
}

fn border_mouse(msg: u32, hwnd: HWND) -> bool {
    let p = menu::cursor();
    let at = (p.x, p.y);
    match msg {
        WM_SETCURSOR => with(|st| {
            let hit = st.drag.as_ref().map_or_else(|| if st.phase == Phase::Ready { region_hit(st.area, at) } else { 0 }, |d| d.hit);
            let id = match hit {
                HIT_MOVE => IDC_SIZEALL,
                h if h == HIT_L || h == HIT_R => IDC_SIZEWE,
                h if h == HIT_T || h == HIT_B => IDC_SIZENS,
                h if h == HIT_L | HIT_T || h == HIT_R | HIT_B => IDC_SIZENWSE,
                h if h == HIT_R | HIT_T || h == HIT_L | HIT_B => IDC_SIZENESW,
                _ => return false,
            };
            set_cursor(id);
            true
        })
        .unwrap_or(false),
        WM_LBUTTONDOWN => {
            let evs = with(|st| {
                let hit = (st.phase == Phase::Ready).then(|| region_hit(st.area, at)).filter(|&h| h != 0)?;
                let evs = st.start_drag(hit);
                unsafe {
                    SetCapture(hwnd);
                }
                Some(evs)
            })
            .flatten();
            let handled = evs.is_some();
            emit(evs);
            handled
        }
        WM_MOUSEMOVE => with(St::update_drag).unwrap_or(false),
        WM_LBUTTONUP => {
            if with(|st| st.drag.is_some()) != Some(true) {
                return false;
            }
            unsafe {
                let _ = ReleaseCapture();
            }
            emit(with(|st| {
                let evs = st.end_drag();
                st.hover = None;
                st.render();
                evs
            }));
            true
        }
        WM_CAPTURECHANGED => {
            emit(with(St::lose_capture));
            false
        }
        _ => false,
    }
}

fn place(area: [i32; 4], bw: i32, bh: i32, wa: [i32; 4], s: f32) -> (i32, i32, bool) {
    let x = (area[0] + area[2] / 2 - bw / 2).clamp(wa[0], (wa[2] - bw).max(wa[0]));
    let gap = FRAME_GAP + (SPACE * s) as i32;
    let below = area[1] + area[3] + gap;
    if below + bh <= wa[3] {
        return (x, below, false);
    }
    let above = area[1] - gap - bh;
    if above >= wa[1] {
        return (x, above, false);
    }
    let inside = (area[1] + area[3] - bh - (12.0 * s) as i32).clamp(wa[1], (wa[3] - bh).max(wa[1]));
    (x, inside, true)
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    menu::catch_wndproc(hwnd, msg, wparam, lparam, || handle(hwnd, msg, wparam, lparam))
}

fn handle(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let (x, y) = menu::signed(lparam);
            if with(St::update_drag).unwrap_or(false) {
                return LRESULT(0);
            }
            with(|st| {
                let h = st.cell_at(x, y);
                if h != st.hover {
                    st.hover = h;
                    st.render();
                }
                menu::track_leave(st.hwnd);
            });
        }
        WM_MOUSELEAVE => {
            with(|st| {
                if st.hover.is_some() && st.pressed.is_none() {
                    st.hover = None;
                    st.render();
                }
            });
        }
        WM_LBUTTONDOWN => {
            let (x, y) = menu::signed(lparam);
            emit(with(|st| {
                st.pressed = st.cell_at(x, y);
                st.hover = st.pressed;
                let mut evs = vec![];
                if st.phase == Phase::Ready && st.pressed.is_some_and(|i| st.cells[i].item == Item::Grip) {
                    evs = st.start_drag(HIT_MOVE);
                }
                st.render();
                evs
            }));
            unsafe {
                SetCapture(hwnd);
            }
        }
        WM_CAPTURECHANGED if HWND(lparam.0 as *mut c_void) != hwnd => emit(with(St::lose_capture)),
        WM_LBUTTONUP => {
            unsafe {
                let _ = ReleaseCapture();
            }
            let (x, y) = menu::signed(lparam);
            if let Some(hit) = with(|st| {
                if st.drag.is_some() {
                    let evs = st.drop_drag();
                    st.hover = st.cell_at(x, y);
                    st.render();
                    return Ok(evs);
                }
                let (was, now) = (st.pressed.take(), st.cell_at(x, y));
                st.hover = now;
                st.render();
                Err(now.filter(|_| was == now).map(|i| st.cells[i].item))
            }) {
                match hit {
                    Ok(evs) => emit(Some(evs)),
                    Err(hit) => {
                        if !matches!(hit, Some(Item::Size)) {
                            emit(with(|st| st.finish_edit()));
                        }
                        match hit {
                            Some(Item::Chip(c)) => open_chip(c),
                            Some(item) => emit(with(|st| st.click(item))),
                            None => {}
                        }
                    }
                }
            }
        }
        WM_KEYDOWN => {
            let k = wparam.0 as u16;
            if with(|st| st.edit.is_some()).unwrap_or(false) {
                emit(with(|st| st.edit_key(k)));
            } else if k == VK_ESCAPE.0 {
                emit(with(|st| if st.phase == Phase::Ready || st.phase == Phase::Countdown { vec![Ev::Cancel] } else { vec![] }));
            } else if k == VK_RETURN.0 || k == VK_SPACE.0 {
                emit(with(|st| if st.phase == Phase::Ready { st.press_record() } else { vec![] }));
            }
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                with(|st| st.typed(ch));
            }
        }
        WM_SETCURSOR => {
            if with(|st| st.drag.is_some() || st.hover.is_some_and(|i| st.cells.get(i).is_some_and(|c| c.item == Item::Grip))) == Some(true) {
                set_cursor(IDC_SIZEALL);
                return LRESULT(1);
            }
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        WM_TIMER => emit(with(|st| st.tick())),
        WM_MOUSEACTIVATE => return LRESULT(if with(|st| st.phase == Phase::Ready) == Some(true) { 1 } else { 3 }),
        WM_ERASEBKGND => return LRESULT(1),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
