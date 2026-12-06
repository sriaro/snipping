use crate::config::{Action, QUALITY_STEPS, SHELL_MODERN, SHELL_OFF};
use crate::recfmt::{COUNTDOWN, FPS, MAX_SECS, SCALE};
use crate::text::{Text, needs_shaping, normalize_display};
use crate::theme::{Pal, ThemeMode};
use crate::toolbar::{rrect, rrect4};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{borrow::Cow, cell::Cell, ffi::c_void, num::NonZeroU32};
use tiny_skia::*;
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::Foundation::{COLORREF, HWND, POINT};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::windows::WindowAttributesExtWindows;
use winit::window::{CursorIcon, Window, WindowId};

const W: f32 = 420.0;
const MAX_ROWS: usize = 10;
const H: f32 = CARD_Y + MAX_ROWS as f32 * ROW_H + 48.0;
pub(crate) const TITLE_H: f32 = 40.0;
const TABS_Y: f32 = 46.0;
const TAB_H: f32 = 26.0;
const TAB_STEP: f32 = 78.0;
const TAB_W: f32 = 74.0;
const CARD_X: f32 = 16.0;
const CARD_W: f32 = W - 2.0 * CARD_X;
const CARD_Y: f32 = 84.0;
const ROW_H: f32 = 46.0;
const CARD_PAD: f32 = 16.0;
const TABS: [&str; 5] = ["General", "Output", "Recording", "Privacy", "Hotkeys"];
pub(crate) const HOTKEYS_TAB: usize = TABS.len() - 1;
const RESTORE_ROW: (&str, &str) = ("Restore defaults", "Return this page to its original values");
const QUALITY_LABEL_W: f32 = 80.0;
const QUALITY_W: f32 = 206.0;

const PAGE_ROWS: [&[Hit]; 4] = [
    &[Hit::Autostart, Hit::Seg(0, 0), Hit::ConfigDir, Hit::Nested, Hit::Seg(2, 0)],
    &[Hit::FileName, Hit::AutoSave, Hit::Seg(1, 0), Hit::Quality, Hit::Lossless, Hit::RememberColors],
    &[Hit::Seg(3, 0), Hit::Seg(4, 0), Hit::Seg(5, 0), Hit::Seg(6, 0), Hit::Seg(7, 0), Hit::RecDither, Hit::Seg(8, 0), Hit::Seg(9, 0), Hit::Seg(10, 0)],
    &[Hit::PrivDesktop, Hit::PrivTaskbar, Hit::PrivApps, Hit::Seg(11, 0)],
];

fn row_count(tab: usize) -> usize {
    PAGE_ROWS.get(tab).map_or(Action::ALL.len(), |rows| rows.len()) + 1
}

fn row_hits(tab: usize) -> impl Iterator<Item = Hit> {
    (0..row_count(tab)).map(move |row| {
        match PAGE_ROWS.get(tab) {
            Some(rows) => rows.get(row).copied(),
            None => Action::ALL.get(row).copied().map(Hit::Hotkey),
        }
        .unwrap_or(Hit::RestoreDefaults)
    })
}

const SEG_GROUPS: usize = 12;

const SEG_SPEC: [(&[&str], f32); SEG_GROUPS] = [
    (&["System", "Dark", "Light"], 50.0),
    (&["PNG", "JPG", "WebP"], 40.0),
    (&["Off", "Modern", "Classic"], 66.0),
    (&["GIF", "WebP", "MP4"], 56.0),
    (&["10", "15", "20", "30", "60"], 40.0),
    (&["100%", "75%", "50%", "25%"], 48.0),
    (&["Fast", "Balanced", "Best"], 62.0),
    (&["Off", "Low", "Medium", "High"], 50.0),
    (&["Hide", "Show", "Clicks"], 56.0),
    (&["30 s", "1 min", "5 min", "10 min"], 50.0),
    (&["Off", "3 s", "5 s", "10 s"], 50.0),
    (&["Black", "Grey", "White", "Teal"], 50.0),
];

pub(crate) fn rec_inert(hit: Hit, r: &crate::recfmt::Settings) -> bool {
    match hit {
        Hit::Seg(7, _) => r.mp4,
        Hit::RecDither => r.mp4 || r.webp,
        _ => false,
    }
}

fn page_inert(tab: usize, hit: Hit, v: &View) -> bool {
    match tab {
        2 => rec_inert(hit, &v.rec),
        3 => matches!(hit, Hit::Seg(11, _)) && !v.privacy.active(),
        _ => false,
    }
}

pub(crate) const EASE_PAGE: Ease = Ease::Spring(1.0);
pub(crate) const EASE_PILL: Ease = Ease::Spring(0.85);
pub(crate) const EASE_SPRING: Ease = Ease::Spring(0.7);
pub(crate) const EASE_OUT: Ease = Ease::Bezier(0.0, 0.0, 0.58, 1.0);
pub(crate) const PAGE_FADE_MS: f32 = 260.0;
pub(crate) const PAGE_RISE_MS: f32 = 420.0;
pub(crate) const PAGE_RISE_PX: f32 = 13.0;
pub(crate) const PILL_MS: f32 = 420.0;
pub(crate) const KNOB_MS: f32 = 480.0;
pub(crate) const HOVER_MS: f32 = 140.0;
pub(crate) const DESC_MS: f32 = 260.0;
const SETTLE_MS: f32 = 760.0;
const FOLLOW_MS: f32 = 220.0;
const MSG_MS: f32 = 360.0;
const MSG_RISE: f32 = 6.0;
const MSG_HOLD_MS: f32 = 3200.0;
const MSG_HOLD_ERR_MS: f32 = 6500.0;
const MSG_OUT_MS: f32 = 320.0;
const MSG_SWAP_MS: f32 = 160.0;
const MQ_SPEED: f32 = 34.0;
const MQ_HOLD: f32 = 1.0;

#[derive(Clone, Copy, PartialEq)]
pub enum Hit {
    Close,
    Tab(usize),
    Hotkey(Action),
    Autostart,
    AutoSave,
    RecDither,
    Nested,
    RememberColors,
    ChooseFolder,
    FileName,
    Seg(u8, usize),
    Quality,
    Lossless,
    ConfigDir,
    ConfigReset,
    SaveDirReset,
    ToolsReset,
    PrivDesktop,
    PrivTaskbar,
    PrivApps,
    RestoreDefaults,
}

#[derive(Clone, PartialEq)]
pub struct View {
    pub hotkeys: [String; crate::config::ACTION_COUNT],
    pub autostart: bool,
    pub auto_save: bool,
    pub nested: bool,
    pub shell_menu: u8,
    pub remember_colors: bool,
    pub tools_remembered: bool,
    pub save_dir: String,
    pub file_name: String,
    pub file_preview: String,
    pub theme: ThemeMode,
    pub format: usize,
    pub compression: usize,
    pub comp_enabled: bool,
    pub lossless: bool,
    pub lossless_enabled: bool,
    pub output_desc: [String; 3],
    pub config_dir: String,
    pub config_custom: bool,
    pub save_dir_custom: bool,
    pub dark: bool,
    pub rec: crate::recfmt::Settings,
    pub privacy: crate::privacy::Settings,
    pub privacy_desc: String,
}

#[derive(Clone, Copy)]
pub(crate) enum Ease {
    Spring(f32),
    Bezier(f32, f32, f32, f32),
}

static MOTION_OFF: AtomicBool = AtomicBool::new(false);

pub(crate) fn refresh_motion() -> bool {
    let mut on = BOOL(1);
    let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut BOOL as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) }.is_ok();
    let off = ok && !on.as_bool();
    MOTION_OFF.store(off, Ordering::Relaxed);
    !off
}

pub(crate) fn animations_on() -> bool {
    !MOTION_OFF.load(Ordering::Relaxed)
}

pub(crate) struct DescFx<K> {
    seen: Vec<(K, String)>,
    fades: Vec<(K, String, Instant)>,
}

impl<K: Copy + PartialEq> DescFx<K> {
    pub(crate) fn new() -> Self {
        Self { seen: Vec::new(), fades: Vec::new() }
    }

    fn progress(t0: Instant, now: Instant) -> f32 {
        now.saturating_duration_since(t0).as_secs_f32() * 1000.0 / DESC_MS
    }

    pub(crate) fn update(&mut self, rows: &[(K, &str, bool)], now: Instant, reset: bool) {
        self.fades.retain(|f| Self::progress(f.2, now) < 1.0);
        if reset || !animations_on() {
            self.fades.clear();
            self.seen = rows.iter().map(|r| (r.0, r.1.to_string())).collect();
            return;
        }
        for (k, text, may) in rows {
            let Some(e) = self.seen.iter_mut().find(|e| e.0 == *k) else {
                self.seen.push((*k, text.to_string()));
                continue;
            };
            if e.1 == *text {
                continue;
            }
            let left = std::mem::replace(&mut e.1, text.to_string());
            let from = match self.fades.iter().position(|f| f.0 == *k) {
                Some(i) => {
                    let f = self.fades.remove(i);
                    if Self::progress(f.2, now) < 0.5 { f.1 } else { left }
                }
                None => left,
            };
            if *may && !from.is_empty() && !text.is_empty() && from != *text {
                self.fades.push((*k, from, now));
            }
        }
        self.seen.retain(|e| rows.iter().any(|r| r.0 == e.0));
        self.fades.retain(|f| rows.iter().any(|r| r.0 == f.0));
    }

    pub(crate) fn fading(&self, k: K, now: Instant) -> Option<(&str, f32)> {
        let f = self.fades.iter().find(|f| f.0 == k)?;
        let p = Self::progress(f.2, now);
        (p < 1.0).then_some((f.1.as_str(), p))
    }

