use crate::par;
use crate::settings::{self, *};
use crate::text::Text;
use crate::toolbar::{frame, rrect};
use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{replace, size_of};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, LocalKey};
use std::time::{Duration, Instant};
use tiny_skia::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::{Dwm::DwmFlush, Gdi::*};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
use windows::core::{PCWSTR, w};

#[derive(Clone)]
pub enum Entry {
    Item { id: String, label: String, hint: String, checked: bool, enabled: bool },
    Sub { label: String, items: Vec<Entry> },
    Sep,
}

impl Entry {
    pub fn item(id: impl Into<String>, label: impl Into<String>) -> Self {
        Entry::Item { id: id.into(), label: label.into(), hint: String::new(), checked: false, enabled: true }
    }

    pub fn sub(label: impl Into<String>, items: Vec<Entry>) -> Self {
        Entry::Sub { label: label.into(), items }
    }

    pub fn hint(mut self, text: impl Into<String>) -> Self {
        if let Entry::Item { hint, .. } = &mut self {
            *hint = text.into();
        }
        self
    }

    pub fn checked(mut self, on: bool) -> Self {
        if let Entry::Item { checked, .. } = &mut self {
            *checked = on;
        }
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        if let Entry::Item { enabled, .. } = &mut self {
            *enabled = on;
        }
        self
    }

    fn selectable(&self) -> bool {
        match self {
            Entry::Item { enabled, .. } => *enabled,
            Entry::Sub { .. } => true,
            Entry::Sep => false,
        }
    }
}

const PAD: f32 = 6.0;
const ITEM_H: f32 = 30.0;
const SEP_H: f32 = 9.0;
const RADIUS: f32 = 12.0;
const MARGIN: f32 = 2.0;
const MIN_W: f32 = 190.0;
const TEXT_PX: f32 = 13.5;
pub(crate) const ANIM_MS: f32 = 460.0;
const STAGGER: f32 = 1.0;
const DROP_PX: f32 = 20.0;
const EASE_DROP: Ease = Ease::Bezier(0.25, 0.46, 0.45, 0.94);
pub(crate) const EASE_FADE: Ease = Ease::Bezier(0.3, 0.0, 0.6, 1.0);
pub(crate) const CLOSE_MS: f32 = 300.0;
const CLOSE_STAGGER: f32 = 0.6;
const CLOSE_RISE_PX: f32 = 10.0;
const EASE_CLOSE: Ease = Ease::Bezier(0.15, 0.2, 0.6, 1.0);
const FOLD_FAIL_LIMIT: u32 = 3;
const OPEN_FRAMES: usize = 0;
const CLOSE_FRAMES: usize = 1;
const WM_FRAME: u32 = WM_APP + 1;
const FRAME_TIMER: usize = 4;
const SUB_TIMER: usize = 2;
const SUB_DELAY_MS: u32 = 200;

pub(crate) struct MenuPal {
    pub(crate) ink: [u8; 3],
    pub(crate) dim: [u8; 3],
    pub(crate) hint: [u8; 3],
    pub(crate) tick: [u8; 3],
    pub(crate) arrow: [u8; 4],
    pub(crate) hover: [u8; 4],
    pub(crate) sep: [u8; 4],
    pub(crate) tint: [[u8; 4]; 2],
    pub(crate) solid: [[u8; 4]; 2],
    pub(crate) sheen: u8,
    pub(crate) edge: [[u8; 4]; 3],
}

pub(crate) fn pal(dark: bool) -> MenuPal {
    if dark {
        MenuPal {
            ink: [236, 240, 248],
            dim: [120, 132, 152],
            hint: [140, 152, 172],
            tick: [44, 178, 132],
            arrow: [255, 255, 255, 200],
            hover: [255, 255, 255, 34],
            sep: [255, 255, 255, 30],
            tint: [[26, 32, 50, 138], [12, 15, 27, 176]],
            solid: [[34, 40, 57, 244], [19, 23, 35, 247]],
            sheen: 30,
            edge: [[255, 255, 255, 90], [255, 255, 255, 34], [255, 255, 255, 48]],
        }
    } else {
        MenuPal {
            ink: [22, 32, 56],
            dim: [128, 140, 160],
            hint: [96, 108, 132],
            tick: [16, 158, 118],
            arrow: [22, 32, 56, 200],
            hover: [20, 32, 64, 26],
            sep: [20, 32, 64, 34],
            tint: [[250, 252, 255, 150], [238, 243, 252, 176]],
            solid: [[250, 252, 255, 246], [238, 243, 252, 248]],
            sheen: 60,
            edge: [[255, 255, 255, 230], [255, 255, 255, 170], [20, 32, 64, 40]],
        }
    }
}

struct Level {
    hwnd: HWND,
    dib: LayeredDib,
    entries: Vec<Entry>,
    rows: Vec<(f32, f32)>,
    body: [i32; 4],
    hover: Option<usize>,
    parent_row: Option<usize>,
    backdrop: Option<Pixmap>,
    born: Instant,
    from_bottom: bool,
    base: Option<Pixmap>,
}

struct State {
    levels: Vec<Level>,
    scale: f32,
    dark: bool,
    text: Arc<Text>,
    on_pick: Rc<dyn Fn(String)>,
    sub_due: Option<(usize, usize)>,
    passive: bool,
    armed: bool,
    origin: POINT,
}

#[derive(PartialEq)]
pub(crate) enum Open {
    Plain,
    Passive,
    Above,
}

struct Closing {
    levels: Vec<Level>,
    born: Instant,
    scale: f32,
}

unsafe impl Send for Closing {}

struct Fade {
    closing: Mutex<Option<Closing>>,
    over: AtomicBool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static CLOSING: RefCell<Option<Arc<Fade>>> = const { RefCell::new(None) };
}

fn tls<T: 'static, R>(key: &'static LocalKey<T>, f: impl FnOnce(&T) -> R) -> Option<R> {
    key.try_with(f).ok()
}

pub(crate) fn with_tls<T: 'static, R>(key: &'static LocalKey<RefCell<Option<T>>>, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    tls(key, |c| c.try_borrow_mut().ok()?.as_mut().map(f)).flatten()
}

pub(crate) fn track_leave(hwnd: HWND) {
    let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
    unsafe {
        let _ = TrackMouseEvent(&mut t);
    }
}

pub(crate) fn take_tls<T: 'static>(key: &'static LocalKey<RefCell<Option<T>>>) -> Option<T> {
    tls(key, |c| c.try_borrow_mut().ok().and_then(|mut g| g.take())).flatten()
}

pub(crate) fn polyline(pts: &[(f32, f32)], close: bool) -> Option<tiny_skia::Path> {
    let (&(x0, y0), rest) = pts.split_first()?;
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y0);
    for &(x, y) in rest {
        pb.line_to(x, y);
    }
    if close {
        pb.close();
    }
    pb.finish()
}

pub(crate) fn catch_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, f: impl FnOnce() -> LRESULT) -> LRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

fn finish_fade_state(fade: &Fade) -> bool {
    par::lock(&fade.closing).take().is_some()
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    with_tls(&STATE, f)
}

pub fn show(at: (i32, i32), entries: Vec<Entry>, scale: f32, dark: bool, text: Arc<Text>, on_pick: impl Fn(String) + 'static) {
    show_with(at, entries, scale, dark, text, on_pick, Open::Plain);
}

pub(crate) fn height(entries: &[Entry], text: &Text, scale: f32) -> i32 {
    layout(entries, text, scale).2 as i32
}

pub(crate) fn show_with(at: (i32, i32), entries: Vec<Entry>, scale: f32, dark: bool, text: Arc<Text>, on_pick: impl Fn(String) + 'static, how: Open) {
    let passive = how == Open::Passive;
    if dismiss() {
        unsafe {
            let _ = DwmFlush();
        }
    }
    settings::refresh_motion();
    STATE.with(|c| {
        *c.borrow_mut() = Some(State { levels: Vec::new(), scale, dark, text, on_pick: Rc::new(on_pick), sub_due: None, passive, armed: false, origin: cursor() });
    });
    if !open_level(entries, at, at.0, None, false, how == Open::Above) {
        dismiss();
        return;
    }
    if let Some(hwnd) = with(|st| st.levels[0].hwnd) {
        unsafe {
            if !passive {
                let _ = SetForegroundWindow(hwnd);
            }
            SetCapture(hwnd);
        }
    }
}

pub fn is_open() -> bool {
    tls(&STATE, |c| c.try_borrow().is_ok_and(|g| g.is_some())).unwrap_or(false)
}

pub fn dismiss() -> bool {
    let fading = end_fade();
    let Some(st) = take_tls(&STATE) else {
        return fading;
    };
    unsafe {
        let _ = ReleaseCapture();
    }
    fading || st.levels.iter().any(|l| !l.hwnd.is_invalid())
}

fn end_fade() -> bool {
    take_tls(&CLOSING).is_some_and(|fade| finish_fade_state(&fade))
}

pub fn finish_fade() -> bool {
    let Some(fade) = take_tls(&CLOSING) else {
        return false;
    };
    let until = Instant::now() + Duration::from_millis(CLOSE_MS as u64 + 200);
    while !fade.over.load(SeqCst) && Instant::now() < until {
        thread::sleep(Duration::from_millis(2));
    }
    finish_fade_state(&fade)
}

pub fn close() {
    let Some(st) = take_tls(&STATE) else { return };
    unsafe {
        let _ = ReleaseCapture();
    }
    let mut levels = st.levels;
    if !settings::animations_on() || !levels.first().is_some_and(|l| !l.hwnd.is_invalid()) {
        return;
    }
    for l in &mut levels {
        l.base = l.dib.snapshot();
    }
    if levels.iter().any(|l| l.base.is_none()) {
        return;
    }
    let _ = end_fade();
    let root = levels[0].hwnd;
    for l in &levels {
        unsafe {
            SetWindowLongPtrW(l.hwnd, GWL_EXSTYLE, GetWindowLongPtrW(l.hwnd, GWL_EXSTYLE) | WS_EX_TRANSPARENT.0 as isize);
        }
    }
    let fade = Arc::new(Fade { closing: Mutex::new(Some(Closing { levels, born: Instant::now(), scale: st.scale })), over: AtomicBool::new(false) });
    let held = fade.clone();
    if tls(&CLOSING, |c| c.try_borrow_mut().map(|mut g| *g = Some(held)).is_ok()) != Some(true) {
        finish_fade_state(&fade);
        return;
    }
    let me = root.0 as isize;
    if thread::Builder::new().name("menu-fold".into()).spawn(move || run_close(&fade, me)).is_err() {
        let _ = end_fade();
    }
}

fn run_close(fade: &Fade, root: isize) {
    struct Over<'a>(&'a Fade, isize);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            let g = par::lock(&self.0.closing);
            self.0.over.store(true, SeqCst);
            if g.is_some() {
                let _ = unsafe { PostMessageW(Some(HWND(self.1 as *mut c_void)), WM_FRAME, WPARAM(CLOSE_FRAMES), LPARAM(0)) };
            }
        }
    }
    let _over = Over(fade, root);
    let mut last = None;
    let mut failed = 0;
    loop {
        let done = {
            let g = par::lock(&fade.closing);
            let Some(cl) = g.as_ref() else { break };
            let t = (cl.born.elapsed().as_secs_f32() * 1000.0 / CLOSE_MS).clamp(0.0, 1.0);
            let mut shown = true;
            for l in &cl.levels {
                if let Some(frame) = l.base.as_ref().and_then(|b| close_frame(b, t, l.from_bottom, cl.scale)) {
                    l.dib.blit(&frame);
                    let place = place_of(l, cl.scale);
                    let mut rc = RECT::default();
                    let there = unsafe { GetWindowRect(l.hwnd, &mut rc) }.is_ok() && rc.left == place.0.x && rc.top == place.0.y && rc.right - rc.left == place.1.cx && rc.bottom - rc.top == place.1.cy;
                    shown &= (there && push(l.hwnd, l.dib.dc, 255, Some(place))) || push(l.hwnd, l.dib.dc, 255, None);
                }
            }
            failed = if shown { 0 } else { failed + 1 };
            t >= 1.0 || failed >= FOLD_FAIL_LIMIT
        };
        if done {
            break;
        }
        settings::wait_frame(&mut last);
    }
}