    pub(crate) fn active(&self, now: Instant) -> bool {
        self.fades.iter().any(|f| Self::progress(f.2, now) < 1.0)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fade_text(t: &Text, pix: &mut Pixmap, from: &str, to: &str, p: f32, x: f32, y: f32, px: f32, room: f32, color: [u8; 3], scale: f32) {
    let pad = (3.0 * scale).ceil();
    let (left, top) = (x.floor() as i32, y.floor() as i32 - pad as i32);
    let r = [left, top, left + room.ceil().max(1.0) as i32 + 2, top + (px * 1.9 + pad * 2.0).ceil().max(1.0) as i32];
    let smooth = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        v * v * (3.0 - 2.0 * v)
    };
    let (gone, come) = (smooth(p / 0.7), smooth((p - 0.15) / 0.85));
    for (text, (alpha, drift)) in [(from, (1.0 - gone, 0.0)), (to, (come, 2.0 * (1.0 - come)))] {
        if alpha <= 0.0 || text.is_empty() {
            continue;
        }
        let Some(mut layer) = Pixmap::new((r[2] - r[0]) as u32, (r[3] - r[1]) as u32) else {
            return;
        };
        t.draw(&mut layer, text, x - x.floor(), y - y.floor() + pad + drift * scale, px, color);
        pix.draw_layer(r[0], r[1], &layer, alpha.min(1.0));
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Tween {
    from: f32,
    to: f32,
    t0: Instant,
    vel: f32,
}

impl Tween {
    pub(crate) fn at(v: f32) -> Self {
        Self { from: v, to: v, t0: Instant::now(), vel: 0.0 }
    }

    pub(crate) fn value(&self, now: Instant, ms: f32, ease: Ease) -> f32 {
        if !animations_on() {
            return self.to;
        }
        self.at_progress(self.progress(now, ms), ms, ease)
    }

    pub(crate) fn done(&self, now: Instant, ms: f32) -> bool {
        !animations_on() || (self.from == self.to && self.vel == 0.0) || now.saturating_duration_since(self.t0).as_secs_f32() * 1000.0 >= ms
    }

    pub(crate) fn retarget(&mut self, to: f32, now: Instant, ms: f32, ease: Ease) {
        let t = self.progress(now, ms);
        let cur = self.value(now, ms, ease);
        let dt = t.min(1.0 / ms);
        self.vel = if !animations_on() || t >= 1.0 {
            0.0
        } else if dt > 0.0 {
            (cur - self.at_progress(t - dt, ms, ease)) / (dt * ms)
        } else {
            self.vel
        };
        self.from = cur;
        self.to = to;
        self.t0 = now;
    }

    pub(crate) fn target_differs(&self, target: f32) -> bool {
        (self.to - target).abs() > f32::EPSILON
    }

    pub(crate) fn step(&mut self, target: f32, ms: f32, ease: Ease, now: Instant) -> (f32, bool) {
        if self.target_differs(target) {
            self.retarget(target, now, ms, ease);
        }
        (self.value(now, ms, ease), !self.done(now, ms))
    }

    pub(crate) fn restart_from(&mut self, from: f32, now: Instant, ms: f32, ease: Ease) {
        let target = self.to;
        *self = Self::at(from);
        self.retarget(target, now, ms, ease);
    }

    fn drive(&mut self, ready: bool, to: f32, now: Instant, ms: f32, ease: Ease) {
        if !ready {
            *self = Self::at(to);
        } else if self.to != to {
            self.retarget(to, now, ms, ease);
        }
    }

    fn progress(&self, now: Instant, ms: f32) -> f32 {
        (now.saturating_duration_since(self.t0).as_secs_f32() * 1000.0 / ms).clamp(0.0, 1.0)
    }

    fn at_progress(&self, t: f32, ms: f32, ease: Ease) -> f32 {
        let carried = match ease {
            Ease::Spring(zeta) => self.vel * ms * spring(zeta, t, true),
            Ease::Bezier(..) => 0.0,
        };
        self.from + (self.to - self.from) * bezier(ease, t) + carried
    }
}

fn spring(zeta: f32, t: f32, kick: bool) -> f32 {
    const K: f32 = 8.0;
    if t <= 0.0 || t >= 1.0 {
        return if kick { 0.0 } else { t.clamp(0.0, 1.0) };
    }
    if zeta >= 0.999 {
        let a = K * t;
        return if kick { t * (-a).exp() } else { 1.0 - (1.0 + a) * (-a).exp() };
    }
    let wd = K / zeta * (1.0 - zeta * zeta).sqrt();
    let env = (-K * t).exp();
    if kick {
        env * (wd * t).sin() / wd
    } else {
        1.0 - env * ((wd * t).cos() + K / wd * (wd * t).sin())
    }
}

pub(crate) fn bezier(ease: Ease, t: f32) -> f32 {
    let (x1, y1, x2, y2) = match ease {
        Ease::Spring(zeta) => return spring(zeta, t, false),
        Ease::Bezier(x1, y1, x2, y2) => (x1, y1, x2, y2),
    };
    if t <= 0.0 || t >= 1.0 {
        return t.clamp(0.0, 1.0);
    }
    let axis = |a: f32, b: f32, s: f32| 3.0 * a * s * (1.0 - s) * (1.0 - s) + 3.0 * b * s * s * (1.0 - s) + s * s * s;
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if axis(x1, x2, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    axis(y1, y2, (lo + hi) / 2.0)
}

const PRESS_MS: f32 = 90.0;
const RELEASE_MS: f32 = 460.0;
const EASE_RELEASE: Ease = Ease::Spring(0.55);
const PRESS_HOLD_MS: f32 = 100.0;
const PRESS_MAX_MS: f32 = 1500.0;

fn press_phase(target: f32) -> (f32, Ease) {
    if target > 0.5 { (PRESS_MS, EASE_OUT) } else { (RELEASE_MS, EASE_RELEASE) }
}

fn step_tweens<K: Copy + PartialEq>(items: &mut Vec<(K, Tween, f32)>, want: Option<K>, now: Instant, phase: impl Fn(f32) -> (f32, Ease)) -> bool {
    if let Some(k) = want.filter(|k| !items.iter().any(|e| e.0 == *k)) {
        items.push((k, Tween::at(0.0), 0.0));
    }
    let mut moving = false;
    items.retain_mut(|e| {
        let target = if want == Some(e.0) { 1.0 } else { 0.0 };
        if (e.2 - target).abs() > f32::EPSILON {
            let (ms, ease) = phase(target);
            e.1.retarget(target, now, ms, ease);
            e.2 = target;
        }
        let done = e.1.done(now, phase(e.2).0);
        moving |= !done;
        !(done && target == 0.0)
    });
    moving
}

fn tween_value<K: PartialEq>(items: &[(K, Tween, f32)], key: &K, now: Instant, phase: impl Fn(f32) -> (f32, Ease)) -> f32 {
    items.iter().find(|e| e.0 == *key).map_or(0.0, |e| {
        let (ms, ease) = phase(e.2);
        e.1.value(now, ms, ease)
    })
}

pub(crate) struct Presses<K> {
    fx: Vec<(K, Tween, f32)>,
    down: Option<(K, Instant, Option<Instant>)>,
}

impl<K: Copy + PartialEq> Presses<K> {
    pub(crate) fn new() -> Self {
        Self { fx: Vec::new(), down: None }
    }

    pub(crate) fn press(&mut self, k: K, now: Instant) {
        self.down = Some((k, now, None));
    }

    pub(crate) fn clear(&mut self) {
        self.fx.clear();
        self.down = None;
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&K) -> bool) {
        self.fx.retain(|e| keep(&e.0));
        if self.down.is_some_and(|(k, _, _)| !keep(&k)) {
            self.down = None;
        }
    }

    pub(crate) fn release(&mut self, now: Instant) {
        if let Some((_, _, up)) = self.down.as_mut()
            && up.is_none()
        {
            *up = Some(now);
        }
    }

    fn shown(&self, now: Instant, keep: Option<K>) -> Option<K> {
        let (k, t0, up) = self.down?;
        let held_ms = now.saturating_duration_since(t0).as_secs_f32() * 1000.0;
        let on = if up.is_some() { held_ms < PRESS_HOLD_MS } else { keep == Some(k) || held_ms < PRESS_MAX_MS };
        on.then_some(k)
    }

    pub(crate) fn step(&mut self, now: Instant, keep: Option<K>) -> bool {
        let want = self.shown(now, keep);
        if want.is_none() {
            self.down = None;
        }
        step_tweens(&mut self.fx, want, now, press_phase) || self.down.is_some_and(|(_, _, up)| up.is_some())
    }

    pub(crate) fn value(&self, k: &K, now: Instant) -> f32 {
        tween_value(&self.fx, k, now, press_phase)
    }
}

pub(crate) fn pressed_rect(r: [f32; 4], p: f32) -> [f32; 4] {
    let inset = (r[2].min(r[3]) * 0.07 * p).clamp(-r[3] * 0.03, r[3] * 0.1);
    [r[0] + inset, r[1] + inset, (r[2] - 2.0 * inset).max(1.0), (r[3] - 2.0 * inset).max(1.0)]
}

pub(crate) fn press_wash(pix: &mut Pixmap, r: [f32; 4], radius: f32, p: f32, dark: bool) {
    let a = (36.0 * p.clamp(0.0, 1.0)) as u8;
    if a == 0 {
        return;
    }
    let Some(path) = rrect(r[0], r[1], r[2], r[3], radius) else {
        return;
    };
    let c = if dark { paint([255, 255, 255], a) } else { paint([10, 24, 64], a) };
    pix.fill_p(&path, &c);
}

struct Knob {
    pos: Tween,
    ms: f32,
    ease: Ease,
    held: bool,
}

impl Knob {
    fn at(v: f32) -> Self {
        Self { pos: Tween::at(v), ms: SETTLE_MS, ease: EASE_PAGE, held: false }
    }

    fn frame(&mut self, now: Instant, ready: bool, rest: f32, pointer: Option<f32>) {
        let next = if let Some(p) = pointer {
            let (n, d) = (p.round(), p - p.round());
            let x = (2.0 * d.abs()).min(1.0);
            let pull = 1.0 - x * x * (3.0 - 2.0 * x);
            Some((n + d * (1.0 - pull * pull), FOLLOW_MS, true))
        } else if !ready {
            *self = Self::at(rest);
            None
        } else {
            Some((rest, SETTLE_MS, false))
        };
        if let Some((to, ms, held)) = next {
            if self.held != held || self.pos.to != to {
                self.pos.retarget(to, now, self.ms, self.ease);
                (self.ms, self.ease) = (ms, EASE_PAGE);
            }
            self.held = held;
        }
    }
}

impl SettingsWindow {
    pub fn say(&mut self, text: &str, is_error: bool) {
        self.message = Some((text.to_string(), is_error));
        self.msg_seen = None;
        self.window.request_redraw();
    }

    pub fn message_fades_at(&mut self) -> Option<Instant> {
        let (_, is_err) = self.message.as_ref()?;
        if self.listening.is_some() || self.editing_name {
            return None;
        }
        let (_, t0) = self.msg_seen.as_ref()?;
        let at = msg_fade_start(*t0, *is_err, self.hint_end);
        let now = Instant::now();
        if now >= at && self.fade_woken != Some(at) {
            self.fade_woken = Some(at);
            self.window.request_redraw();
        }
        (at > now).then_some(at)
    }

    pub fn marquee_wake(&mut self) -> Option<Instant> {
        PanelBase::wake_slot(&self.base.window, &mut self.mq_next)
    }
}

fn msg_fade_start(t0: Instant, is_err: bool, hint_end: Option<Instant>) -> Instant {
    let hold_ms = if is_err { MSG_HOLD_ERR_MS } else { MSG_HOLD_MS };
    let held = t0 + Duration::from_secs_f32(hold_ms / 1000.0);
    hint_end.map_or(held, |end| held.max(end))
}

pub(crate) struct HoverFades<K>(Vec<(K, Tween, f32)>);

impl<K: Copy + PartialEq> HoverFades<K> {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn update(&mut self, hover: Option<K>, now: Instant) -> bool {
        step_tweens(&mut self.0, hover, now, |_| (HOVER_MS, EASE_OUT))
    }

    pub(crate) fn value(&self, key: &K, now: Instant) -> f32 {
        tween_value(&self.0, key, now, |_| (HOVER_MS, EASE_OUT))
    }
}

#[derive(Clone)]
struct Line {
    msg: String,
    is_err: bool,
    opacity: f32,
    y: f32,
}

pub(crate) fn cover(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

pub(crate) fn panel_rows((width, height): (u32, u32), r: [i32; 4]) -> impl Iterator<Item = std::ops::Range<usize>> + Clone {
    let [x0, y0, x1, y1] = r.map(|edge| edge.max(0) as usize);
    let w = width as usize;
    let x1 = x1.min(w);
    let end = if x0 < x1 { y1.min(height as usize) } else { y0 };
    (y0..end).map(move |y| y * w + x0..y * w + x1)
}

pub(crate) fn restore(dst: &mut Pixmap, src: &Pixmap, r: [i32; 4]) {
    let rows = panel_rows((dst.width(), dst.height()), r);
    let from = src.data().as_chunks::<4>().0;
    let to = dst.data_mut().as_chunks_mut::<4>().0;
    for row in rows {
        to[row.clone()].copy_from_slice(&from[row]);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommonEv {
    None,
    Close,
    Handled,
    Redraw,
    Dragged,
}

pub struct PanelBase {
    pub window: Arc<Window>,
    pub(crate) surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    pub(crate) acrylic: bool,
    pub(crate) pal: Pal,
    pub(crate) semibold: Option<Arc<Text>>,
    pub(crate) bg: Option<Pixmap>,
    pub(crate) canvas: Option<Pixmap>,
    pub(crate) frames: FrameClock,
    pub(crate) opening: Option<Opening>,
    pub(crate) icon: Option<(u32, Pixmap)>,
    pub cursor: (f32, f32),
    pub mods: ModifiersState,
}

impl PanelBase {
    pub(crate) fn new(el: &ActiveEventLoop, w: f32, h: f32, dark: bool) -> Result<Self> {
        let window = Arc::new(
            el.create_window(
                crate::app_window_attributes()
                    .with_title("Snipping")
                    .with_inner_size(LogicalSize::new(w as f64, h as f64))
                    .with_resizable(false)
                    .with_decorations(false)
                    .with_undecorated_shadow(true)
                    .with_maximized(false)
                    .with_visible(false),
            )?,
        );
        crate::set_window_class_icon(&window);
        set_dwm_attr(&window, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND);
        set_dwm_attr(&window, DWMWA_USE_IMMERSIVE_DARK_MODE, &BOOL::from(dark));
        let m = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let acrylic = crate::hwnd_of(&window).is_some_and(|hwnd| {
            set_dwm_attr(&window, DWMWA_SYSTEMBACKDROP_TYPE, &DWMSBT_TRANSIENTWINDOW) && unsafe { DwmExtendFrameIntoClientArea(hwnd, &m) }.is_ok()
        });
        let mut cursor = POINT::default();
        let have_cursor = unsafe { GetCursorPos(&mut cursor) }.is_ok();
        let under_cursor = el.available_monitors().find(|m| {
            let (p, s) = (m.position(), m.size());
            have_cursor && cursor.x >= p.x && cursor.x < p.x + s.width as i32 && cursor.y >= p.y && cursor.y < p.y + s.height as i32
        });
        if let Some(mon) = under_cursor.or_else(|| el.primary_monitor()) {
            let (p, s, sz) = (mon.position(), mon.size(), window.outer_size());
            window.set_outer_position(winit::dpi::PhysicalPosition::new(p.x + (s.width as i32 - sz.width as i32) / 2, p.y + (s.height as i32 - sz.height as i32) / 2));
        }
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Self {
            window,
            surface,
            acrylic,
            pal: Pal::new(dark),
            semibold: Text::load_semibold(),
            bg: None,
            canvas: None,
            frames: FrameClock::default(),
            opening: None,
            icon: None,
            cursor: (0.0, 0.0),
            mods: ModifiersState::empty(),
        })
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    pub fn show(&self) {
        self.window.set_visible(true);
        if let Some(hwnd) = crate::hwnd_of(&self.window) {
            unsafe {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
                let new = style & !(WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0);
                if new != style {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, new as isize);
                    let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
                }
            }
        }
    }

    pub(crate) fn scale(&self) -> f32 {
        self.window.scale_factor() as f32
    }

    pub(crate) fn scale_rect(&self, r: [f32; 4]) -> [f32; 4] {
        let s = self.scale();
        [r[0] * s, r[1] * s, r[2] * s, r[3] * s]
    }

    pub(crate) fn in_title_bar(&self, y: f32, over_close: bool) -> bool {
        y < TITLE_H * self.scale() && !over_close
    }

    pub(crate) fn common_event(&mut self, ev: &WindowEvent, hover_close: bool) -> (bool, CommonEv) {
        use WindowEvent::*;
        let interrupt = self.opening.is_some()
            && match ev {
                MouseInput { state: ElementState::Pressed, .. } | MouseWheel { .. } | DroppedFile(_) => true,
                KeyboardInput { event, is_synthetic: false, .. } => {
                    event.state == ElementState::Pressed
                        && !matches!(event.logical_key, Key::Named(NamedKey::Alt | NamedKey::AltGraph | NamedKey::Control | NamedKey::Shift | NamedKey::Super | NamedKey::Meta))
                }
                _ => false,
            };
        if interrupt {
            self.finish_opening();
        }
        let kind = match ev {
            CloseRequested => CommonEv::Close,
            RedrawRequested if !self.frames.allow() => CommonEv::Handled,
            RedrawRequested | Resized(_) => CommonEv::Redraw,
            ModifiersChanged(m) => { self.mods = m.state(); CommonEv::Handled }
            MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } if self.in_title_bar(self.cursor.1, hover_close) => {
                let _ = self.window.drag_window();
                CommonEv::Dragged
            }
            _ => CommonEv::None,
        };
        (interrupt, kind)
    }

    pub(crate) fn set_pointer(&self, any: bool, text: bool) {
        self.window.set_cursor(if text {
            CursorIcon::Text
        } else if any {
            CursorIcon::Pointer
        } else {
            CursorIcon::Default
        });
    }

    pub(crate) fn paint_chrome(&self, pix: &mut Pixmap, title: &str, (w, hv, pr): (f32, f32, f32), text: Option<&Text>) {
        pix.data_mut().copy_from_slice(self.bg.as_ref().unwrap().data());
        let s = self.scale();
        if let Some((_, icon)) = &self.icon {
            pix.draw_layer((14.0 * s).round() as i32, ((TITLE_H - 16.0) / 2.0 * s).round() as i32, icon, 1.0);
        }
        if let Some(t) = self.semibold.as_deref().or(text) {
            t.draw(pix, title, 38.0 * s, (TITLE_H / 2.0 - 8.5) * s, 12.5 * s, self.pal.dim);
        }
        let r = [(w - 40.0) * s, 6.0 * s, 28.0 * s, 28.0 * s];
        let (cx, cy, glow) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0, hv + 0.8 * pr.clamp(0.0, 1.0));
        if glow > 0.0 {
            let [lr, lg, lb, la] = self.pal.lift;
            let a = (la as f32 * glow).min(255.0) as u8;
            pix.fill_circle(cx, cy, r[2] / 2.0 * (1.0 - 0.1 * pr), &paint([lr, lg, lb], a));
        }
        let c = mix(self.pal.dim, self.pal.text, hv.max(pr.clamp(0.0, 1.0)));
        stroke_cross(pix, [cx, cy], 4.5 * s * (1.0 - 0.15 * pr), c, &cap_stroke(1.4 * s));
    }

    pub(crate) fn prepare_paint(&mut self, dark: bool, (w, h): (u32, u32)) {
        if self.pal.dark != dark {
            self.pal = Pal::new(dark);
            self.bg = None;
            set_dwm_attr(&self.window, DWMWA_USE_IMMERSIVE_DARK_MODE, &BOOL::from(dark));
        }
        crate::theme::set_ui_dark(self.pal.dark);
        if self.bg.as_ref().is_none_or(|p| p.width() != w || p.height() != h) {
            self.bg = render_background(w, h, self.acrylic, &self.pal);
        }
        let icon_px = (16.0 * self.scale()).round() as u32;
        if self.icon.as_ref().is_none_or(|(px, _)| *px != icon_px) {
            self.icon = Some((icon_px, crate::icon::render(icon_px)));
        }
    }

    pub(crate) fn blit(&mut self, pix: &Pixmap) -> bool {
        let (Some(w), Some(h)) = (NonZeroU32::new(pix.width()), NonZeroU32::new(pix.height())) else {
            return false;
        };
        if self.surface.resize(w, h).is_ok()
            && let Ok(mut buf) = self.surface.buffer_mut()
        {
            for (dst, &[r, g, b, a]) in buf.iter_mut().zip(pix.data().as_chunks::<4>().0) {
                *dst = u32::from_be_bytes([a, r, g, b]);
            }
            return buf.present().is_ok();
        }
        false
    }

    pub(crate) fn begin_opening(&mut self) {
        self.finish_opening();
        self.opening = Opening::begin(self.window.clone(), |t| self.present_phase(t, false));
    }

    pub(crate) fn finish_opening(&mut self) {
        self.opening = None;
    }

    pub(crate) fn draw_opening(&mut self) -> bool {
        let Some(opening) = self.opening.take() else {
            return false;
        };
        let size = self.window.inner_size();
        if self.canvas.as_ref().is_none_or(|p| p.width() != size.width || p.height() != size.height) {
            return false;
        }
        if opening.step(|t| self.present_phase(t, false)) {
            self.opening = Some(opening);
        }
        true
    }

    pub(crate) fn close_animated(&mut self) {
        self.finish_opening();
        refresh_motion();
        let window = self.window.clone();
        let Some(hwnd) = crate::hwnd_of(&window) else { return };
        set_ex_layered(hwnd, true);
        set_layered_alpha(hwnd, 255);
        let mut frame = None;
        let t0 = Instant::now();
        loop {
            let k = if animations_on() { (t0.elapsed().as_secs_f32() * 1000.0 / WINDOW_CLOSE_MS).min(1.0) } else { 1.0 };
            set_layered_alpha(hwnd, ((1.0 - bezier(EASE_CLOSE, k.clamp(0.0, 1.0))) * 255.0).round() as u8);
            if k >= 1.0 {
                break;
            }
            self.present_phase(k, true);
            wait_frame(&mut frame);
        }
        cloak(&window, true);
    }

    fn present_phase(&mut self, t: f32, close: bool) {
        let Some(pix) = self.canvas.take() else {
            return;
        };
        let s = self.scale();
        if close {
            if t > 0.0 {
                let (w, h) = (pix.width() as usize, pix.height() as usize);
                let rise = ((CLOSE_RISE_PX * s * bezier(EASE_CLOSE, t.clamp(0.0, 1.0))).round() as usize).min(h);
                if let Some(mut out) = Pixmap::new(pix.width(), pix.height()) {
                    let row = w * 4;
                    out.data_mut()[..(h - rise) * row].copy_from_slice(&pix.data()[rise * row..]);
                    if let Some(back) = self.bg.as_ref().filter(|b| b.width() == pix.width() && b.height() == pix.height()) {
                        out.data_mut()[(h - rise) * row..].copy_from_slice(&back.data()[(h - rise) * row..]);
                    }
                    self.blit(&out);
                }
            }
        } else {
            let frame = (t < 1.0).then(|| crate::menu::unfold(&pix, t, (0.0, 0.0), s)).flatten();
            self.blit(frame.as_ref().unwrap_or(&pix));
        }
        self.canvas = Some(pix);
    }

    pub(crate) fn wake_slot(window: &Window, slot: &mut Option<Instant>) -> Option<Instant> {
        let at = (*slot)?;
        if at > Instant::now() {
            return Some(at);
        }
        *slot = None;
        window.request_redraw();
        None
    }

    pub fn frame_wake(&mut self) -> Option<Instant> {
        Self::wake_slot(&self.window, &mut self.frames.due)
    }

    pub fn frame_revive(&mut self) {
        if self.frames.due.take().is_some() {
            self.window.request_redraw();
        }
    }
}

pub struct SettingsWindow {
    pub(crate) base: PanelBase,
    pub tab: usize,
    pub hover: Option<Hit>,
    pub listening: Option<Action>,
    pub editing_name: bool,
    pub draft: String,
    pub message: Option<(String, bool)>,
    msg_seen: Option<(String, Instant)>,
    msg_shown: Option<Line>,
    msg_leaving: Vec<(Line, Instant)>,
    msg_out_from: Option<Instant>,
    hint_end: Option<Instant>,
    fade_woken: Option<Instant>,
    choose_enabled: bool,
    layers: Option<(Pixmap, Pixmap)>,
    pill: Tween,
    pages: [(Tween, Tween); TABS.len()],
    knobs: [Tween; 8],
    knobs_ready: bool,
    hover_fx: HoverFades<Hit>,
    segs: [Tween; SEG_GROUPS],
    quality: Knob,
    quality_on: Tween,
    quality_step: usize,
    pub drag_quality: bool,
    mq_row: Option<usize>,
    mq_t0: Instant,
    mq_gap: Cell<Option<f32>>,
    mq_next: Option<Instant>,
    seg_w: [f32; SEG_GROUPS],
    mq_cur: Cell<Option<(usize, f32, f32)>>,
    mq_ret: Option<(usize, usize, f32, f32, Instant)>,
    desc_fx: DescFx<usize>,
    desc_tab: Option<usize>,
    desc_scale: f32,
    desc_view: Option<View>,
}

impl std::ops::Deref for SettingsWindow {
    type Target = PanelBase;
    fn deref(&self) -> &PanelBase {
        &self.base
    }
}

impl std::ops::DerefMut for SettingsWindow {
    fn deref_mut(&mut self) -> &mut PanelBase {
        &mut self.base
    }
}

pub(crate) fn set_dwm_attr<T>(window: &Window, attr: DWMWINDOWATTRIBUTE, value: &T) -> bool {
    let Some(hwnd) = crate::hwnd_of(window) else { return false };
    unsafe { DwmSetWindowAttribute(hwnd, attr, value as *const T as *const c_void, size_of::<T>() as u32) }.is_ok()
}

pub(crate) fn cloak(window: &Window, on: bool) {
    set_dwm_attr(window, DWMWA_CLOAK, &BOOL::from(on));
}

const NO_WAIT: Duration = Duration::from_millis(1);
const STAND_IN_FRAME: Duration = Duration::from_millis(8);

pub(crate) fn wait_frame(last: &mut Option<Instant>) {
    let ok = unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_ok();
    if !(ok && last.map(|t| t.elapsed()).is_none_or(|d| d >= NO_WAIT)) {
        std::thread::sleep(STAND_IN_FRAME);
    }
    *last = Some(Instant::now());
}

const MIN_FRAME: Duration = Duration::from_millis(8);

#[derive(Default)]
pub(crate) struct FrameClock {
    began: Option<Instant>,
    due: Option<Instant>,
}

impl FrameClock {
    pub(crate) fn allow(&mut self) -> bool {
        let now = Instant::now();
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let modal = unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut info) }.is_ok()
            && info.flags.0 & (GUI_INMOVESIZE.0 | GUI_INMENUMODE.0 | GUI_SYSTEMMENUMODE.0 | GUI_POPUPMENUMODE.0) != 0;
        match self.began {
            Some(began) if now < began + MIN_FRAME && !modal => {
                self.due = Some(began + MIN_FRAME);
                false
            }
            _ => {
                self.began = Some(now);
                self.due = None;
                true
            }
        }
    }
}

const GLASS_IN: f32 = 0.35;

fn set_ex_layered(hwnd: HWND, enable: bool) -> bool {
    let flag = WS_EX_LAYERED.0 as isize;
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, if enable { ex | flag } else { ex & !flag });
    }
    ex & flag != 0
}