pub(crate) struct FramePacer {
    hwnd: isize,
    stop: AtomicBool,
    waiting: AtomicBool,
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl FramePacer {
    pub(crate) fn start(name: &str, hwnd: HWND, msg: u32, wparam: usize, limit: Option<Duration>) -> Option<Arc<Self>> {
        let p = Arc::new(Self { hwnd: hwnd.0 as isize, stop: AtomicBool::new(false), waiting: AtomicBool::new(false) });
        let t = p.clone();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let until = limit.map(|d| Instant::now() + d);
                let hwnd = HWND(t.hwnd as *mut c_void);
                let mut last = None;
                while !t.stop.load(SeqCst) && until.is_none_or(|u| Instant::now() < u) {
                    settings::wait_frame(&mut last);
                    if t.stop.load(SeqCst) || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                        return t.stop();
                    }
                    if !t.waiting.swap(true, SeqCst) && unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0)) }.is_err() {
                        t.ack();
                    }
                }
                if !t.stop.load(SeqCst) && unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                    let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0)) };
                }
                t.stop();
            })
            .ok()?;
        Some(p)
    }

    pub(crate) fn ack(&self) {
        self.waiting.store(false, SeqCst);
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, SeqCst);
    }
}

thread_local! {
    static TICKERS: RefCell<Option<Arc<FramePacer>>> = const { RefCell::new(None) };
}

fn start_frames(hwnd: HWND) {
    let me = hwnd.0 as isize;
    let keep = tls(&TICKERS, |c| {
        c.try_borrow().ok().and_then(|g| g.as_ref().filter(|p| p.hwnd == me && !p.stop.load(SeqCst)).cloned())
    })
    .flatten();
    if keep.is_some() {
        return;
    }
    if let Some(pacer) = FramePacer::start("menu-frames", hwnd, WM_FRAME, OPEN_FRAMES, None) {
        let _ = tls(&TICKERS, |c| {
            if let Ok(mut g) = c.try_borrow_mut()
                && let Some(old) = g.replace(pacer)
            {
                old.stop();
            }
        });
    } else {
        unsafe {
            SetTimer(Some(hwnd), FRAME_TIMER, USER_TIMER_MINIMUM, None);
        }
    }
}

fn on_frame(hwnd: HWND, kind: usize) {
    match kind {
        OPEN_FRAMES => {
            let pacer = tls(&TICKERS, |c| c.try_borrow().ok().and_then(|g| g.clone())).flatten();
            let done = step();
            if let Some(p) = &pacer {
                p.ack();
            }
            if done {
                if let Some(old) = tls(&TICKERS, |c| c.try_borrow_mut().ok().and_then(|mut g| g.take())).flatten() {
                    old.stop();
                }
                let _ = unsafe { KillTimer(Some(hwnd), FRAME_TIMER) };
            }
        }
        CLOSE_FRAMES => {
            let fade = tls(&CLOSING, |c| {
                let mut g = c.try_borrow_mut().ok()?;
                let ready = g.as_ref().is_some_and(|f| {
                    f.over.load(SeqCst)
                        && par::lock(&f.closing).as_ref().is_some_and(|cl| cl.levels.first().is_some_and(|l| l.hwnd == hwnd))
                });
                if ready { g.take() } else { None }
            })
            .flatten();
            if let Some(fade) = fade {
                finish_fade_state(&fade);
            }
        }
        _ => {}
    }
}

impl Drop for Level {
    fn drop(&mut self) {
        destroy_window(self.hwnd);
    }
}

fn layout(entries: &[Entry], text: &Text, s: f32) -> (Vec<(f32, f32)>, f32, f32) {
    let px = TEXT_PX * s;
    let mut y = PAD * s;
    let mut rows = Vec::with_capacity(entries.len());
    let (mut label_w, mut hint_w) = (0.0f32, 0.0f32);
    for e in entries {
        let rh = if matches!(e, Entry::Sep) { SEP_H * s } else { ITEM_H * s };
        rows.push((y, rh));
        y += rh;
        match e {
            Entry::Sep => {}
            Entry::Item { label, hint, .. } => {
                label_w = label_w.max(text.measure(label, px));
                hint_w = hint_w.max(text.measure(hint, px));
            }
            Entry::Sub { label, .. } => label_w = label_w.max(text.measure(label, px)),
        }
    }
    let h = y + PAD * s;
    let extra = if hint_w > 0.0 { hint_w + 28.0 * s } else { 0.0 };
    let w = (2.0 * PAD * s + 34.0 * s + label_w + extra + 34.0 * s).max(MIN_W * s);
    (rows, w.ceil(), h.ceil())
}

pub(crate) fn gradient(y0: f32, y1: f32, stops: &[(f32, [u8; 4])]) -> Paint<'static> {
    gradient_paint(Point::from_xy(0.0, y0), Point::from_xy(0.0, y1), stops)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_glass(pix: &mut Pixmap, m: f32, bw: f32, bh: f32, radius: f32, s: f32, backdrop: Option<&Pixmap>, dark: bool) -> Option<()> {
    paint_glass_veiled(pix, m, bw, bh, radius, s, backdrop, dark, 0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_glass_veiled(
    pix: &mut Pixmap, m: f32, bw: f32, bh: f32, radius: f32, s: f32, backdrop: Option<&Pixmap>, dark: bool, veil: u8,
) -> Option<()> {
    let c = pal(dark);
    let body = frame(m, m, bw, bh, radius)?;
    let clear = Paint { blend_mode: BlendMode::Clear, ..Default::default() };
    pix.fill_p(&body, &clear);
    let tint: [(f32, [u8; 4]); 2] = if let Some(bd) = backdrop {
        let pat = Pattern::new(bd.as_ref(), SpreadMode::Pad, FilterQuality::Nearest, 1.0, Transform::from_translate(m, m));
        pix.fill_p(&body, &Paint { shader: pat, anti_alias: true, ..Default::default() });
        if veil > 0 {
            pix.fill_p(&body, &paint([c.solid[1][0], c.solid[1][1], c.solid[1][2]], veil));
        }
        [(0.0, c.tint[0]), (1.0, c.tint[1])]
    } else {
        [(0.0, c.solid[0]), (1.0, c.solid[1])]
    };
    pix.fill_p(&body, &gradient(m, m + bh, &tint));
    let sheen = [(0.0, [255, 255, 255, c.sheen]), (1.0, [255, 255, 255, 0])];
    pix.fill_p(&body, &gradient(m, m + bh * 0.45, &sheen));
    pix.stroke_p(&body, &gradient(m, m + bh, &[(0.0, c.edge[0]), (0.5, c.edge[1]), (1.0, c.edge[2])]), s.max(1.0));
    Some(())
}

fn draw(l: &Level, text: &Text, s: f32, dark: bool) -> Option<Pixmap> {
    let c = pal(dark);
    let m = MARGIN * s;
    let (bw, bh) = (l.body[2] as f32, l.body[3] as f32);
    let mut pix = Pixmap::new(l.dib.size.0 as u32, l.dib.size.1 as u32)?;
    paint_glass(&mut pix, m, bw, bh, RADIUS * s, s, l.backdrop.as_ref(), dark)?;

    let px = TEXT_PX * s;
    let line_h = text.line_height(px);
    let text_x = m + (PAD + 34.0) * s;
    for (i, (e, &(ry, rh))) in l.entries.iter().zip(&l.rows).enumerate() {
        let (y, ty) = (m + ry, m + ry + (rh - line_h) / 2.0);
        if matches!(e, Entry::Sep) {
            let inset = (PAD + 8.0) * s;
            pix.fill_box([m + inset, y + (rh / 2.0).floor(), bw - 2.0 * inset, 1.0], &paint4(c.sep));
            continue;
        }
        if l.hover == Some(i) && e.selectable() {
            let inset = (PAD - 1.0) * s;
            pix.fill_opt(rrect(m + inset, y, bw - 2.0 * inset, rh, 8.0 * s), &paint4(c.hover));
        }
        match e {
            Entry::Item { label, hint, checked, enabled, .. } => {
                text.draw(&mut pix, label, text_x, ty, px, if *enabled { c.ink } else { c.dim });
                if !hint.is_empty() {
                    let hx = m + bw - (PAD + 16.0) * s - text.measure(hint, px);
                    text.draw(&mut pix, hint, hx, ty, px, if *enabled { c.hint } else { c.dim });
                }
                if *checked {
                    let (cx, cy) = (m + (PAD + 17.0) * s, y + rh / 2.0);
                    let pts = [(cx - 4.5 * s, cy + 0.2 * s), (cx - 1.3 * s, cy + 3.6 * s), (cx + 4.8 * s, cy - 3.6 * s)];
                    let col = paint(c.tick, if *enabled { 255 } else { 120 });
                    pix.stroke_opt(polyline(&pts, false), &col, &round_stroke(1.9 * s));
                }
            }
            Entry::Sub { label, .. } => {
                text.draw(&mut pix, label, text_x, ty, px, c.ink);
                let (cx, cy) = (m + bw - (PAD + 17.0) * s, y + rh / 2.0);
                let pts = [(cx - 2.2 * s, cy - 4.2 * s), (cx + 2.2 * s, cy), (cx - 2.2 * s, cy + 4.2 * s)];
                pix.stroke_opt(polyline(&pts, false), &paint4(c.arrow), &round_stroke(1.6 * s));
            }
            Entry::Sep => {}
        }
    }
    Some(pix)
}

fn rgba_to_bgra(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
        *d = [s[2], s[1], s[0], s[3]];
    }
}

fn place_of(l: &Level, scale: f32) -> (POINT, SIZE) {
    let m = (MARGIN * scale).round() as i32;
    (POINT { x: l.body[0] - m, y: l.body[1] - m }, SIZE { cx: l.dib.size.0, cy: l.dib.size.1 })
}

pub(crate) fn compose(base: &Pixmap, t: f32, anchor: (f32, f32), s: f32) -> Option<Pixmap> {
    let e = bezier(EASE_PAGE, t.clamp(0.0, 1.0));
    let scale = 0.94 + 0.06 * e;
    let lift = -6.0 * s * (1.0 - e);
    let opacity = bezier(EASE_OUT, (t * 1.5).clamp(0.0, 1.0));
    let tf = Transform::from_translate(-anchor.0, -anchor.1).post_scale(scale, scale).post_translate(anchor.0, anchor.1 + lift);
    let (w, h) = (base.width(), base.height());
    let mut out = Pixmap::new(w, h)?;
    let paint = tiny_skia::PixmapPaint { opacity, quality: FilterQuality::Bilinear, ..Default::default() };
    let row_len = w as usize * 4;
    let per = (h as usize).div_ceil(par::workers() * 2).max(1);
    par::bands(out.data_mut(), per * row_len, |i, band| {
        if let Some(mut part) = PixmapMut::from_bytes(band, w, (band.len() / row_len) as u32) {
            part.draw_pixmap(0, 0, base.as_ref(), &paint, tf.post_translate(0.0, -((i * per) as f32)), None);
        }
    });
    Some(out)
}

pub(crate) fn unfold(base: &Pixmap, t: f32, anchor: (f32, f32), s: f32) -> Option<Pixmap> {
    let t = t.clamp(0.0, 1.0);
    let drop = DROP_PX * s;
    shift_rows(base, anchor.1 > 0.0, |d| {
        let p = (t * (1.0 + STAGGER) - STAGGER * d).clamp(0.0, 1.0);
        (bezier(EASE_FADE, p), drop * (1.0 - bezier(EASE_DROP, p)))
    })
}

fn shift_rows(base: &Pixmap, from_bottom: bool, row: impl Fn(f32) -> (f32, f32)) -> Option<Pixmap> {
    let (w, h) = (base.width() as usize, base.height() as usize);
    let mut out = Pixmap::new(base.width(), base.height())?;
    let row_len = w * 4;
    let src = base.data();
    for (y, dst) in out.data_mut().chunks_exact_mut(row_len).enumerate() {
        let d = (if from_bottom { h - 1 - y } else { y }) as f32 / h as f32;
        let (alpha, away) = row(d);
        if alpha <= 0.0 {
            continue;
        }
        if away <= 0.0 && alpha >= 1.0 {
            dst.copy_from_slice(&src[y * row_len..(y + 1) * row_len]);
            continue;
        }
        let from = y as f32 + if from_bottom { -away } else { away };
        let r0 = from.floor();
        let f = from - r0;
        let at = |r: i64| -> Option<&[u8]> { (r >= 0 && (r as usize) < h).then(|| &src[r as usize * row_len..(r as usize + 1) * row_len]) };
        let (a, b) = (at(r0 as i64), at(r0 as i64 + 1));
        for (i, px) in dst.iter_mut().enumerate() {
            let va = a.map_or(0.0, |r| r[i] as f32);
            let vb = b.map_or(0.0, |r| r[i] as f32);
            *px = ((va + (vb - va) * f) * alpha) as u8;
        }
    }
    Some(out)
}

pub(crate) fn close_frame(base: &Pixmap, t: f32, from_bottom: bool, s: f32) -> Option<Pixmap> {
    let t = t.clamp(0.0, 1.0);
    let rise = CLOSE_RISE_PX * s;
    shift_rows(base, from_bottom, |d| {
        let c = (t * (1.0 + CLOSE_STAGGER) - CLOSE_STAGGER * (1.0 - d)).clamp(0.0, 1.0);
        (1.0 - bezier(EASE_CLOSE, c), rise * c)
    })
}

fn render_at(i: usize, t0: Option<f32>) {
    let work = with(|st| {
        let scale = st.scale;
        let l = st.levels.get_mut(i)?;
        let pix = draw(l, &st.text, scale, st.dark)?;
        let t = if settings::animations_on() {
            t0.unwrap_or_else(|| l.born.elapsed().as_secs_f32() * 1000.0 / ANIM_MS)
        } else {
            1.0
        };
        if t < 1.0 {
            let frame = unfold(&pix, t, (0.0, f32::from(l.from_bottom)), scale)?;
            l.dib.blit(&frame);
            l.base = Some(pix);
        } else {
            l.dib.blit(&pix);
            l.base = None;
        }
        Some((l.hwnd, l.dib.dc, place_of(l, scale)))
    })
    .flatten();
    if let Some((hwnd, dc, place)) = work {
        push(hwnd, dc, 255, Some(place));
    }
}

fn push(hwnd: HWND, dc: HDC, alpha: u8, place: Option<(POINT, SIZE)>) -> bool {
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
    let (pt, sz) = (place.as_ref().map(|p| &p.0 as *const POINT), place.as_ref().map(|p| &p.1 as *const SIZE));
    let src = POINT { x: 0, y: 0 };
    unsafe { UpdateLayeredWindow(hwnd, None, pt, sz, Some(dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA).is_ok() }
}

pub(crate) struct ScreenDc {
    pub(crate) screen: HDC,
    pub(crate) mem: HDC,
}

impl ScreenDc {
    pub(crate) fn new() -> Result<Self, &'static str> {
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err("GetDC failed");
            }
            let mem = CreateCompatibleDC(Some(screen));
            if mem.is_invalid() {
                ReleaseDC(None, screen);
                return Err("CreateCompatibleDC failed");
            }
            Ok(Self { screen, mem })
        }
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.mem);
            ReleaseDC(None, self.screen);
        }
    }
}