fn set_layered_alpha(hwnd: HWND, alpha: u8) {
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
    }
}

pub(crate) struct Opening {
    window: Arc<Window>,
    began: Instant,
    was_layered: bool,
}

impl Opening {
    pub(crate) fn begin(window: Arc<Window>, mut paint: impl FnMut(f32)) -> Option<Self> {
        refresh_motion();
        let Some(hwnd) = animations_on().then(|| crate::hwnd_of(&window)).flatten() else {
            paint(1.0);
            cloak(&window, false);
            window.request_redraw();
            return None;
        };
        let was_layered = set_ex_layered(hwnd, true);
        set_layered_alpha(hwnd, 0);
        paint(0.0);
        cloak(&window, false);
        window.request_redraw();
        Some(Self { window, began: Instant::now(), was_layered })
    }

    pub(crate) fn step(&self, mut paint: impl FnMut(f32)) -> bool {
        let k = if animations_on() { (self.began.elapsed().as_secs_f32() * 1000.0 / crate::menu::ANIM_MS).min(1.0) } else { 1.0 };
        paint(k);
        if let Some(hwnd) = crate::hwnd_of(&self.window) {
            set_layered_alpha(hwnd, (bezier(crate::menu::EASE_FADE, (k / GLASS_IN).min(1.0)) * 255.0).round() as u8);
        }
        if k < 1.0 {
            self.window.request_redraw();
        }
        k < 1.0
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(hwnd) = crate::hwnd_of(&self.window) {
            set_layered_alpha(hwnd, 255);
            if !self.was_layered {
                set_ex_layered(hwnd, false);
            }
        }
        self.window.request_redraw();
    }
}