pub(crate) fn grab_backdrop(x: i32, y: i32, w: i32, h: i32, s: f32) -> Option<Pixmap> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let mut data = vec![0u8; w as usize * h as usize * 4];
    let dc = ScreenDc::new().ok()?;
    unsafe {
        let mut ok = false;
        if let Some((bmp, bits)) = make_dib(dc.mem, w, h) {
            let old = SelectObject(dc.mem, HGDIOBJ(bmp.0));
            if BitBlt(dc.mem, 0, 0, w, h, Some(dc.screen), x, y, SRCCOPY | CAPTUREBLT).is_ok() {
                let _ = GdiFlush();
                let n = data.len();
                data.copy_from_slice(std::slice::from_raw_parts(bits as *const u8, n));
                ok = true;
            }
            SelectObject(dc.mem, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        if !ok {
            return None;
        }
    }
    drop(dc);
    glass_from_bgra(data, w, h, s)
}

pub(crate) fn backdrop_from_frame(frame: &crate::capture::Frame, x: i32, y: i32, w: i32, h: i32, s: f32) -> Option<Pixmap> {
    let (fx, fy) = (x - frame.x, y - frame.y);
    if w <= 0 || h <= 0 || fx < 0 || fy < 0 || fx + w > frame.w as i32 || fy + h > frame.h as i32 {
        return None;
    }
    let (src, fw) = (frame.bgra(), frame.w as usize * 4);
    let mut data = vec![0u8; (w * h * 4) as usize];
    for row in 0..h as usize {
        let from = (fy as usize + row) * fw + fx as usize * 4;
        data[row * w as usize * 4..(row + 1) * w as usize * 4].copy_from_slice(&src[from..from + w as usize * 4]);
    }
    glass_from_bgra(data, w, h, s)
}

fn glass_from_bgra(mut data: Vec<u8>, w: i32, h: i32, s: f32) -> Option<Pixmap> {
    par::rows(&mut data, w as usize * 4, |_, row| {
        for px in row.as_chunks_mut::<4>().0 {
            let (b, g, r) = (px[0] as f32, px[1] as f32, px[2] as f32);
            let l = 0.299 * r + 0.587 * g + 0.114 * b;
            let boost = |c: f32| (l + (c - l) * 1.35).clamp(0.0, 255.0) as u8;
            px[0] = boost(r);
            px[1] = boost(g);
            px[2] = boost(b);
            px[3] = 255;
        }
    });
    const F: usize = 3;
    let (wu, hu) = (w as usize, h as usize);
    let (sw, sh) = (wu.div_ceil(F), hu.div_ceil(F));
    let mut small = vec![0u8; sw * sh * 4];
    par::rows(&mut small, sw * 4, |sy, row| {
        for sx in 0..sw {
            let (mut sum, mut n) = ([0u32; 3], 0u32);
            for y in (sy * F)..((sy + 1) * F).min(hu) {
                for x in (sx * F)..((sx + 1) * F).min(wu) {
                    let i = (y * wu + x) * 4;
                    for k in 0..3 {
                        sum[k] += data[i + k] as u32;
                    }
                    n += 1;
                }
            }
            for k in 0..3 {
                row[sx * 4 + k] = (sum[k] / n.max(1)) as u8;
            }
            row[sx * 4 + 3] = 255;
        }
    });
    par::blur_rgba(&mut small, sw, sh, ((6.0 * s / F as f32).round() as usize).max(1));
    let small = Pixmap::from_vec(small, IntSize::from_wh(sw as u32, sh as u32)?)?;
    let mut out = Pixmap::from_vec(data, IntSize::from_wh(w as u32, h as u32)?)?;
    let tr = Transform::from_scale(w as f32 / sw as f32, h as f32 / sh as f32);
    let pat = Pattern::new(small.as_ref(), SpreadMode::Pad, FilterQuality::Bilinear, 1.0, tr);
    if let Some(r) = Rect::from_xywh(0.0, 0.0, w as f32, h as f32) {
        let p = Paint { shader: pat, blend_mode: BlendMode::Source, ..Default::default() };
        out.fill_rect(r, &p, Transform::identity(), None);
    }
    Some(out)
}

pub(crate) fn register_class(once: &Once, name: PCWSTR, proc: WNDPROC, cursor: Option<PCWSTR>, with_icon: bool) -> Option<HINSTANCE> {
    let hinst = unsafe { GetModuleHandleW(None) }.ok().map(|h| HINSTANCE(h.0))?;
    once.call_once(|| unsafe {
        let icon = if with_icon { LoadIconW(Some(hinst), PCWSTR(ptr::without_provenance(crate::icon_id().into()))).unwrap_or_default() } else { Default::default() };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: proc,
            hInstance: hinst,
            hIcon: icon,
            hIconSm: icon,
            hCursor: cursor.and_then(|c| LoadCursorW(None, c).ok()).unwrap_or_default(),
            lpszClassName: name,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
    Some(hinst)
}

pub(crate) struct LayeredDib {
    dc: HDC,
    bmp: HBITMAP,
    bits: *mut c_void,
    pub(crate) size: (i32, i32),
}

impl Default for LayeredDib {
    fn default() -> Self {
        Self { dc: HDC::default(), bmp: HBITMAP::default(), bits: ptr::null_mut(), size: (0, 0) }
    }
}

impl Drop for LayeredDib {
    fn drop(&mut self) {
        self.clear();
    }
}

impl LayeredDib {
    fn clear(&mut self) {
        unsafe {
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
                self.dc = HDC::default();
            }
            if !self.bmp.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bmp.0));
                self.bmp = HBITMAP::default();
            }
        }
        self.bits = ptr::null_mut();
        self.size = (0, 0);
    }

    pub(crate) fn new(w: i32, h: i32) -> Option<Self> {
        let mut d = Self::default();
        d.resize(w, h)?;
        Some(d)
    }

    pub(crate) fn resize(&mut self, w: i32, h: i32) -> Option<()> {
        if w <= 0 || h <= 0 {
            return None;
        }
        if self.size == (w, h) && !self.bits.is_null() {
            return Some(());
        }
        self.clear();
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let Some((bmp, bits)) = make_dib(dc, w, h) else {
                let _ = DeleteDC(dc);
                return None;
            };
            if SelectObject(dc, HGDIOBJ(bmp.0)).is_invalid() {
                let _ = DeleteDC(dc);
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                return None;
            }
            (self.dc, self.bmp, self.bits, self.size) = (dc, bmp, bits, (w, h));
        }
        Some(())
    }

    fn byte_len(&self) -> Option<usize> {
        (!self.bits.is_null() && self.size.0 > 0 && self.size.1 > 0).then(|| self.size.0 as usize * self.size.1 as usize * 4)
    }

    pub(crate) fn blit(&self, pix: &Pixmap) -> bool {
        let Some(n) = self.byte_len().map(|n| n.min(pix.data().len())) else {
            return false;
        };
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits as *mut u8, n) };
        rgba_to_bgra(dst, &pix.data()[..n]);
        true
    }

    pub(crate) fn snapshot(&self) -> Option<Pixmap> {
        let n = self.byte_len()?;
        let src = unsafe { std::slice::from_raw_parts(self.bits as *const u8, n) };
        let mut data = vec![0u8; n];
        rgba_to_bgra(&mut data, src);
        Pixmap::from_vec(data, IntSize::from_wh(self.size.0 as u32, self.size.1 as u32)?)
    }

    pub(crate) fn push(&self, hwnd: HWND, alpha: u8, place: Option<(POINT, SIZE)>) -> bool {
        !self.bits.is_null() && push(hwnd, self.dc, alpha, place)
    }

    pub(crate) fn present(&self, hwnd: HWND, pix: &Pixmap, alpha: u8, place: Option<(POINT, SIZE)>) -> bool {
        self.blit(pix) && self.push(hwnd, alpha, place)
    }
}

pub(crate) fn make_layered_window(
    ex: WINDOW_EX_STYLE, class: PCWSTR, title: PCWSTR, p: [i32; 4], hinst: HINSTANCE, w: i32, h: i32,
) -> Option<(HWND, LayeredDib)> {
    let hwnd = unsafe { CreateWindowExW(ex, class, title, WS_POPUP, p[0], p[1], p[2], p[3], None, None, Some(hinst), None) }.ok()?;
    let mut dib = LayeredDib::default();
    if dib.resize(w, h).is_none() {
        destroy_window(hwnd);
        return None;
    }
    Some((hwnd, dib))
}

pub(crate) fn destroy_window(hwnd: HWND) {
    if !hwnd.is_invalid() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

pub(crate) fn work_area(p: POINT) -> [i32; 4] {
    monitor_work(unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) })
}

pub(crate) fn monitor_work(mon: HMONITOR) -> [i32; 4] {
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        [mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom]
    } else {
        [0, 0, 1920, 1080]
    }
}

pub(crate) fn make_dib(dc: HDC, w: i32, h: i32) -> Option<(HBITMAP, *mut c_void)> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
        ..Default::default()
    };
    let mut bits = ptr::null_mut();
    let bmp = unsafe { CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        return None;
    }
    Some((bmp, bits))
}