pub(crate) const WINDOW_CLOSE_MS: f32 = 320.0;

const CLOSE_RISE_PX: f32 = 10.0;

const EASE_CLOSE: Ease = Ease::Bezier(0.25, 0.15, 0.75, 0.85);

pub(crate) fn prepare_pin_window(window: &Window) {
    set_dwm_attr(window, DWMWA_TRANSITIONS_FORCEDISABLED, &1i32);
    set_dwm_attr(window, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND);
}

pub(crate) use crate::icon::paint;

pub(crate) fn paint4(c: [u8; 4]) -> Paint<'static> {
    paint([c[0], c[1], c[2]], c[3])
}

pub(crate) fn round_stroke(width: f32) -> Stroke {
    Stroke { width, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Default::default() }
}

pub(crate) fn ensure_pixmap(slot: &mut Option<Pixmap>, w: u32, h: u32) -> bool {
    if slot.as_ref().is_some_and(|p| p.width() == w && p.height() == h) {
        return false;
    }
    *slot = Pixmap::new(w, h);
    true
}

pub(crate) fn cap_stroke(width: f32) -> Stroke {
    Stroke { width, line_cap: tiny_skia::LineCap::Round, ..Default::default() }
}

pub(crate) trait PixExt {
    fn fill_p(&mut self, path: &tiny_skia::Path, p: &Paint<'_>);
    fn fill_opt(&mut self, path: Option<tiny_skia::Path>, p: &Paint<'_>);
    fn fill_box(&mut self, r: [f32; 4], p: &Paint<'_>);
    fn fill_circle(&mut self, cx: f32, cy: f32, rad: f32, p: &Paint<'_>);
    fn stroke_p(&mut self, path: &tiny_skia::Path, p: &Paint<'_>, w: f32);
    fn stroke_opt(&mut self, path: Option<tiny_skia::Path>, p: &Paint<'_>, st: &Stroke);
    fn stroke_w(&mut self, path: Option<tiny_skia::Path>, p: &Paint<'_>, w: f32);
    fn stroke_rr(&mut self, r: [f32; 4], rad: f32, p: &Paint<'_>, w: f32);
    fn draw_layer(&mut self, x: i32, y: i32, src: &Pixmap, opacity: f32);
}

impl PixExt for Pixmap {
    fn fill_p(&mut self, path: &tiny_skia::Path, p: &Paint<'_>) {
        self.fill_path(path, p, FillRule::Winding, Transform::identity(), None);
    }

    fn fill_opt(&mut self, path: Option<tiny_skia::Path>, p: &Paint<'_>) {
        if let Some(path) = path {
            self.fill_p(&path, p);
        }
    }

    fn fill_box(&mut self, [x, y, w, h]: [f32; 4], p: &Paint<'_>) {
        if let Some(r) = Rect::from_xywh(x, y, w, h) {
            self.fill_rect(r, p, Transform::identity(), None);
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, rad: f32, p: &Paint<'_>) {
        self.fill_opt(PathBuilder::from_circle(cx, cy, rad), p);
    }

    fn stroke_p(&mut self, path: &tiny_skia::Path, p: &Paint<'_>, w: f32) {
        self.stroke_path(path, p, &Stroke { width: w, ..Default::default() }, Transform::identity(), None);
    }

    fn stroke_opt(&mut self, path: Option<tiny_skia::Path>, p: &Paint<'_>, st: &Stroke) {
        if let Some(path) = path {
            self.stroke_path(&path, p, st, Transform::identity(), None);
        }
    }

    fn stroke_w(&mut self, path: Option<tiny_skia::Path>, p: &Paint<'_>, w: f32) {
        self.stroke_opt(path, p, &Stroke { width: w, ..Default::default() });
    }

    fn stroke_rr(&mut self, [x, y, w, h]: [f32; 4], rad: f32, p: &Paint<'_>, width: f32) {
        self.stroke_w(rrect(x, y, w, h, rad), p, width);
    }

    fn draw_layer(&mut self, x: i32, y: i32, src: &Pixmap, opacity: f32) {
        self.draw_pixmap(x, y, src.as_ref(), &PixmapPaint { opacity, ..Default::default() }, Transform::identity(), None);
    }
}

pub(crate) fn gradient_paint(from: Point, to: Point, stops: &[(f32, [u8; 4])]) -> Paint<'static> {
    let mut p = Paint { anti_alias: true, ..Default::default() };
    let stops = stops.iter().map(|(t, c)| GradientStop::new(*t, Color::from_rgba8(c[0], c[1], c[2], c[3]))).collect();
    if let Some(sh) = LinearGradient::new(from, to, stops, SpreadMode::Pad, Transform::identity()) {
        p.shader = sh;
    }
    p
}

pub(crate) fn accent_paint(r: [f32; 4]) -> Paint<'static> {
    accent_paint_a(r, 255)
}

pub(crate) fn accent_paint_a(r: [f32; 4], alpha: u8) -> Paint<'static> {
    let (a, b) = crate::theme::accent(crate::theme::ui_dark());
    gradient_paint(Point::from_xy(r[0], r[1]), Point::from_xy(r[0] + r[2], r[1] + r[3]), &[(0.0, [a[0], a[1], a[2], alpha]), (1.0, [b[0], b[1], b[2], alpha])])
}

pub(crate) fn draw_switch_track(pix: &mut Pixmap, r: [f32; 4], position: f32, hover: f32, off_alpha: u8, s: f32, pal: &Pal) {
    if let Some(p) = rrect4(r, r[3] / 2.0) {
        pix.fill_p(&p, &paint(pal.switch_off, off_alpha));
        if position > 0.0 {
            pix.fill_p(&p, &accent_paint_a(r, (position.min(1.0) * 255.0) as u8));
        }
        if hover > 0.0 {
            pix.stroke_p(&p, &accent_paint_a(r, (150.0 * hover) as u8), 1.5 * s);
        }
    }
}

pub(crate) fn draw_switch_knob(pix: &mut Pixmap, r: [f32; 4], position: f32, press: f32, inert: bool, s: f32) {
    let radius = r[3] / 2.0 - 2.5 * s;
    let (left, right) = (r[0] + r[3] / 2.0, r[0] + r[2] - r[3] / 2.0);
    let (rx, ry) = (radius * (1.0 + 0.34 * press), radius * (1.0 - 0.05 * press));
    let x = left + (right - left) * position + (rx - radius) * (1.0 - 2.0 * position.clamp(0.0, 1.0));
    let y = r[1] + r[3] / 2.0;
    for (y, rgb, alpha) in [
        (y + 0.8 * s, [0, 6, 20], if inert { 0 } else { 55 }),
        (y, [255; 3], if inert { 150 } else { 255 }),
    ] {
        pix.fill_opt(Rect::from_xywh(x - rx, y - ry, 2.0 * rx, 2.0 * ry).and_then(PathBuilder::from_oval), &paint(rgb, alpha));
    }
}

pub(crate) fn stroke_cross(pix: &mut Pixmap, [x, y]: [f32; 2], r: f32, color: [u8; 3], stroke: &Stroke) {
    let mut path = PathBuilder::with_capacity(4, 4);
    path.move_to(x - r, y - r);
    path.line_to(x + r, y + r);
    path.move_to(x + r, y - r);
    path.line_to(x - r, y + r);
    pix.stroke_opt(path.finish(), &paint(color, 255), stroke);
}

pub(crate) fn fill_round_rect(pix: &mut Pixmap, r: [f32; 4], radius: f32, fill: &Paint<'_>) {
    pix.fill_opt(rrect4(r, radius), fill);
}

pub(crate) fn fill_accent_pill(pix: &mut Pixmap, r: [f32; 4], alpha: u8) {
    fill_round_rect(pix, r, r[3] / 2.0, &accent_paint_a(r, alpha));
}

pub(crate) fn fill_hover_pill(pix: &mut Pixmap, r: [f32; 4], alpha: u8, pal: &Pal) {
    let [red, green, blue, _] = pal.lift;
    fill_round_rect(pix, r, r[3] / 2.0, &paint([red, green, blue], alpha));
}

pub(crate) fn draw_panel_field(pix: &mut Pixmap, r: [f32; 4], editing: bool, hover: f32, s: f32, pal: &Pal) {
    if let Some(p) = rrect4(r, 8.0 * s) {
        pix.fill_p(&p, &paint4(if editing { pal.field_edit } else { pal.field }));
        let (border, width) = if editing {
            (accent_paint(r), 1.5 * s)
        } else {
            let border = if pal.dark { paint([255, 255, 255], (36.0 + 34.0 * hover) as u8) } else { paint([20, 32, 64], (60.0 + 50.0 * hover) as u8) };
            (border, 1.0_f32.max(s * 0.75))
        };
        pix.stroke_p(&p, &border, width);
    }
}

pub(crate) fn draw_caret(pix: &mut Pixmap, x: f32, ty: f32, lh: f32, s: f32, color: [u8; 3]) {
    pix.fill_box([x, ty + 1.0 * s, 1.5 * s, lh - 2.0 * s], &paint(color, 255));
}

pub(crate) fn rect_contains(r: [f32; 4], x: f32, y: f32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

pub(crate) fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8)
}

fn fit_text_edge(t: &Text, s: &str, px: f32, max_w: f32, keep_tail: bool) -> String {
    if t.measure(s, px) <= max_w {
        return s.to_string();
    }
    let gs: Vec<&str> = s.graphemes(true).collect();
    let mut width = t.advance("…", px);
    let (mut start, mut end) = (gs.len(), 0);
    while if keep_tail { start > 0 } else { end < gs.len() } {
        let g = t.advance(gs[if keep_tail { start - 1 } else { end }], px);
        if width + g > max_w {
            break;
        }
        width += g;
        if keep_tail { start -= 1 } else { end += 1 }
    }
    if keep_tail { format!("…{}", gs[start..].concat()) } else { format!("{}…", gs[..end].concat()) }
}

pub(crate) fn fit_text(t: &Text, s: &str, px: f32, max_w: f32) -> String {
    fit_text_edge(t, s, px, max_w, false)
}

pub(crate) fn fit_text_left(t: &Text, s: &str, px: f32, max_w: f32) -> String {
    fit_text_edge(t, s, px, max_w, true)
}

#[allow(clippy::too_many_arguments)]
fn draw_line(t: &Text, pix: &mut Pixmap, s: &str, x: f32, y: f32, px: f32, room: f32, keep_tail: bool, color: [u8; 3]) -> f32 {
    let s = normalize_display(s);
    let s = if keep_tail { Cow::Owned(fit_text_left(t, &s, px, room)) } else { s };
    if let Some(end) = t.draw_system_alpha(pix, &s, x, y, px, room, color, 1.0) {
        return end;
    }
    let shown = if keep_tail { s.into_owned() } else { fit_text(t, &s, px, room) };
    t.draw(pix, &shown, x, y, px, color);
    t.measure(&shown, px)
}

pub(crate) fn render_background(w: u32, h: u32, acrylic: bool, pal: &Pal) -> Option<Pixmap> {
    let mut pix = Pixmap::new(w, h)?;
    let (wf, hf, id) = (w as f32, h as f32, Transform::identity());
    let full = Rect::from_xywh(0.0, 0.0, wf, hf)?;
    let blob = |pix: &mut Pixmap, cx: f32, cy: f32, r: f32, c: [u8; 3], a: u8| {
        let ctr = Point::from_xy(cx * wf, cy * hf);
        let st = |p, a| GradientStop::new(p, Color::from_rgba8(c[0], c[1], c[2], a));
        if let Some(sh) = RadialGradient::new(ctr, 0.0, ctr, r * wf, vec![st(0.0, a), st(1.0, 0)], SpreadMode::Pad, id) {
            pix.fill_rect(full, &Paint { shader: sh, anti_alias: true, ..Default::default() }, id, None);
        }
    };
    if acrylic {
        pix.fill_rect(full, &paint4(pal.tint), id, None);
        let k = if pal.dark { 1.0 } else { 0.8 };
        blob(&mut pix, 0.10, 0.04, 0.70, [25, 184, 166], (34.0 * k) as u8);
        blob(&mut pix, 1.00, 0.50, 0.80, [47, 91, 224], (38.0 * k) as u8);
        return Some(pix);
    }
    let dk = [(0.0, [17, 26, 42, 255]), (0.5, [11, 15, 25, 255]), (1.0, [21, 16, 48, 255])];
    let lt = [(0.0, [245, 249, 254, 255]), (0.5, [230, 238, 249, 255]), (1.0, [237, 233, 251, 255])];
    let g = gradient_paint(Point::from_xy(0.0, 0.0), Point::from_xy(wf, hf), if pal.dark { &dk } else { &lt });
    pix.fill_rect(full, &g, id, None);
    let k = if pal.dark { 1.0 } else { 0.7 };
    blob(&mut pix, 0.10, 0.04, 0.70, [25, 184, 166], (80.0 * k) as u8);
    blob(&mut pix, 1.00, 0.50, 0.80, [47, 91, 224], (92.0 * k) as u8);
    blob(&mut pix, 0.15, 1.05, 0.80, [123, 92, 240], (80.0 * k) as u8);
    Some(pix)
}

pub(crate) fn glass_card(pix: &mut Pixmap, [x, y, w, h]: [f32; 4], r: f32, s: f32, pal: &Pal) {
    let Some(body) = crate::toolbar::frame(x, y, w, h, r) else {
        return;
    };
    pix.fill_p(&body, &paint4(pal.card));
    let a0 = if pal.dark { 26 } else { 70 };
    let sheen = gradient_paint(Point::from_xy(0.0, y), Point::from_xy(0.0, y + h * 0.45), &[(0.0, [255, 255, 255, a0]), (1.0, [255, 255, 255, 0])]);
    pix.fill_p(&body, &sheen);
    let edge = gradient_paint(Point::from_xy(0.0, y), Point::from_xy(0.0, y + h), &[(0.0, pal.edge[0]), (0.5, pal.edge[1]), (1.0, pal.edge[2])]);
    pix.stroke_p(&body, &edge, 1.0_f32.max(s * 0.75));
    if !pal.dark {
        pix.stroke_p(&body, &paint([20, 32, 64], 22), 1.0);
    }
}

pub(crate) fn glass_chip(pix: &mut Pixmap, r: [f32; 4], hover: f32, edge: bool, s: f32, pal: &Pal) {
    let Some(p) = rrect4(r, r[3] / 2.0) else {
        return;
    };
    let lift = if pal.dark { (20.0 * hover) as u8 } else { 0 };
    let add = |c: [u8; 4]| [c[0], c[1], c[2], c[3].saturating_add(lift)];
    let fill = gradient_paint(Point::from_xy(0.0, r[1]), Point::from_xy(0.0, r[1] + r[3]), &[(0.0, add(pal.chip[0])), (1.0, add(pal.chip[1]))]);
    pix.fill_p(&p, &fill);
    if hover > 0.0 && !pal.dark {
        pix.fill_p(&p, &paint([255, 255, 255], (pal.lift[3] as f32 * 0.7 * hover) as u8));
    }
    let (border, width) = if edge {
        (accent_paint(r), 1.5 * s)
    } else if pal.dark {
        (paint4(pal.chip_border), 1.0_f32.max(s * 0.75))
    } else {
        (paint([20, 32, 64], 40), 1.0_f32.max(s * 0.75))
    };
    pix.stroke_p(&p, &border, width);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_seg<L: AsRef<str>>(
    pix: &mut Pixmap, r: [f32; 4], labels: &[L], v: f32, press: f32, inert: bool, mut seg_hv: impl FnMut(usize) -> f32,
    text: Option<&Text>, px: f32, pal: &Pal, s: f32,
) {
    if let Some(p) = rrect4(r, r[3] / 2.0) {
        pix.fill_p(&p, &paint4(pal.field));
        let border = if pal.dark { paint([255, 255, 255], 30) } else { paint([20, 32, 64], 34) };
        pix.stroke_p(&p, &border, 1.0_f32.max(s * 0.75));
    }
    let n = labels.len().max(1);
    let seg_w = r[2] / n as f32;
    let hl = pressed_rect([r[0] + v * seg_w + 2.0 * s, r[1] + 2.0 * s, seg_w - 4.0 * s, r[3] - 4.0 * s], press);
    fill_accent_pill(pix, hl, if inert { 70 } else { 255 });
    for (i, label) in labels.iter().enumerate() {
        let seg = [r[0] + i as f32 * seg_w + 2.0 * s, r[1] + 2.0 * s, seg_w - 4.0 * s, r[3] - 4.0 * s];
        let near = (1.0 - (v - i as f32).abs()).clamp(0.0, 1.0);
        let hv = if inert { 0.0 } else { seg_hv(i) };
        let amount = hv * (1.0 - near);
        if amount > 0.0 {
            fill_hover_pill(pix, seg, (pal.lift[3] as f32 * amount) as u8, pal);
        }
        if hv > 0.0 && press > 0.0 && near < 0.5 {
            press_wash(pix, seg, seg[3] / 2.0, press, pal.dark);
        }
        let idle = if inert { mix(pal.dim, pal.switch_off, 0.35) } else { mix(pal.dim, pal.text, amount) };
        let color = mix(idle, [255, 255, 255], if inert { near * 0.6 } else { near });
        if let Some(t) = text {
            t.draw_centered(pix, label.as_ref(), seg[0] + seg[2] / 2.0, seg[1] + seg[3] / 2.0, px, color);
        }
    }
}

fn build_rects(tab: usize, s: f32, widths: &[f32; SEG_GROUPS], choose_on: bool) -> Vec<(Hit, [f32; 4])> {
    let right = CARD_X + CARD_W - CARD_PAD;
    let r = |x, y, w, h| [x * s, y * s, w * s, h * s];
    let tog = |y| r(right - 34.0, y + 13.0, 34.0, 20.0);
    let btn = |off, w, y| r(right - off, y + 11.0, w, 24.0);
    let mut out = Vec::with_capacity(28);
    out.push((Hit::Close, r(W - 40.0, 6.0, 28.0, 28.0)));
    for i in 0..TABS.len() {
        out.push((Hit::Tab(i), r(CARD_X + i as f32 * TAB_STEP, TABS_Y, TAB_W, TAB_H)));
    }
    for (row, hit) in row_hits(tab).enumerate() {
        let y = SettingsWindow::row_top(row);
        match hit {
            Hit::Seg(g, _) => {
                let (n, sw) = (SEG_SPEC[g as usize].0.len(), widths[g as usize]);
                for i in 0..n {
                    out.push((Hit::Seg(g, i), r(right - (n - i) as f32 * sw, y + 11.0, sw, 24.0)));
                }
            }
            Hit::Autostart | Hit::Nested | Hit::Lossless | Hit::RecDither | Hit::PrivDesktop | Hit::PrivTaskbar => out.push((hit, tog(y))),
            Hit::PrivApps => out.push((hit, btn(68.0, 68.0, y))),
            Hit::AutoSave => {
                out.push((hit, tog(y)));
                if choose_on {
                    out.extend([(Hit::ChooseFolder, btn(112.0, 68.0, y)), (Hit::SaveDirReset, btn(182.0, 62.0, y))]);
                }
            }
            Hit::RememberColors => out.extend([(hit, tog(y)), (Hit::ToolsReset, btn(98.0, 54.0, y))]),
            Hit::ConfigDir => out.extend([(hit, btn(68.0, 68.0, y)), (Hit::ConfigReset, btn(130.0, 54.0, y))]),
            Hit::FileName => out.push((hit, r(right - 196.0, y + 10.0, 196.0, 26.0))),
            Hit::Quality => out.push((hit, btn(QUALITY_W, QUALITY_W, y))),
            Hit::Hotkey(_) => out.push((hit, r(right - 190.0, y + 5.0, 190.0, 36.0))),
            Hit::RestoreDefaults => out.push((hit, btn(68.0, 68.0, y))),
            _ => unreachable!(),
        }
    }
    out
}

fn row_text(hit: Hit, v: &View) -> (&'static str, &str) {
    let r = &v.rec;
    let tf = |b, t, f| if b { t } else { f };
    let sh = match v.shell_menu {
        SHELL_OFF => "Not in the right-click menu",
        SHELL_MODERN => "New menu, and Show more options",
        _ => "Only under Show more options",
    };
    let rf = match (r.mp4, r.webp) {
        (true, _) => "A video (H.264): smooth and small, plays everywhere",
        (_, true) => "Full colour, smaller and sharper",
        _ => "Plays everywhere",
    };
    let rq = ["Lightest on the CPU", "Best for most screens", "Sharpest, needs a fast PC"];
    let rp = ["Not recorded", "Recorded", "Recorded, clicks lit"];
    let dn = "Smoother gradients in GIFs";
    let df = "Gradients in GIFs may show bands";
    let n1 = "A second shortcut can snip the capture screen itself";
    let n0 = "The capture screen itself can't be snipped";
    let t1 = "Tools keep their last colour and style";
    let t0 = "Captures start from default tools";
    match hit {
        Hit::Autostart => ("Start with Windows", tf(v.autostart, "Launches quietly at sign-in", "Doesn't launch at sign-in")),
        Hit::Seg(0, _) => ("Appearance", "Dark, light, or follow Windows"),
        Hit::ConfigDir => ("Settings folder", &v.config_dir),
        Hit::Nested => ("Nested capture", tf(v.nested, n1, n0)),
        Hit::Seg(2, _) => ("Explorer menu", sh),
        Hit::FileName => ("File name", &v.file_preview),
        Hit::AutoSave => ("Save folder", tf(v.auto_save, &v.save_dir, "Asks you where to save each time")),
        Hit::Seg(1, _) => ("Image format", &v.output_desc[0]),
        Hit::Quality => ("Compression", &v.output_desc[1]),
        Hit::Lossless => ("Lossless", &v.output_desc[2]),
        Hit::RememberColors => ("Annotation tools", tf(v.remember_colors, t1, t0)),
        Hit::Seg(3, _) => ("Format", rf),
        Hit::Seg(4, _) => ("Frame rate", "Pictures per second"),
        Hit::Seg(5, _) => ("Size", "Scale of the result"),
        Hit::Seg(6, _) => ("Quality", rq[r.quality.min(2) as usize]),
        Hit::Seg(7, _) => ("Noise filter", tf(!r.mp4, "Ignores tiny changes", "GIF and WebP only")),
        Hit::RecDither => ("Dithering", if r.mp4 || r.webp { "GIF only" } else { tf(r.dither, dn, df) }),
        Hit::Seg(8, _) => ("Mouse pointer", rp[r.pointer.min(2) as usize]),
        Hit::Seg(9, _) => ("Maximum length", "Stops by itself"),
        Hit::Seg(10, _) => ("Start delay", "Countdown before recording"),
        Hit::PrivDesktop => ("Hide desktop", tf(v.privacy.desktop, "Wallpaper and icons become a solid colour", "Wallpaper and icons are captured")),
        Hit::PrivTaskbar => ("Hide taskbar", tf(v.privacy.taskbar, "The taskbar becomes a solid colour", "The taskbar is captured")),
        Hit::PrivApps => ("Hidden apps", &v.privacy_desc),
        Hit::Seg(11, _) => ("Fill colour", tf(v.privacy.active(), "Covers hidden areas", "Nothing is hidden yet")),
        Hit::Hotkey(a) => (a.title(), a.desc()),
        Hit::RestoreDefaults => RESTORE_ROW,
        _ => unreachable!(),
    }
}

impl SettingsWindow {
    pub fn new(el: &ActiveEventLoop, dark: bool, tab: usize) -> Result<Self> {
        let tab = tab.min(TABS.len() - 1);
        let base = PanelBase::new(el, W, H, dark)?;
        let seg_w = std::array::from_fn(|g| {
            let Some(t) = base.semibold.as_deref() else { return SEG_SPEC[g].1 };
            let widest = SEG_SPEC[g].0.iter().map(|l| t.advance(l, 11.5)).fold(0.0f32, f32::max);
            (widest + 20.0).ceil().max(40.0)
        });
        Ok(Self {
            base,
            tab,
            hover: None,
            listening: None,
            editing_name: false,
            draft: String::new(),
            message: None,
            msg_seen: None,
            msg_shown: None,
            msg_leaving: Vec::new(),
            msg_out_from: None,
            hint_end: None,
            fade_woken: None,
            choose_enabled: false,
            layers: None,
            pill: Tween::at(tab as f32),
            pages: std::array::from_fn(|k| (Tween::at(if k == tab { 1.0 } else { 0.0 }), Tween::at(0.0))),
            knobs: [Tween::at(0.0); 8],
            knobs_ready: false,
            hover_fx: HoverFades::new(),
            segs: [Tween::at(0.0); SEG_GROUPS],
            quality: Knob::at(0.0),
            quality_on: Tween::at(0.0),
            quality_step: 1,
            drag_quality: false,
            mq_row: None,
            mq_t0: Instant::now(),
            mq_gap: Cell::new(None),
            mq_next: None,
            seg_w,
            mq_cur: Cell::new(None),
            mq_ret: None,
            desc_fx: DescFx::new(),
            desc_tab: None,
            desc_scale: 0.0,
            desc_view: None,
        })
    }

    pub fn set_tab(&mut self, i: usize) {
        let i = i.min(TABS.len() - 1);
        if i == self.tab {
            return;
        }
        let now = Instant::now();
        self.begin_return();
        self.pages[self.tab].0.retarget(0.0, now, PAGE_FADE_MS, EASE_OUT);
        if self.pages[i].0.value(now, PAGE_FADE_MS, EASE_OUT) < 0.5 {
            self.pages[i].1 = Tween::at(PAGE_RISE_PX);
        }
        self.pages[i].1.retarget(0.0, now, PAGE_RISE_MS, EASE_PAGE);
        self.pages[i].0.retarget(1.0, now, PAGE_FADE_MS, EASE_OUT);
        self.pill.retarget(i as f32, now, PILL_MS, EASE_PILL);
        self.tab = i;
        self.mq_row = None;
        self.track_row();
        self.window.request_redraw();
    }

    fn page_look(&self, k: usize, now: Instant) -> (f32, f32) {
        let (f, r) = &self.pages[k];
        (f.value(now, PAGE_FADE_MS, EASE_OUT).clamp(0.0, 1.0), r.value(now, PAGE_RISE_MS, EASE_PAGE))
    }

    fn hv(&self, hit: &Hit, now: Instant) -> f32 {
        self.hover_fx.value(hit, now)
    }

    fn row_top(i: usize) -> f32 {
        CARD_Y + i as f32 * ROW_H
    }

    fn rects_for(&self, tab: usize) -> Vec<(Hit, [f32; 4])> {
        build_rects(tab, self.scale(), &self.seg_w, self.choose_enabled)
    }

    pub fn quality_pos_from_x(&self, x: f32) -> f32 {
        let s = self.scale();
        let last = (QUALITY_STEPS.len() - 1) as f32;
        let Some(r) = self.rects_for(1).iter().find(|(h, _)| *h == Hit::Quality).map(|(_, r)| *r) else {
            return 1.0;
        };
        let (x0, x1) = (r[0] + QUALITY_LABEL_W * s, r[0] + r[2] - 8.0 * s);
        (((x - x0) / (x1 - x0)).clamp(0.0, 1.0) * last).clamp(0.0, last)
    }

    pub fn quality_at(&self, x: f32) -> u8 {
        QUALITY_STEPS[(self.quality_pos_from_x(x).round() as usize).min(QUALITY_STEPS.len() - 1)].1
    }

    pub fn on_quality_track(&self, x: f32) -> bool {
        let s = self.scale();
        self.rects_for(1).iter().find(|(h, _)| *h == Hit::Quality).is_some_and(|(_, r)| x >= r[0] + (QUALITY_LABEL_W - 8.0) * s)
    }

    pub fn rect_of(&self, hit: Hit) -> Option<[f32; 4]> {
        self.rects_for(self.tab).into_iter().find(|(h, _)| *h == hit).map(|(_, r)| r)
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.rects_for(self.tab).iter().find(|(_, r)| rect_contains(*r, x, y)).map(|(h, _)| *h)
    }

    pub fn track_row(&mut self) -> bool {
        let s = self.scale();
        let (x, y) = (self.cursor.0 / s, self.cursor.1 / s);
        let inside = (CARD_X..CARD_X + CARD_W).contains(&x) && y >= CARD_Y;
        let row = if inside { Some(((y - CARD_Y) / ROW_H) as usize).filter(|&r| r < row_count(self.tab)) } else { None };
        if row == self.mq_row {
            return false;
        }
        self.begin_return();
        self.mq_row = row;
        let now = Instant::now();
        self.mq_t0 = now;
        if let Some((_, _, from, over, t0)) = self.mq_ret.filter(|r| Some(r.1) == row && r.0 == self.tab) {
            let left = from - now.saturating_duration_since(t0).as_secs_f32() * MQ_SPEED * s;
            if left > 0.0 {
                let t = MQ_HOLD + left.clamp(0.0, over) / over * Self::marquee_glide(over, s);
                self.mq_t0 = now.checked_sub(Duration::from_secs_f32(t)).unwrap_or(now);
            }
            self.mq_ret = None;
        }
        true
    }

    pub fn leave_rows(&mut self) -> bool {
        self.begin_return();
        self.mq_row.take().is_some()
    }

    fn begin_return(&mut self) {
        if let (Some(old), Some((row, off, over))) = (self.mq_row, self.mq_cur.get())
            && row == old
            && off > 0.5
            && animations_on()
        {
            self.mq_ret = Some((self.tab, old, off, over, Instant::now()));
        }
        self.mq_cur.set(None);
    }

    fn marquee_glide(over: f32, s: f32) -> f32 {
        (over / (MQ_SPEED * s)).max(0.6)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_scrolled(t: &Text, pix: &mut Pixmap, s_: &str, x: f32, y: f32, px: f32, room: f32, offset: f32, over: f32, color: [u8; 3], scale: f32) {
        let pad = 3.0 * scale;
        let (w, h) = (room.ceil() as u32, (px * 1.9 + pad * 2.0).ceil() as u32);
        let Some(mut layer) = Pixmap::new(w.max(1), h.max(1)) else {
            return;
        };
        t.draw(&mut layer, s_, -offset, pad, px, color);
        let fade = 16.0 * scale;
        let ramp = |d: f32, len: f32| if len > 0.0 { (d / len).clamp(0.0, 1.0) } else { 1.0 };
        let data = layer.data_mut();
        for col in 0..w as usize {
            let k = ramp(col as f32 + 0.5, fade.min(offset.max(0.0))).min(ramp(room - (col as f32 + 0.5), fade.min((over - offset).max(0.0))));
            if k < 1.0 {
                for row in 0..h as usize {
                    let i = (row * w as usize + col) * 4;
                    for b in &mut data[i..i + 4] {
                        *b = (*b as f32 * k) as u8;
                    }
                }
            }
        }
        pix.draw_layer(x.round() as i32, (y - pad).round() as i32, &layer, 1.0);
    }

    fn row_desc<'v>(hit: Hit, view: &'v View, t: &Text, s: f32) -> (&'static str, Cow<'v, str>) {
        let (title, desc) = row_text(hit, view);
        let desc = if hit == Hit::ConfigDir {
            Cow::Owned(fit_text_left(t, desc, 11.0 * s, (CARD_W - 2.0 * CARD_PAD - 150.0) * s))
        } else {
            Cow::Borrowed(desc)
        };
        (title, desc)
    }

    fn hotkey_chips<'v>(&self, st: &Text, a: Action, view: &'v View, s: f32) -> (Vec<(&'v str, f32)>, f32) {
        let px = 11.5 * s;
        let chips = if self.listening == Some(a) {
            vec![("Press keys\u{2026}", st.measure("Press keys\u{2026}", px) + 20.0 * s)]
        } else if view.hotkeys[a.index()].is_empty() {
            vec![("Not set", st.measure("Not set", px) + 20.0 * s)]
        } else {
            view.hotkeys[a.index()].split(" + ").map(|k| (k, st.measure(k, px) + 16.0 * s)).collect()
        };
        let total = chips.iter().map(|c| c.1).sum::<f32>() + 4.0 * s * chips.len().saturating_sub(1) as f32;
        (chips, total)
    }

    fn desc_room(&self, tab: usize, i: usize, v: &View, st: Option<&Text>, s: f32) -> (f32, bool) {
        let (x, y0, y1) = ((CARD_X + CARD_PAD) * s, Self::row_top(i) * s, Self::row_top(i + 1) * s);
        let left = self.rects_for(tab).into_iter().filter(|(h, r)| !matches!(h, Hit::Close | Hit::Tab(_)) && r[1] + r[3] / 2.0 >= y0 && r[1] + r[3] / 2.0 < y1);
        let min = left.map(|(h, r)| if let (Hit::Hotkey(a), Some(st)) = (h, st) { r[0] + r[2] - self.hotkey_chips(st, a, v, s).1 } else { r[0] }).fold(f32::MAX, f32::min);
        let w = if min == f32::MAX { (CARD_W - 2.0 * CARD_PAD) * s } else { min - x - 12.0 * s };
        (w, tab == 1 && i == 1 && v.auto_save)
    }

    fn update_descs(&mut self, view: &View, text: Option<&Text>, now: Instant) {
        let Some(t) = text else { return };
        let s = self.scale();
        let tab = self.tab;
        let reset = self.desc_tab != Some(tab) || self.desc_scale != s;
        let same_view = self.desc_view.as_ref().is_some_and(|v| {
            v == view || (tab != 1 && v.file_preview != view.file_preview && {
                let mut same = v.clone();
                same.file_preview.clone_from(&view.file_preview);
                same == *view
            })
        });
        if !reset && same_view {
            return;
        }
        self.desc_tab = Some(tab);
        self.desc_scale = s;
        self.desc_view = Some(view.clone());
        let descs: Vec<Cow<'_, str>> = row_hits(tab).map(|hit| Self::row_desc(hit, view, t, s).1).collect();
        let rows: Vec<(usize, &str, bool)> = descs.iter().enumerate().map(|(i, d)| (i, d.as_ref(), !(tab == 1 && i == 0))).collect();
        self.desc_fx.update(&rows, now, reset);
    }

    fn scroll_offset(&self, tab: usize, i: usize, over: f32, now: Instant, s: f32) -> Option<f32> {
        if !(over > 0.5 && (tab == self.tab || self.mq_ret.is_some_and(|r| r.0 == tab))) {
            return None;
        }
        let (off, rest) = if tab == self.tab && self.mq_row == Some(i) {
            let (t, g) = (now.saturating_duration_since(self.mq_t0).as_secs_f32(), Self::marquee_glide(over, s));
            let res = if t < MQ_HOLD {
                (0.0, Some(MQ_HOLD - t))
            } else if !animations_on() {
                if t < 2.0 * MQ_HOLD + g { (over, Some(2.0 * MQ_HOLD + g - t)) } else { (0.0, None) }
            } else if t < MQ_HOLD + g {
                (over * (t - MQ_HOLD) / g, Some(0.0))
            } else if t < 2.0 * MQ_HOLD + g {
                (over, Some(2.0 * MQ_HOLD + g - t))
            } else if t < 2.0 * (MQ_HOLD + g) {
                (over * (1.0 - (t - 2.0 * MQ_HOLD - g) / g), Some(0.0))
            } else {
                (0.0, None)
            };
            self.mq_cur.set(Some((i, res.0, over)));
            res
        } else if let Some((_, _, from, _, t0)) = self.mq_ret.filter(|r| r.0 == tab && r.1 == i) {
            let left = from - now.saturating_duration_since(t0).as_secs_f32() * MQ_SPEED * s;
            if left <= 0.0 { return None; }
            (left, Some(0.0))
        } else {
            return None;
        };
        if let Some(r) = rest {
            self.mq_gap.set(Some(self.mq_gap.get().map_or(r, |g| g.min(r))));
        }
        Some(off)
    }

    fn draw_page(&self, pix: &mut Pixmap, tab: usize, view: &View, text: Option<&Text>, now: Instant) {
        let (s, pal) = (self.scale(), self.pal);
        let sb_arc = self.semibold.clone();
        let sb = sb_arc.as_deref().or(text);
        let rows = row_count(tab);
        let cr = [CARD_X * s, CARD_Y * s, CARD_W * s, rows as f32 * ROW_H * s];
        glass_card(pix, cr, 14.0 * s, s, &pal);
        for i in 1..rows {
            let sr = [(CARD_X + CARD_PAD) * s, Self::row_top(i) * s, (CARD_W - 2.0 * CARD_PAD) * s, 1.0];
            pix.fill_box(sr, &paint4(pal.sep));
        }
        if let Some(t) = text {
            let x = (CARD_X + CARD_PAD) * s;
            for (i, hit) in row_hits(tab).enumerate() {
                let (title, desc) = Self::row_desc(hit, view, t, s);
                let (top, y, px) = (Self::row_top(i), (Self::row_top(i) + 25.0) * s, 11.0 * s);
                let inert = page_inert(tab, hit, view);
                let (tc, dc) = if inert { (mix(pal.dim, pal.switch_off, 0.2), mix(pal.dim, pal.switch_off, 0.45)) } else { (pal.text, pal.dim) };
                if let Some(st) = sb {
                    st.draw(pix, title, x, (top + 6.0) * s, 13.0 * s, tc);
                }
                let (room, path) = self.desc_room(tab, i, view, sb, s);
                if tab == self.tab && let Some((from, p)) = self.desc_fx.fading(i, now) {
                    let (a, b) = (normalize_display(from), normalize_display(&desc));
                    if !needs_shaping(&a) && !needs_shaping(&b) {
                        let (fa, fb) = (fit_text_edge(t, &a, px, room, path), fit_text_edge(t, &b, px, room, path));
                        fade_text(t, pix, &fa, &fb, p, x, y, px, room, dc, s);
                        continue;
                    }
                }
                if (tab == self.tab && self.mq_row == Some(i)) || self.mq_ret.is_some_and(|r| r.0 == tab && r.1 == i) {
                    let norm = normalize_display(&desc);
                    let over = if path || needs_shaping(&norm) { 0.0 } else { t.advance(&norm, px) - room };
                    if let Some(off) = self.scroll_offset(tab, i, over, now, s) {
                        Self::draw_scrolled(t, pix, &norm, x, y, px, room, off, over, dc, s);
                        continue;
                    }
                }
                draw_line(t, pix, &desc, x, y, px, room, path, dc);
            }
        }
        self.draw_controls(pix, tab, view, text, now);
    }

    fn draw_quality(&self, pix: &mut Pixmap, r: [f32; 4], sb: Option<&Text>, now: Instant) {
        let (s, pal) = (self.scale(), &self.pal);
        let en = self.quality_on.value(now, PILL_MS, EASE_OUT).clamp(0.0, 1.0);
        let (x0, x1) = (r[0] + QUALITY_LABEL_W * s, r[0] + r[2] - 8.0 * s);
        let last = (QUALITY_STEPS.len() - 1) as f32;
        let pos = self.quality.pos.value(now, self.quality.ms, self.quality.ease).clamp(0.0, last);
        let (t01, cy, th) = (pos / last, r[1] + r[3] / 2.0, 4.0 * s);
        if let Some(t) = sb {
            let step = if en >= 1.0 { (pos.round() as usize).min(last as usize) } else { self.quality_step };
            let (lbl, a) = if en >= 0.5 { (QUALITY_STEPS[step].0, 2.0 * en - 1.0) } else { ("Lossless", 1.0 - 2.0 * en) };
            let x = r[0] + (QUALITY_LABEL_W - 12.0) * s / 2.0;
            t.draw_centered_alpha(pix, lbl, x, cy, 11.5 * s, mix(pal.dim, pal.text, en), a.clamp(0.0, 1.0));
        }
        let trk = [x0, cy - th / 2.0, x1 - x0, th];
        fill_round_rect(pix, trk, th / 2.0, &paint(pal.switch_off, 230));
        let fill = [x0, cy - th / 2.0, ((x1 - x0) * t01).max(th), th];
        if let Some(p) = rrect4(fill, th / 2.0) {
            if en < 1.0 {
                let c = paint(mix(pal.switch_off, pal.dim, 0.5), 220);
                pix.fill_p(&p, &c);
            }
            if en > 0.0 {
                let a = accent_paint_a(fill, (255.0 * en) as u8);
                pix.fill_p(&p, &a);
            }
        }
        if en > 0.0 {
            let kx = x0 + (x1 - x0) * t01;
            if let Some(p) = PathBuilder::from_circle(kx, cy, (5.0 + 2.0 * en) * s) {
                pix.fill_p(&p, &paint([255, 255, 255], (255.0 * en) as u8));
                let (rc, ra) = if pal.dark { ([255; 3], 40.0) } else { ([20, 32, 64], 60.0) };
                let st = paint(rc, (ra * en) as u8);
                pix.stroke_p(&p, &st, 1.0_f32.max(s * 0.75));
            }
        }
    }

    fn draw_controls(&self, pix: &mut Pixmap, tab: usize, view: &View, text: Option<&Text>, now: Instant) {
        let (s, pal) = (self.scale(), &self.pal);
        let sb = self.semibold.as_deref().or(text);
        let knobs = [Hit::Autostart, Hit::AutoSave, Hit::RememberColors, Hit::Nested, Hit::Lossless, Hit::RecDither, Hit::PrivDesktop, Hit::PrivTaskbar];
        for (hit, r) in self.rects_for(tab) {
            let inert = page_inert(tab, hit, view) || (hit == Hit::Lossless && !view.lossless_enabled);
            let hovered = self.hover == Some(hit) && !inert;
            let (hv, cy) = (if inert { 0.0 } else { self.hv(&hit, now) }, r[1] + r[3] / 2.0);
            if let Some(k) = knobs.iter().position(|h| *h == hit) {
                let v = self.knobs[k].value(now, KNOB_MS, EASE_SPRING);
                let a = [230, 255, 110][usize::from(hovered) + 2 * usize::from(inert)];
                draw_switch_track(pix, r, v, hv, a, s, pal);
                draw_switch_knob(pix, r, v, 0.0, inert, s);
                continue;
            }
            match hit {
                Hit::Close | Hit::Tab(_) | Hit::Seg(_, 1..) => {}
                Hit::Seg(g, 0) => {
                    let gu = (g as usize).min(SEG_GROUPS - 1);
                    let ls = SEG_SPEC[gu].0;
                    let tr = [r[0], r[1], self.seg_w[gu] * ls.len() as f32 * s, r[3]];
                    let v = self.segs[gu].value(now, PILL_MS, EASE_PILL);
                    let shv = |i| self.hv(&Hit::Seg(g, i), now);
                    draw_seg(pix, tr, ls, v, 0.0, inert, shv, sb, 11.5 * s, pal, s);
                }
                Hit::Quality => self.draw_quality(pix, r, sb, now),
                Hit::Hotkey(a) => {
                    let Some(t) = sb else { continue };
                    let (ch, gap, px) = (22.0 * s, 4.0 * s, 11.5 * s);
                    let listen = self.listening == Some(a);
                    let c = if !listen && view.hotkeys[a.index()].is_empty() { pal.dim } else { pal.text };
                    let (chips, tot) = self.hotkey_chips(t, a, view, s);
                    let mut x = r[0] + r[2] - tot;
                    let lv = if listen { 1.0 } else { hv };
                    for (k, w) in chips {
                        let cr = [x, cy - ch / 2.0, w, ch];
                        glass_chip(pix, cr, lv, listen, s, pal);
                        t.draw_centered(pix, k, x + w / 2.0, cy, px, c);
                        x += w + gap;
                    }
                }
                Hit::FileName => {
                    draw_panel_field(pix, r, self.editing_name, u8::from(hovered) as f32, s, pal);
                    if let Some(t) = text {
                        let (lh, ty) = (t.line_height(12.0 * s), cy - t.line_height(12.0 * s) / 2.0);
                        let end = draw_line(t, pix, &view.file_name, r[0] + 9.0 * s, ty, 12.0 * s, r[2] - 20.0 * s, true, pal.text);
                        if self.editing_name {
                            draw_caret(pix, (r[0] + 10.0 * s + end).round(), ty, lh, s, pal.text);
                        }
                    }
                }
                _ => {
                    let (lbl, live) = match hit {
                        Hit::ConfigDir | Hit::ChooseFolder | Hit::PrivApps => ("Choose…", true),
                        Hit::ConfigReset => ("Reset", view.config_custom),
                        Hit::RestoreDefaults => ("Restore", true),
                        Hit::ToolsReset => ("Clear", view.tools_remembered),
                        _ => ("Default", view.save_dir_custom),
                    };
                    let lv = if live { hv } else { 0.0 };
                    glass_chip(pix, r, lv, false, s, pal);
                    if let Some(t) = sb {
                        let c = if live { pal.text } else { mix(pal.dim, pal.switch_off, 0.35) };
                        let cx = r[0] + r[2] / 2.0;
                        t.draw_centered(pix, lbl, cx, cy, 11.5 * s, c);
                    }
                }
            }
        }
    }

    fn draw_tabs(&self, pix: &mut Pixmap, text: Option<&Text>, now: Instant) {
        let (s, pal) = (self.scale(), &self.pal);
        let semibold = self.semibold.as_deref().or(text);
        let pill_x = self.pill.value(now, PILL_MS, EASE_PILL);
        let pill_rect = [(CARD_X + pill_x * TAB_STEP) * s, TABS_Y * s, TAB_W * s, TAB_H * s];
        fill_accent_pill(pix, pill_rect, 255);
        for (hit, r) in self.rects_for(self.tab).iter() {
            let Hit::Tab(i) = *hit else { continue };
            let hv = self.hv(hit, now);
            let r = *r;
            let near = (1.0 - (pill_x - i as f32).abs()).clamp(0.0, 1.0);
            let amount = hv * (1.0 - near);
            if amount > 0.0 {
                fill_hover_pill(pix, r, (pal.lift[3] as f32 * amount) as u8, pal);
            }
            let c = mix(mix(pal.dim, pal.text, amount), [255, 255, 255], near);
            let (cx, cy) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
            if let Some(t) = semibold {
                t.draw_centered(pix, TABS[i], cx, cy, 12.0 * s, c);
            }
        }
    }

    fn draw_switching(&mut self, pix: &mut Pixmap, view: &View, text: Option<&Text>, now: Instant) -> bool {
        let s = self.scale();
        let size = (pix.width(), pix.height());
        let size_ok = |l: &(Pixmap, Pixmap)| (l.0.width(), l.0.height()) == size;
        let layers = self.layers.take().filter(size_ok).or_else(|| Pixmap::new(size.0, size.1).zip(Pixmap::new(size.0, size.1)));
        let Some((mut page_new, mut page_old)) = layers else {
            return false;
        };
        page_new.fill(Color::TRANSPARENT);
        self.draw_page(&mut page_new, self.tab, view, text, now);
        for from in (0..TABS.len()).filter(|k| *k != self.tab) {
            let (opacity, rise) = self.page_look(from, now);
            if opacity > 0.0 {
                page_old.fill(Color::TRANSPARENT);
                self.draw_page(&mut page_old, from, view, text, now);
                pix.draw_layer(0, (rise * s).round() as i32, &page_old, opacity);
            }
        }
        let (fade_in, rise) = self.page_look(self.tab, now);
        pix.draw_layer(0, (rise * s).round() as i32, &page_new, fade_in);
        self.layers = Some((page_new, page_old));
        true
    }

    fn status_lines(&mut self, text: Option<&Text>, now: Instant, animating: &mut bool) -> Vec<Line> {
        let mut lines = Vec::new();
        let fresh = self.message.as_ref().zip(self.msg_seen.as_ref()).is_none_or(|((m, _), (s, _))| m != s);
        let shown = if fresh { self.msg_shown.take().filter(|_| animations_on()) } else { None };
        let swap_k = |at: Instant| now.saturating_duration_since(at).as_secs_f32() * 1000.0 / MSG_SWAP_MS;
        self.msg_leaving.extend(shown.map(|line| (line, now)));
        self.msg_leaving.retain(|(_, at)| swap_k(*at) < 1.0);
        if text.is_some() {
            for (line, at) in &self.msg_leaving {
                let o = bezier(EASE_OUT, swap_k(*at));
                lines.push(Line { opacity: line.opacity * (1.0 - o), y: line.y + o * MSG_RISE, ..line.clone() });
                *animating = true;
            }
        }
        let hint = self.listening.is_some() || self.editing_name;
        self.hint_end = (!hint).then(|| self.hint_end.unwrap_or(now));
        let Some((msg, is_err)) = self.message.clone().filter(|_| text.is_some()) else {
            self.msg_seen = None;
            return lines;
        };
        let since = match &self.msg_seen {
            Some((m, t0)) if *m == msg => *t0,
            _ => {
                self.msg_seen = Some((msg.clone(), now));
                self.msg_out_from = None;
                now
            }
        };
        let age = now.saturating_duration_since(since).as_secs_f32() * 1000.0;
        let k = if animations_on() { (age / MSG_MS).min(1.0) } else { 1.0 };
        let e = bezier(EASE_PAGE, k);
        let start = msg_fade_start(since, is_err, self.hint_end);
        let out = if hint || now < start {
            self.msg_out_from = None;
            0.0
        } else if !animations_on() {
            1.0
        } else {
            let from = *self.msg_out_from.get_or_insert(now);
            (now.saturating_duration_since(from).as_secs_f32() * 1000.0 / MSG_OUT_MS).min(1.0)
        };
        if out >= 1.0 {
            (self.message, self.msg_seen, self.msg_shown, self.msg_out_from) = (None, None, None, None);
        } else {
            let o = bezier(EASE_OUT, out);
            let y = CARD_Y + row_count(self.tab) as f32 * ROW_H + 14.0 + (1.0 - e + o) * MSG_RISE;
            let line = Line { msg, is_err, opacity: e * (1.0 - o), y };
            self.msg_shown = Some(line.clone());
            lines.push(line);
            *animating |= k < 1.0 || out > 0.0 || (!hint && now >= start);
        }
        lines
    }

    pub fn draw(&mut self, view: &View, text: Option<&Text>) {
        if self.base.draw_opening() {
            return;
        }
        let (now, size, s) = (Instant::now(), self.window.inner_size(), self.scale());
        if size.width == 0 || size.height == 0 {
            return;
        }
        let mut animating = false;
        self.choose_enabled = view.auto_save;
        self.base.prepare_paint(view.dark, (size.width, size.height));
        animating |= self.hover_fx.update(self.hover, now);
        let r = &view.rec;
        let states = [view.autostart, view.auto_save, view.remember_colors, view.nested, view.lossless, r.dither && !r.webp && !r.mp4, view.privacy.desktop, view.privacy.taskbar];
        for (k, on) in self.knobs.iter_mut().zip(states) {
            k.drive(self.knobs_ready, f32::from(u8::from(on)), now, KNOB_MS, EASE_SPRING);
        }
        let pos = |xs: &[u8], v, def| xs.iter().position(|x| *x == v).unwrap_or(def);
        let wants = [
            ThemeMode::ALL.iter().position(|m| *m == view.theme).unwrap_or(0),
            view.format,
            view.shell_menu.min(2) as usize,
            if r.mp4 { 2 } else { r.webp as usize },
            pos(&FPS, r.fps, 2),
            pos(&SCALE, r.scale, 0),
            r.quality.min(2) as usize,
            r.filter.min(3) as usize,
            r.pointer.min(2) as usize,
            MAX_SECS.iter().position(|x| *x == r.max_secs).unwrap_or(2),
            pos(&COUNTDOWN, r.countdown, 1),
            usize::from(view.privacy.fill).min(3),
        ];
        for (g, want) in wants.into_iter().enumerate() {
            self.segs[g].drive(self.knobs_ready, want as f32, now, PILL_MS, EASE_PILL);
            animating |= !self.segs[g].done(now, PILL_MS);
        }
        let last = (QUALITY_STEPS.len() - 1) as f32;
        let want = if view.comp_enabled { view.compression.min(last as usize) as f32 } else { last };
        let ptr = (self.drag_quality && view.comp_enabled).then(|| self.quality_pos_from_x(self.cursor.0));
        self.quality.frame(now, self.knobs_ready, want, ptr);
        animating |= !self.quality.pos.done(now, self.quality.ms);
        self.quality_on.drive(self.knobs_ready, f32::from(u8::from(view.comp_enabled)), now, PILL_MS, EASE_OUT);
        if view.comp_enabled {
            self.quality_step = view.compression.min(last as usize);
        }
        animating |= !self.quality_on.done(now, PILL_MS);
        self.knobs_ready = true;
        self.update_descs(view, text, now);
        animating |= self.desc_fx.active(now);

        ensure_pixmap(&mut self.canvas, size.width, size.height);
        let Some(mut pix) = self.canvas.take().filter(|_| self.bg.is_some()) else { return };
        animating |= !self.pill.done(now, PILL_MS) || self.pages.iter().any(|(f, r)| !f.done(now, PAGE_FADE_MS) || !r.done(now, PAGE_RISE_MS)) || self.knobs.iter().any(|k| !k.done(now, KNOB_MS));
        self.mq_gap.set(None);
        self.mq_next = None;
        let lines = self.status_lines(text, now, &mut animating);
        self.base.paint_chrome(&mut pix, "Settings", (W, self.hv(&Hit::Close, now), 0.0), text);
        self.draw_tabs(&mut pix, text, now);
        let (fade_in, rise) = self.page_look(self.tab, now);
        let at_rest = fade_in >= 1.0 && (rise * s).round() == 0.0 && !(0..TABS.len()).any(|k| k != self.tab && self.page_look(k, now).0 > 0.0);
        let ok = if at_rest { self.layers = None; self.draw_page(&mut pix, self.tab, view, text, now); true } else { self.draw_switching(&mut pix, view, text, now) };
        if !ok {
            self.canvas = Some(pix);
            return;
        }
        if let Some(t) = text {
            let (px, pad) = (11.5 * s, 3.0 * s);
            let (lw, lh) = (((W - 2.0 * CARD_X) * s).ceil() as u32, (px * 1.9 + pad * 2.0).ceil() as u32);
            for l in &lines {
                let c = if l.is_err { self.pal.danger } else { self.pal.dim };
                if let Some(mut layer) = Pixmap::new(lw, lh) {
                    draw_line(t, &mut layer, &l.msg, CARD_PAD * s, pad, px, (CARD_W - 2.0 * CARD_PAD) * s, false, c);
                    pix.draw_layer((CARD_X * s).round() as i32, (l.y * s - pad).round() as i32, &layer, l.opacity);
                }
            }
        }
        self.base.blit(&pix);
        self.base.canvas = Some(pix);
        if animating {
            self.window.request_redraw();
        } else if let Some(rest) = self.mq_gap.get() {
            if rest > 0.0 {
                self.mq_next = Some(Instant::now() + Duration::from_secs_f32(rest));
            } else {
                self.window.request_redraw();
            }
        }
    }
}