pub(crate) fn signed(lp: LPARAM) -> (i32, i32) {
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}

fn open_level(entries: Vec<Entry>, at: (i32, i32), x_left: i32, parent_row: Option<usize>, select_first: bool, above: bool) -> bool {
    let Some((text, s, passive)) = with(|st| (st.text.clone(), st.scale, st.passive)) else {
        return false;
    };
    let (rows, bw, bh) = layout(&entries, &text, s);
    let (bw, bh) = (bw as i32, bh as i32);
    let root = parent_row.is_none();
    let wa = work_area(POINT { x: at.0, y: at.1 });
    let x = if at.0 + bw > wa[2] { x_left - bw } else { at.0 }.clamp(wa[0], (wa[2] - bw).max(wa[0]));
    let up = root && (above || at.1 + bh > wa[3]);
    let y = if up { at.1 - bh } else { at.1 }.min(wa[3] - bh).max(wa[1]);
    let m = (MARGIN * s).round() as i32;
    let (ww, wh) = (bw + 2 * m, bh + 2 * m);

    static ONCE: Once = Once::new();
    let Some(hinst) = register_class(&ONCE, w!("SnippingMenu"), Some(wndproc), Some(IDC_ARROW), false) else {
        return false;
    };
    let (ex_activation, show_cmd) = if root && !passive { (Default::default(), SW_SHOW) } else { (WS_EX_NOACTIVATE, SW_SHOWNOACTIVATE) };
    let ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | ex_activation;
    let Some((hwnd, dib)) = make_layered_window(ex, w!("SnippingMenu"), w!(""), [0; 4], hinst, ww, wh) else {
        return false;
    };
    let first_hover = select_first.then(|| entries.iter().position(Entry::selectable)).flatten();
    let level = Level {
        hwnd,
        dib,
        entries,
        rows,
        body: [x, y, bw, bh],
        hover: first_hover,
        parent_row,
        backdrop: grab_backdrop(x, y, bw, bh, s),
        born: Instant::now(),
        from_bottom: up,
        base: None,
    };
    let Some(idx) = with(|st| {
        st.levels.push(level);
        st.levels.len() - 1
    }) else {
        return false;
    };
    render_at(idx, Some(0.0));
    unsafe {
        let _ = ShowWindow(hwnd, show_cmd);
    }
    if let Some(first) = with(|st| {
        let l = st.levels.get_mut(idx)?;
        l.born = Instant::now();
        l.base.as_ref()?;
        Some(st.levels[0].hwnd)
    })
    .flatten()
    {
        start_frames(first);
    }
    true
}

fn open_sub(li: usize, row: usize, select_first: bool) {
    let Some((items, body, ry, s)) = with(|st| {
        let l = st.levels.get(li)?;
        let Entry::Sub { items, .. } = l.entries.get(row)? else {
            return None;
        };
        Some((items.clone(), l.body, l.rows[row].0, st.scale))
    })
    .flatten() else {
        return;
    };
    arm_sub(None);
    close_from(li + 1);
    let at = (body[0] + body[2] - (4.0 * s) as i32, body[1] + ry as i32 - (PAD * s) as i32);
    open_level(items, at, body[0] + (4.0 * s) as i32, Some(row), select_first, false);
}

fn wanted_sub(st: &State, p: POINT) -> Option<(usize, usize)> {
    let (li, Some(row)) = hit(st, p)? else {
        return None;
    };
    let open = st.levels.get(li + 1).is_some_and(|c| c.parent_row == Some(row));
    (matches!(st.levels[li].entries[row], Entry::Sub { .. }) && !open).then_some((li, row))
}

fn arm_sub(want: Option<(usize, usize)>) {
    let Some((first, was)) = with(|st| (st.levels.first().map(|l| l.hwnd), replace(&mut st.sub_due, want))) else {
        return;
    };
    let Some(first) = first.filter(|_| was != want) else {
        return;
    };
    unsafe {
        if want.is_some() {
            SetTimer(Some(first), SUB_TIMER, SUB_DELAY_MS, None);
        } else {
            let _ = KillTimer(Some(first), SUB_TIMER);
        }
    }
}

fn close_from(from: usize) {
    let gone = with(|st| if st.levels.len() > from { st.levels.split_off(from) } else { Vec::new() }).unwrap_or_default();
    drop(gone);
}

fn hit(st: &State, p: POINT) -> Option<(usize, Option<usize>)> {
    for (li, l) in st.levels.iter().enumerate().rev() {
        let [x, y, w, h] = l.body;
        if p.x >= x && p.x < x + w && p.y >= y && p.y < y + h {
            let ry = (p.y - y) as f32;
            let row = l.rows.iter().position(|&(top, rh)| ry >= top && ry < top + rh);
            return Some((li, row));
        }
    }
    None
}

pub(crate) fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

fn pick(id: String) {
    let cb = with(|st| st.on_pick.clone());
    close();
    if let Some(cb) = cb {
        cb(id);
    }
}

pub fn key(vk: u16) {
    enum Do {
        Pick(String),
        Render(usize),
        Open(usize, usize),
        CloseLast,
        Dismiss,
    }
    let what = with(|st| {
        let last = st.levels.len().checked_sub(1)?;
        let l = &mut st.levels[last];
        let n = l.entries.len();
        let step = |from: Option<usize>, dir: i32| -> Option<usize> {
            let mut i = from.map_or(if dir > 0 { n as i32 - 1 } else { 0 }, |v| v as i32);
            for _ in 0..n {
                i = (i + dir).rem_euclid(n as i32);
                if l.entries[i as usize].selectable() {
                    return Some(i as usize);
                }
            }
            None
        };
        match vk {
            v if v == VK_ESCAPE.0 => Some(if last > 0 { Do::CloseLast } else { Do::Dismiss }),
            v if v == VK_DOWN.0 || v == VK_UP.0 => {
                if let Some(next) = step(l.hover, if v == VK_DOWN.0 { 1 } else { -1 }) {
                    l.hover = Some(next);
                }
                Some(Do::Render(last))
            }
            v if v == VK_LEFT.0 && last > 0 => Some(Do::CloseLast),
            v if v == VK_RIGHT.0 => l.hover.filter(|&r| matches!(l.entries[r], Entry::Sub { .. })).map(|r| Do::Open(last, r)),
            v if v == VK_RETURN.0 || v == VK_SPACE.0 => match l.hover.map(|r| (r, &l.entries[r])) {
                Some((_, Entry::Item { id, enabled: true, .. })) => Some(Do::Pick(id.clone())),
                Some((r, Entry::Sub { .. })) => Some(Do::Open(last, r)),
                _ => None,
            },
            _ => None,
        }
    })
    .flatten();
    match what {
        Some(Do::Pick(id)) => pick(id),
        Some(Do::Render(i)) => render_at(i, None),
        Some(Do::Open(li, r)) => open_sub(li, r, true),
        Some(Do::CloseLast) => close_from(with(|st| st.levels.len()).unwrap_or(1).saturating_sub(1)),
        Some(Do::Dismiss) => close(),
        None => {}
    }
}

fn step() -> bool {
    let (updates, done) = with(|st| {
        let scale = st.scale;
        let mut done = true;
        let mut ups = Vec::new();
        for l in &mut st.levels {
            let Some(base) = l.base.as_ref() else {
                continue;
            };
            let t = (l.born.elapsed().as_secs_f32() * 1000.0 / ANIM_MS).clamp(0.0, 1.0);
            let finished = t >= 1.0;
            if finished {
                l.dib.blit(base);
                l.base = None;
            } else {
                if let Some(frame) = unfold(base, t, (0.0, f32::from(l.from_bottom)), scale) {
                    l.dib.blit(&frame);
                }
                done = false;
            }
            ups.push((l.hwnd, l.dib.dc, place_of(l, scale)));
        }
        (ups, done)
    })
    .unwrap_or((Vec::new(), true));
    for (h, dc, place) in updates {
        push(h, dc, 255, Some(place));
    }
    done
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    catch_wndproc(hwnd, msg, wparam, lparam, || handle(hwnd, msg, wparam, lparam))
}

fn handle(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let p = cursor();
            if let Some((li, changed, has_child, want)) = with(|st| {
                let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) };
                st.armed |= (p.x - st.origin.x).abs() > cx || (p.y - st.origin.y).abs() > cy;
                let (li, row) = hit(st, p)?;
                let l = &mut st.levels[li];
                let row = row.filter(|&r| l.entries[r].selectable());
                let changed = replace(&mut l.hover, row) != row;
                let has_child = st.levels.get(li + 1).is_some_and(|c| c.parent_row == row);
                Some((li, changed, has_child, wanted_sub(st, p)))
            })
            .flatten()
            {
                if !has_child {
                    close_from(li + 1);
                }
                if changed {
                    render_at(li, None);
                }
                arm_sub(want);
            }
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let p = cursor();
            if with(|st| {
                let inside = hit(st, p).is_some();
                st.armed |= inside && msg == WM_LBUTTONDOWN;
                inside
            }) == Some(false)
            {
                close();
            }
        }
        WM_LBUTTONUP => {
            let p = cursor();
            if let Some(id) = with(|st| {
                let (li, Some(row)) = st.armed.then(|| hit(st, p)).flatten()? else {
                    return None;
                };
                match &st.levels[li].entries[row] {
                    Entry::Item { id, enabled: true, .. } => Some(id.clone()),
                    _ => None,
                }
            })
            .flatten()
            {
                pick(id);
            }
        }
        WM_KEYDOWN => key(wparam.0 as u16),
        WM_FRAME if wparam.0 <= CLOSE_FRAMES => on_frame(hwnd, wparam.0),
        WM_TIMER if wparam.0 == FRAME_TIMER => on_frame(hwnd, OPEN_FRAMES),
        WM_TIMER if wparam.0 == SUB_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), SUB_TIMER);
            }
            let p = cursor();
            if let Some((li, row)) = with(|st| {
                st.sub_due = None;
                wanted_sub(st, p)
            })
            .flatten()
            {
                open_sub(li, row, false);
            }
        }
        WM_ACTIVATE if wparam.0 & 0xFFFF == 0 => close(),
        WM_CAPTURECHANGED if HWND(lparam.0 as *mut c_void) != hwnd => {
            if with(|st| st.levels.first().is_some_and(|l| l.hwnd == hwnd)) == Some(true) {
                close();
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
