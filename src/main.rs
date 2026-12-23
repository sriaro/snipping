#![windows_subsystem = "windows"]

mod anim;
mod annot;
mod app_convert;
mod app_menu;
mod app_pins;
mod app_settings;
mod capture;
mod color;
mod config;
mod convert;
mod convert_prefs;
mod convert_ui;
mod d3d;
mod deep;
mod dialogs;
mod failmsg;
mod gfx;
mod icon;
mod loupe;
mod mem;
mod menu;
mod mp4;
mod msgbox;
mod par;
mod picker;
mod pin;
mod privacy;
mod readers;
mod recbar;
mod recfmt;
mod record;
mod session;
mod settings;
mod shaped;
mod shell_menu;
mod shell_pkg;
mod snap;
mod text;
mod theme;
mod toolbar;
mod wgc;
mod window_identity;

use annot::{Annot, Ctx, Layer, PALETTE, Region, Style, Tool};
use anyhow::Result;
use config::{Action, Config};
use cosmic_text::FontSystem;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use pin::{PendingPin, Pin, PinCmd};
use settings::{EASE_OUT, Ease, HOVER_MS, SettingsWindow, Tween};
use shaped::Shaper;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::*};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use text::Text;
use tiny_skia::Pixmap;
use toolbar::{Item, Toolbar, UiState};
use tray_icon::menu::MenuId;
use tray_icon::{Icon, MouseButton as TrayButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::{ErrorReporting::*, LibraryLoader::*, Threading::*};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::*;
use winit::event_loop::*;
use winit::keyboard::*;
use winit::platform::windows::{EventLoopBuilderExtWindows, IconExtWindows, WindowAttributesExtWindows, WindowExtWindows};
use winit::window::*;

const GPU_HOLD: Duration = Duration::from_secs(10);

const GPU_RETRY: [Duration; 3] = [Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(45)];

const QUIT_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum MenuAction {
    Capture,
    Record,
    Settings,
    Convert,
    ConvertPick(app_convert::ConvertPick),
    ToggleHidePins,
    DestroyAllPins,
    Quit,
    Pin(WindowId, PinCmd),
}

enum UserEvent {
    Menu(MenuId),
    Hotkey(u32),
    Capture,
    ConvertRequest,
    ConvertProgress,
    TrayMenu(i32, i32),
    Char(char),
    RecordDone(u64, Result<PathBuf, String>),
    RecordSaved,
    SessionEnding,
    CloseApp,
    ShotWritten,
    PinSaveFinished(u64),
    RecBar(recbar::Ev),
    PickColor(usize, usize, Option<[u8; 3]>, bool),
    SaveChosen(u64, Result<Option<(PathBuf, bool)>, String>),
    SaveReady(u64),
    PinFile(WindowId, Result<Option<(Vec<u8>, u32, u32)>, String>),
    PastePin(Option<(Vec<u8>, u32, u32)>, (i32, i32)),
    CopyFailed(PendingPin),
    SettingsFolder(WindowId, settings::Hit, Result<Option<PathBuf>, String>),
    ConvertFolder(WindowId, Result<Option<PathBuf>, String>),
    ConvertFiles(WindowId, Result<Option<Vec<PathBuf>>, String>),
    ConvertLooked(WindowId, convert_ui::Looked, bool),
    GpuWarmed,
    ConvertEstimate(u64, Result<convert::Estimate, String>),
    TaskbarTheme,
}

struct PendingSave {
    id: u64,
    dialog: u64,
    params: convert::Params,
    w: u32,
    h: u32,
    px: Vec<u8>,
}

struct DropEvent<F: Fn() -> UserEvent = fn() -> UserEvent>(EventLoopProxy<UserEvent>, F);

impl<F: Fn() -> UserEvent> Drop for DropEvent<F> {
    fn drop(&mut self) {
        let _ = self.0.send_event((self.1)());
    }
}

enum Sel {
    None,
    Dragging { from: (f32, f32), to: (f32, f32) },
    Done([f32; 4]),
}

struct TbState {
    tb: Toolbar,
    pix: Pixmap,
    origin: (f32, f32),
    hover: Option<usize>,
    fx: Vec<ItemFx>,
    pressed: Option<usize>,
    held_in: bool,
}

#[derive(Clone, Copy)]
struct ItemFx {
    hover: Tween,
    press: Tween,
    press_ms: f32,
}

impl TbState {
    fn set_hover(&mut self, hover: Option<usize>, now: Instant) {
        if hover == self.hover {
            return;
        }
        for (i, to) in [(self.hover, 0.0), (hover, 1.0)] {
            if let Some(fx) = i.and_then(|i| self.fx.get_mut(i)) {
                fx.hover.retarget(to, now, HOVER_MS, EASE_OUT);
            }
        }
        self.hover = hover;
    }

    fn set_press(&mut self, i: Option<usize>, now: Instant) {
        if let Some(fx) = self.pressed.and_then(|p| self.fx.get_mut(p)) {
            fx.press.retarget(0.0, now, PRESS_OUT_MS, EASE_OUT);
            fx.press_ms = PRESS_OUT_MS;
        }
        if let Some(fx) = i.and_then(|i| self.fx.get_mut(i)) {
            fx.press.retarget(1.0, now, PRESS_IN_MS, EASE_OUT);
            fx.press_ms = PRESS_IN_MS;
        }
        self.pressed = i;
        self.held_in = i.is_some();
    }
}

const PRESS_IN_MS: f32 = 90.0;
const PRESS_OUT_MS: f32 = 260.0;
const GLIDE_MS: f32 = 280.0;
const EASE_GLIDE: Ease = Ease::Bezier(0.2, 0.0, 0.0, 1.0);

struct Glide {
    group: u8,
    from: [f32; 4],
    tween: Tween,
}

type GlideMarks = Option<([f32; 2], Vec<(u8, [f32; 4])>)>;

fn text_size(level: u32, scale: f32) -> f32 {
    (11.0 + 2.0 * level as f32) * scale
}

impl Session {
    fn active_rect(&self, g: u8) -> Option<[f32; 4]> {
        let t = self.tb.as_ref()?;
        let style = self.tool.map_or(Style::default(), |t| self.styles[t.index()]);
        t.tb.items.iter().find(|(i, _)| toolbar::group(*i) == Some(g) && toolbar::is_active(*i, self.tool, &style)).map(|(_, r)| [r[0] + t.origin.0, r[1] + t.origin.1, r[2], r[3]])
    }

    fn shown_rect(&self, g: u8, now: Instant) -> Option<[f32; 4]> {
        let to = self.active_rect(g)?;
        Some(self.glides.iter().find(|x| x.group == g).map_or(to, |x| {
            let t = x.tween.value(now, GLIDE_MS, EASE_GLIDE);
            std::array::from_fn(|i| x.from[i] + (to[i] - x.from[i]) * t)
        }))
    }

    fn pill_pos(&self) -> Option<[f32; 2]> {
        let t = self.tb.as_ref()?;
        Some([t.origin.0 + t.tb.pill[0], t.origin.1 + t.tb.pill[1]])
    }

    fn pick(&self, p: (f32, f32), text: Option<&Text>, shaper: Option<&RefCell<Shaper>>) -> (Option<usize>, bool) {
        if self.tool == Some(Tool::Eraser) {
            return (None, false);
        }
        let Some(l) = self.layer.as_ref() else {
            return (None, false);
        };
        let cx = Ctx { frame: &self.frame, origin: l.origin, text, shaper, scale: self.scale };
        let handle = if self.editing { None } else { l.handle_at(p, HANDLE_REACH * self.scale, &cx) };
        (handle, handle.is_none() && l.hit_any(p, PICK_REACH * self.scale, &cx))
    }

    fn clamp_to_layer(&self, p: (f32, f32)) -> (f32, f32) {
        let b = self.layer_reach().unwrap_or([0.0, 0.0, self.frame.w as f32, self.frame.h as f32]);
        (p.0.clamp(b[0], b[2]), p.1.clamp(b[1], b[3]))
    }

    fn layer_reach(&self) -> Option<[f32; 4]> {
        let l = self.layer.as_ref()?;
        Some([l.origin.0 as f32, l.origin.1 as f32, (l.origin.0 + l.w as i32) as f32, (l.origin.1 + l.h as i32) as f32])
    }

    fn cursor_rgb(&self, cursor: (f32, f32)) -> ([u8; 3], (i32, i32)) {
        let (fw, fh) = (self.frame.w as i32, self.frame.h as i32);
        let (px, py) = ((cursor.0 as i32).clamp(0, fw - 1), (cursor.1 as i32).clamp(0, fh - 1));
        let i = (py as usize * fw as usize + px as usize) * 4;
        let b = self.frame.bgra();
        ([b[i + 2], b[i + 1], b[i]], (px, py))
    }

    fn apply_slider(&mut self, idx: usize, px: f32) {
        let (Some(t), Some(tool)) = (self.tb.as_ref(), self.tool) else {
            return;
        };
        let Some(item) = t.tb.items.get(idx).map(|i| i.0).filter(|i| matches!(i, Item::Slider | Item::Strength)) else {
            self.slider_drag = None;
            return;
        };
        let x = px - t.origin.0;
        let (level, pos) = (t.tb.slider_level(idx, x), t.tb.slider_pos(idx, x));
        let style = &mut self.styles[tool.index()];
        if item == Item::Strength {
            style.strength = level as u8;
            self.strength_t = Some(pos);
        } else if style.uses_size(tool) {
            style.width = level;
            self.slider_t = Some(pos);
        }
    }
    fn hit_sel(&self, r: [f32; 4], cursor: (f32, f32), ctrl: bool, text: Option<&Text>, shaper: Option<&RefCell<Shaper>>) -> (Option<Grip>, Option<usize>, bool) {
        let grip = hit_grip(r, cursor, 6.0 * self.scale, self.tool.is_none());
        let (h, body) = if ctrl { (None, false) } else { self.pick(self.clamp_to_layer(cursor), text, shaper) };
        (grip, h, body)
    }
}

struct Session {
    frame: capture::Frame,
    geom_fixes: u8,
    copy_on_select: bool,
    record: bool,
    windows: Vec<snap::SnapWin>,
    hover: Option<[f32; 4]>,
    press_hover: Option<[f32; 4]>,
    hex_mode: bool,
    dark: bool,
    color_copied: bool,
    sel: Sel,
    adjust: Option<Adjust>,
    cur_icon: CursorIcon,
    last_press: Option<Instant>,
    last_press_pos: (f32, f32),
    scale: f32,
    layer: Option<Layer>,
    tb: Option<TbState>,
    tool: Option<Tool>,
    styles: [Style; 9],
    glides: Vec<Glide>,
    picking: Option<(usize, usize, Option<[u8; 3]>)>,
    slider_drag: Option<usize>,
    slider_t: Option<f32>,
    strength_t: Option<f32>,
    ui_dirty: bool,
    dragging: bool,
    editing: bool,
    edit: Option<EditDrag>,
}

struct EditDrag {
    handle: Option<usize>,
    start: (f32, f32),
    orig: Annot,
    grab: (f32, f32),
    lifted: bool,
}

const HANDLE_REACH: f32 = 8.0;
const PICK_REACH: f32 = 5.0;

#[derive(Default)]
struct CaptureWarmup {
    startup_pending: bool,
    first_capture_pending: bool,
    failures: usize,
    retry_at: Option<Instant>,
}

impl CaptureWarmup {
    fn failed(&mut self, now: Instant) {
        if self.first_capture_pending && let Some(delay) = GPU_RETRY.get(self.failures) {
            self.failures += 1;
            self.retry_at = Some(now + *delay);
        }
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    gfx: Option<gfx::Gfx>,
    text: Option<Arc<Text>>,
    ui_bold: Option<Arc<Text>>,
    loupe_info: loupe::Info,
    shaper: Option<Rc<RefCell<Shaper>>>,
    shaper_job: Option<JoinHandle<FontSystem>>,
    redraw_retries: u8,
    gfx_deadline: Option<Instant>,
    warm: Option<std::sync::mpsc::Receiver<anyhow::Result<gfx::Gfx>>>,
    capture_warmup: CaptureWarmup,
    suspended: Vec<(Action, HotKey)>,
    pending_pins: Vec<PendingPin>,
    release_after_pins: bool,
    pins: Vec<Pin>,
    pins_click_through: bool,
    menu_actions: HashMap<MenuId, MenuAction>,
    session: Option<Session>,
    cursor: (f32, f32),
    mods: ModifiersState,
    config: Config,
    autostart: bool,
    settings: Option<SettingsWindow>,
    convert: Option<convert_ui::ConvertWindow>,
    request_retry: Option<Instant>,
    hotkeys: [Option<HotKey>; config::ACTION_COUNT],
    recorder: Option<record::Recorder>,
    pending_save: Option<PendingSave>,
    save_redraw_until: Option<Instant>,
    save_seq: u64,
    rec_area: [i32; 4],
    rec_seq: u64,
    rec_id: u64,
    finishing: HashMap<u64, Option<PathBuf>>,
    saving: u32,
    quitting: bool,
    writing: u32,
    pin_saves: Vec<u64>,
    quit_by: Option<Instant>,
    converting: Vec<Arc<convert::Progress>>,
    estimating: bool,
    hotkey_mgr: Option<GlobalHotKeyManager>,
    _tray: Option<TrayIcon>,
    tray_dark: bool,
    tray_check: Option<(Instant, usize)>,
}

fn rect_of(a: (f32, f32), b: (f32, f32), w: f32, h: f32) -> [f32; 4] {
    let (x0, x1) = (a.0.min(b.0).clamp(0.0, w), a.0.max(b.0).clamp(0.0, w));
    let (y0, y1) = (a.1.min(b.1).clamp(0.0, h), a.1.max(b.1).clamp(0.0, h));
    [x0, y0, x1, y1]
}

fn is_click(from: (f32, f32), to: (f32, f32)) -> bool {
    (to.0 - from.0).abs() < 4.0 && (to.1 - from.1).abs() < 4.0
}

fn inside(r: [f32; 4], p: (f32, f32)) -> bool {
    p.0 >= r[0] && p.0 <= r[2] && p.1 >= r[1] && p.1 <= r[3]
}

#[derive(Clone, Copy, PartialEq)]
struct Grip {
    l: bool,
    t: bool,
    r: bool,
    b: bool,
}

impl Grip {
    const MOVE: Grip = Grip { l: true, t: true, r: true, b: true };

    fn is_move(self) -> bool {
        self == Self::MOVE
    }

    fn icon(self) -> CursorIcon {
        match (self.l, self.t, self.r, self.b) {
            (true, true, true, true) => CursorIcon::Move,
            (true, true, false, false) | (false, false, true, true) => CursorIcon::NwseResize,
            (false, true, true, false) | (true, false, false, true) => CursorIcon::NeswResize,
            (true, false, false, false) | (false, false, true, false) => CursorIcon::EwResize,
            _ => CursorIcon::NsResize,
        }
    }
}

#[derive(Clone, Copy)]
struct Adjust {
    grip: Grip,
    start: [f32; 4],
    press: (f32, f32),
}

const MIN_SEL: f32 = 3.0;

fn hit_grip(r: [f32; 4], p: (f32, f32), tol: f32, allow_move: bool) -> Option<Grip> {
    let near_x = p.0 >= r[0] - tol && p.0 <= r[2] + tol;
    let near_y = p.1 >= r[1] - tol && p.1 <= r[3] + tol;
    let pick = |lo: f32, hi: f32, v: f32, on: bool| -> (bool, bool) {
        if !on {
            return (false, false);
        }
        let (dl, dh) = ((v - lo).abs(), (v - hi).abs());
        (dl <= tol && dl <= dh, dh <= tol && dh < dl)
    };
    let (l, rr) = pick(r[0], r[2], p.0, near_y);
    let (t, b) = pick(r[1], r[3], p.1, near_x);
    let g = Grip { l, t, r: rr, b };
    if l || t || rr || b {
        Some(g)
    } else if allow_move && inside(r, p) {
        Some(Grip::MOVE)
    } else {
        None
    }
}

impl App {
    fn match_taskbar(&mut self) {
        let dark = theme::taskbar_is_dark();
        if dark == self.tray_dark || self._tray.as_ref().is_some_and(|t| t.set_icon(Some(tray_icon(dark))).is_err()) {
            return;
        }
        self.tray_dark = dark;
        for window in [self.settings.as_ref().map(|w| &w.window), self.convert.as_ref().map(|w| &w.window)].into_iter().flatten() {
            let icon = window_icon();
            window.set_window_icon(Some(icon.clone()));
            window.set_taskbar_icon(Some(icon));
        }
        if let Some(hwnd) = self.window.as_deref().and_then(hwnd_of) {
            load_class_icon(hwnd);
        }
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn pulse_save(&mut self) {
        let until = Instant::now() + Duration::from_millis(300);
        if self.save_redraw_until.is_none_or(|t| until > t) {
            self.save_redraw_until = Some(until);
        }
        self.request_redraw();
    }

    pub(crate) fn begin_capture(&mut self, copy_on_select: bool) {
        if self.session.is_some() {
            return;
        }
        self.start_capture(copy_on_select, false);
    }

    pub(crate) fn toggle_record(&mut self) {
        if recbar::is_open() {
            recbar::shortcut();
            return;
        }
        if self.stop_recorder(false) {
            return;
        }
        if self.session.is_none() {
            self.start_capture(false, true);
        }
    }

    fn stop_recorder(&mut self, discard: bool) -> bool {
        let Some(r) = self.recorder.take() else {
            return false;
        };
        self.finishing.insert(self.rec_id, r.stop(discard));
        true
    }

    fn begin_recording(&mut self, area: [i32; 4]) {
        let scale = self.session.as_ref().map_or(1.0, |s| s.scale);
        self.remember_styles();
        let shot = self.session.take();
        if let Some(w) = &self.window {
            w.set_visible(false);
        }
        let (Some(text), Ok(())) = (self.text.clone(), record::check_area(area)) else {
            drop(shot);
            self.end_capture();
            beep();
            return;
        };
        self.rec_area = area;
        let proxy = self.proxy.clone();
        let opened = recbar::open(area, self.config.rec, scale, self.config.theme.is_dark(), text, shot.as_ref().map(|s| &s.frame), move |ev| {
            let _ = proxy.send_event(UserEvent::RecBar(ev));
        });
        drop(shot);
        self.end_capture();
        if !opened {
            beep();
        }
    }

    pub(crate) fn capture_request(&mut self, record: bool) {
        if self.session.is_none() && self.recorder.is_none() && !recbar::is_open() {
            self.start_capture(false, record);
        }
    }

    fn on_rec_bar(&mut self, ev: recbar::Ev) {
        use recbar::Ev;
        match ev {
            Ev::Begin => {
                if menu::finish_fade() {
            unsafe {
                let _ = DwmFlush();
            }
        }
                if !self.config.privacy_known() {
                    recbar::close();
                    privacy_unavailable(self.config.missing_dir.as_deref());
                    return;
                }
                let proxy = self.proxy.clone();
                let id = self.rec_seq + 1;
                match record::start(self.rec_area, self.config.rec, self.config.privacy.clone(), move |res| {
                    let _ = proxy.send_event(UserEvent::RecordDone(id, res));
                }) {
                    Ok(r) => {
                        self.rec_seq = id;
                        self.rec_id = id;
                        self.recorder = Some(r);
                    }
                    Err(e) => {
                        recbar::close();
                        record_failed(&format!("{e:#}"), None);
                    }
                }
            }
            Ev::TooSmall(w, h) => {
                if let Some(why) = mp4::too_small((w, h)) {
                    static TOO_SMALL_UP: AtomicBool = AtomicBool::new(false);
                    if let Some(up) = OneNotice::take(&TOO_SMALL_UP) {
                        let text = format!("This region is too small to record as MP4.\n\n{}", sentence(&why));
                        std::thread::spawn(move || {
                            convert::message_box(&text);
                            drop(up);
                        });
                    }
                }
            }
            Ev::Pause(on) => {
                if let Some(r) = &self.recorder {
                    r.set_paused(on);
                }
            }
            Ev::Stop | Ev::Discard => {
                recbar::close();
                self.stop_recorder(ev == Ev::Discard);
            }
            Ev::Cancel => recbar::close(),
            Ev::Area(a) => self.rec_area = a,
            Ev::Reselect => {
                recbar::close();
                if self.session.is_none() {
                    self.start_capture(false, true);
                }
            }
            Ev::Change(s) => {
                self.config.rec = s;
                if let Some(w) = &self.settings {
                    w.window.request_redraw();
                }
                let _ = self.config.save();
            }
        }
    }

    fn warm_up_gpu(&mut self) {
        self.capture_warmup.startup_pending = false;
        if self.gfx.is_some() || self.warm.is_some() || self.quitting {
            return;
        }
        let Some(window) = self.window.clone() else {
            self.capture_warmup.failed(Instant::now());
            return;
        };
        let start = match gfx::Gfx::begin(window) {
            Ok(s) => s,
            Err(_) => {
                self.capture_warmup.failed(Instant::now());
                return;
            }
        };
        let proxy = self.proxy.clone();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if send.send(gfx::Gfx::finish(start)).is_ok() {
                let _ = proxy.send_event(UserEvent::GpuWarmed);
            }
        });
        self.warm = Some(receive);
    }

    fn adopt_warm_gpu(&mut self, wait: bool) {
        use std::sync::mpsc::{RecvError, TryRecvError};
        let Some(receive) = self.warm.as_ref() else { return };
        let result = if wait {
            Some(receive.recv())
        } else {
            match receive.try_recv() {
                Ok(v) => Some(Ok(v)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(RecvError)),
            }
        };
        let Some(result) = result else { return };
        self.warm = None;
        match result {
            Ok(Ok(mut g)) if self.gfx.is_none() => {
                g.set_text(self.text.clone());
                self.gfx = Some(g);
                if self.session.is_none() {
                    self.gfx_deadline = Some(Instant::now() + GPU_HOLD);
                }
            }
            Ok(Err(_)) | Err(_) => self.capture_warmup.failed(Instant::now()),
            _ => {}
        }
        if !wait && self.capture_warmup.first_capture_pending {
            self.trim_at_rest();
        }
    }

    fn trim_at_rest(&self) {
        let at_rest = !self.quitting
            && !session::ending()
            && self.session.is_none()
            && self.settings.is_none()
            && self.convert.is_none()
            && self.recorder.is_none()
            && self.finishing.is_empty()
            && self.converting.is_empty()
            && self.pins.is_empty()
            && self.pending_pins.is_empty()
            && self.saving == 0
            && !self.writes_pending();
        if at_rest {
            mem::trim();
        }
    }

    fn finish_recording(&mut self, id: u64, res: Result<PathBuf, String>) {
        let stopped = self.finishing.remove(&id);
        let mut full = false;
        if stopped.is_none() && self.rec_id == id {
            full = self.recorder.take().is_some_and(|r| r.reached_size_limit());
            recbar::close();
        }
        if self.recorder.is_none() && self.finishing.is_empty() && self.session.is_none() && !self.quitting && !session::ending() {
            mem::trim();
        }
        let quiet = session::ending();
        if let Some(path) = stopped.flatten() {
            discard_recording(res.as_deref().unwrap_or(&path));
            return;
        }
        let tmp = match res {
            Ok(p) => record::keep(&p).unwrap_or(p),
            Err(e) => {
                if quiet {
                    return;
                }
                self.saving += 1;
                record_failed(&e, Some(DropEvent(self.proxy.clone(), || UserEvent::RecordSaved)));
                return;
            }
        };
        let ext = record::ext_of(&tmp);
        let stem = config::expand_name(&self.config.file_name, &config::now_stamp());
        let auto_save = self.config.auto_save || quiet || self.quitting;
        let unsaved = Unsaved::new(tmp, stem, self.config.save_dir.clone());
        self.saving += 1;
        let done = DropEvent(self.proxy.clone(), || UserEvent::RecordSaved);
        let saver = std::thread::Builder::new().name("recording-save".into()).spawn(move || {
            let _done = done;
            let u = unsaved;
            if full && !auto_save {
                convert::message_box(&size_limit_text(ext));
            }
            let chosen = (!auto_save).then(|| {
                let label = match ext {
                    "mp4" => "MP4 video",
                    "webp" => "WebP animation",
                    _ => "GIF animation",
                };
                match dialogs::save_formats_token(u.dialog, None, &u.stem, &[(label, ext)]) {
                    Ok(Some((mut path, _, overwrite))) => {
                        let changed = append_missing_extension(&mut path, ext);
                        Ok(Some(record::SaveDestination::Chosen { path, overwrite: overwrite && !changed }))
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(format!("{e:#}")),
                }
            });
            let mut file = crate::par::lock(&u.file);
            let Some(tmp) = file.take() else { return };
            let dest = match chosen {
                None => record::SaveDestination::automatic(&u.save_dir, &u.stem, ext).map_err(|e| e.to_string()),
                Some(Ok(Some(destination))) => Ok(destination),
                Some(Ok(None)) => {
                    discard_recording(&tmp);
                    return;
                }
                Some(Err(e)) => Err(e),
            };
            let told = store_recording(&tmp, dest, &u.stem, ext, quiet);
            let quiet = quiet || session::ending();
            drop(file);
            if let Some(text) = told.filter(|_| !quiet) {
                convert::message_box(&text);
            }
            if full && auto_save && !quiet {
                convert::message_box(&size_limit_text(ext));
            }
        });
        if saver.is_err() {
            beep();
        }
    }

    fn quit(&mut self, el: &ActiveEventLoop) {
        if self.quitting {
            return self.quit_if_waiting(el);
        }
        self.remember_convert_options();
        recbar::close();
        self.stop_recorder(false);
        self.converting.iter().for_each(|p| p.cancel.store(true, Relaxed));
        if self.recordings_done() && !self.writes_pending() {
            return el.exit();
        }
        self.quitting = true;
        self.quit_by = Some(Instant::now() + QUIT_WAIT);
        if let Some(p) = &self.pending_save {
            dialogs::close_dialog(p.dialog);
        }
        for &dialog in &self.pin_saves {
            dialogs::close_dialog(dialog);
        }
        unsafe {
            let quitting = ipc_name("Local\\snipping-quitting");
            if let Ok(m) = CreateMutexW(None, true, PCWSTR(quitting.as_ptr())) && GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(m);
            }
        }
        self.tray_check = None;
        TRAY_HWND.store(0, Relaxed);
        self._tray = None;
        if self.settings.is_some() {
            self.close_settings();
        }
        Action::ALL.into_iter().for_each(|a| {
            self.unregister_one(a);
        });
        self.suspended.clear();
        if self.convert.is_some() {
            self.close_convert();
        }
        for p in &mut self.pins {
            p.set_hidden(true);
        }
        if self.saving > 0 {
            std::thread::spawn(save_waiting);
        }
    }

    fn recordings_done(&self) -> bool {
        self.recorder.is_none() && self.finishing.is_empty() && self.saving == 0
    }

    fn writes_pending(&self) -> bool {
        self.writing > 0 || !self.pin_saves.is_empty() || self.pending_save.is_some() || app_convert::running(&self.converting) > 0
    }

    fn quit_if_waiting(&self, el: &ActiveEventLoop) {
        if self.quitting && self.recordings_done() && (!self.writes_pending() || self.quit_by.is_some_and(|at| Instant::now() >= at)) {
            el.exit();
        }
    }

    fn take_foreground(&self) {
        if let Some(h) = self.window.as_ref().and_then(|w| hwnd_of(w)) {
            unsafe {
                let _ = SetForegroundWindow(h);
            }
        }
    }

    fn write_shot(&mut self, mut target: SaveTarget, params: convert::Params, w: u32, h: u32, rgba: Vec<u8>) {
        let proxy = self.proxy.clone();
        let started = std::thread::Builder::new().name("save-shot".into()).spawn(move || {
            let done = DropEvent(proxy, || UserEvent::ShotWritten);
            par::lower_priority();
            let mut ext = params.kind.ext();
            let bytes = match convert::encode(&params, w, h, &rgba) {
                Ok(b) => b,
                Err(_) => {
                    beep();
                    let fast_png = convert::Params { png_level: convert::PngLevel::Fast, ..convert::Params::new(convert::Kind::Png) };
                    match convert::encode(&fast_png, w, h, &rgba) {
                        Ok(b) => {
                            target.png_fallback();
                            ext = "png";
                            b
                        }
                        Err(e) => {
                            drop(done);
                            convert::message_box(&format!("Snipping couldn't encode the screenshot.\n\n{e:#}\n\nThe screenshot was not saved."));
                            return;
                        }
                    }
                }
            };
            drop(rgba);
            let Err(e) = target.write(ext, &bytes) else { return };
            let (stem, wanted) = match &target {
                SaveTarget::Folder { dir, stem } => (stem.clone(), dir.display().to_string()),
                SaveTarget::File { path, .. } => (path.file_stem().map_or_else(|| "Snipping".into(), |s| s.to_string_lossy().into_owned()), path.display().to_string()),
            };
            beep();
            let fallback = config::default_save_dir();
            let saved = if matches!(&target, SaveTarget::Folder { dir, .. } if *dir == fallback) {
                None
            } else {
                convert::prepare_output_path(&fallback, &stem, ext).and_then(|p| write_unique(&p, &bytes)).ok()
            };
            drop(done);
            let outcome = match &saved {
                Some(p) => format!("It was saved here instead:\n\n{}", p.display()),
                None => "The screenshot was not saved.".to_string(),
            };
            convert::message_box(&format!("Snipping couldn't save the screenshot to {}.\n\n{e}\n\n{outcome}", short_path(&wanted, 64)));
        });
        if started.is_ok() {
            self.writing += 1;
            self.end_capture();
        } else {
            beep();
            self.pulse_save();
        }
    }

    fn start_capture(&mut self, copy_on_select: bool, record: bool) {
        if self.session.is_none() && self.pending_save.is_some() {
            return beep();
        }
        self.save_redraw_until = None;
        if self.gfx.as_ref().is_some_and(|g| g.probe_lost()) {
            self.gfx = None;
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        self.gfx_deadline = None;
        let warm_before_capture = self.session.is_none() && self.gfx.is_none() && self.warm.is_none();
        if warm_before_capture {
            self.warm_up_gpu();
        }
        if menu::finish_fade() {
            unsafe {
                let _ = DwmFlush();
            }
        }
        if !self.config.privacy_known() {
            privacy_unavailable(self.config.missing_dir.as_deref());
            return self.abort_capture_gpu();
        }
        let frame = match capture::capture_virtual_screen(&self.config.privacy, hwnd_of(&window), self.session.is_some()) {
            Ok(f) => f,
            Err(_) => return self.abort_capture_gpu(),
        };
        if !warm_before_capture && self.gfx.is_none() && self.warm.is_none() {
            self.warm_up_gpu();
        }
        let windows = snap::collect((frame.x, frame.y, frame.w as i32, frame.h as i32), hwnd_of(&window));
        self.adopt_warm_gpu(true);
        if self.gfx.is_none() {
            match gfx::Gfx::new(window.clone()) {
                Ok(mut g) => {
                    g.set_text(self.text.clone());
                    self.gfx = Some(g);
                }
                Err(_) => return self.abort_capture_gpu(),
            }
        }
        let Some(gfx) = &mut self.gfx else { return };
        let window = &window;
        if gfx.set_frame(frame.w, frame.h, frame.bgra()).is_err() {
            self.abort_capture_gpu();
            return;
        }
        {
            let mut p = POINT::default();
            if unsafe { GetCursorPos(&mut p) }.is_ok() {
                self.cursor = ((p.x - frame.x) as f32, (p.y - frame.y) as f32);
            }
        }
        let hover = snap::pick(&windows, self.cursor);
        let scale = window.scale_factor();
        gfx.set_scale(scale);
        gfx.clear_layer();
        gfx.clear_ui();
        place_overlay(window, &frame);
        window.set_cursor(CursorIcon::Crosshair);
        gfx.draw(None);
        window.set_visible(true);
        window.focus_window();
        window.request_redraw();
        self.gfx_deadline = None;
        let mut styles = [Style::default(); 9];
        if self.config.remember_colors {
            for ((st, v), o) in styles.iter_mut().zip(&self.config.colors).zip(&self.config.options) {
                if let Some((color, custom)) = config::parse_color(v) {
                    st.color = color;
                    st.custom = custom;
                }
                config::apply_options(o, st);
            }
        }
        self.session = Some(Session {
            frame,
            geom_fixes: 0,
            copy_on_select,
            record,
            windows,
            hover,
            press_hover: None,
            hex_mode: false,
            dark: self.config.theme.is_dark(),
            color_copied: false,
            adjust: None,
            cur_icon: CursorIcon::Crosshair,
            sel: Sel::None,
            last_press: None,
            last_press_pos: (0.0, 0.0),
            scale: scale.clamp(1.0, 4.0) as f32,
            layer: None,
            tb: None,
            tool: None,
            styles,
            glides: Vec::new(),
            picking: None,
            slider_drag: None,
            slider_t: None,
            strength_t: None,
            ui_dirty: false,
            dragging: false,
            editing: false,
            edit: None,
        });
        self.capture_warmup.first_capture_pending = false;
        self.capture_warmup.retry_at = None;
    }

    fn end_capture(&mut self) {
        self.save_redraw_until = None;
        if let Some(p) = self.pending_save.take() {
            dialogs::close_dialog(p.dialog);
        }
        if picker::is_open() {
            picker::close(false);
        }
        self.remember_styles();
        self.session = None;
        if let Some(w) = &self.window {
            w.set_ime_allowed(false);
            w.set_visible(false);
        }
        if self.pending_pins.is_empty() {
            self.release_gpu();
        } else {
            self.release_after_pins = true;
        }
    }

    fn release_gpu(&mut self) {
        if let Some(g) = &mut self.gfx {
            g.release();
        }
        mem::trim();
        self.gfx_deadline = Some(Instant::now() + GPU_HOLD);
    }

    fn enforce_overlay_geometry(&mut self) {
        let (Some(w), Some(s)) = (&self.window, self.session.as_mut()) else {
            return;
        };
        let size = w.inner_size();
        let pos = w.outer_position().ok();
        let ok = size.width == s.frame.w && size.height == s.frame.h && pos.is_some_and(|p| p.x == s.frame.x && p.y == s.frame.y);
        if !ok && s.geom_fixes < 4 {
            s.geom_fixes += 1;
            place_overlay(w, &s.frame);
        }
    }

    fn layer_do(&mut self, f: impl FnOnce(&mut Layer, &Ctx) -> Region) {
        let (Some(s), Some(g)) = (self.session.as_mut(), self.gfx.as_mut()) else {
            return;
        };
        let Sel::Done(_) = s.sel else { return };
        let Some(layer) = s.layer.as_mut() else {
            return;
        };
        let cx = Ctx { frame: &s.frame, origin: layer.origin, text: self.text.as_deref(), shaper: self.shaper.as_deref(), scale: s.scale };
        let region = f(layer, &cx);
        g.update_layer(region, layer.region_bytes(region));
        self.request_redraw();
    }

    fn layer_query<R>(&self, f: impl FnOnce(&Layer, &Ctx) -> R) -> Option<R> {
        let s = self.session.as_ref()?;
        let layer = s.layer.as_ref()?;
        let cx = Ctx { frame: &s.frame, origin: layer.origin, text: self.text.as_deref(), shaper: self.shaper.as_deref(), scale: s.scale };
        Some(f(layer, &cx))
    }

    fn settle_toolbar(&mut self) {
        let Some(t) = self.session.as_mut().and_then(|s| s.tb.as_mut()) else { return };
        if t.pressed.is_none() && t.hover.is_none() {
            return;
        }
        let now = Instant::now();
        t.set_press(None, now);
        t.set_hover(None, now);
        self.rerender_ui();
    }

    fn glide_marks(&self, groups: &[u8]) -> GlideMarks {
        let s = self.session.as_ref()?;
        let now = Instant::now();
        Some((s.pill_pos()?, groups.iter().filter_map(|g| Some((*g, s.shown_rect(*g, now)?))).collect()))
    }

    fn start_glides(&mut self, marks: GlideMarks, same_panel: bool) {
        let Some((pill, marks)) = marks else { return };
        let Some(s) = self.session.as_mut() else { return };
        if s.pill_pos() != Some(pill) {
            s.glides.clear();
            return;
        }
        let near = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.5);
        let tool_moved = !same_panel && marks.iter().any(|(g, from)| *g == 0 && s.active_rect(0).is_some_and(|to| !near(*from, to)));
        if tool_moved {
            s.glides.retain(|x| x.group == 0);
        }
        let now = Instant::now();
        for (g, from) in marks {
            if tool_moved && g != 0 {
                continue;
            }
            let Some(to) = s.active_rect(g) else {
                s.glides.retain(|x| x.group != g);
                continue;
            };
            if near(from, to) {
                continue;
            }
            let mut tween = Tween::at(0.0);
            tween.retarget(1.0, now, GLIDE_MS, EASE_GLIDE);
            s.glides.retain(|x| x.group != g);
            s.glides.push(Glide { group: g, from, tween });
        }
        self.rerender_ui();
    }

    fn sync_tool_to_selection(&mut self) {
        let marks = self.glide_marks(&[0, 1, 2, 3]);
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(a) = s.layer.as_ref().and_then(|l| l.selected()) else {
            return;
        };
        let tool = a.tool();
        let look = a.look(&s.styles[tool.index()], s.scale);
        s.styles[tool.index()] = look;
        s.slider_t = None;
        s.strength_t = None;
        let changed = s.tool != Some(tool);
        s.tool = Some(tool);
        let same_panel = !changed || self.place_toolbar();
        self.start_glides(marks, same_panel);
        self.rerender_ui();
    }

    fn restyle_selected(&mut self) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        let Some(tool) = s.tool else { return };
        let st = s.styles[tool.index()];
        self.layer_do(|l, cx| if l.selected().is_some_and(|a| a.tool() == tool) { l.restyle_selected(&st, cx.scale, cx).unwrap_or([0; 4]) } else { [0; 4] });
    }

    fn edit_move(&mut self, shift: bool) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let p = s.clamp_to_layer(self.cursor);
        let sc = s.scale;
        let grab = s.edit.as_ref().map_or((0.0, 0.0), |e| e.grab);
        let held = s.clamp_to_layer((self.cursor.0 + grab.0, self.cursor.1 + grab.1));
        let Some(e) = s.edit.as_mut() else { return };
        if !e.lifted && e.handle.is_none() && (p.0 - e.start.0).hypot(p.1 - e.start.1) < 3.0 * sc {
            return;
        }
        let first = !e.lifted;
        e.lifted = true;
        let (handle, start, orig) = (e.handle, e.start, e.orig.clone());
        if first {
            self.layer_do(|l, cx| l.begin_edit(cx).map_or([0; 4], |(_, r)| r));
        }
        let next = match handle {
            None => {
                let mut a = orig;
                a.translate(p.0 - start.0, p.1 - start.1);
                a
            }
            Some(h) => self.layer_query(|_, cx| orig.dragged(h, held, shift, cx)).unwrap_or(orig),
        };
        self.layer_do(|l, cx| l.set_live(Some(next), cx));
    }

    fn finish_edit(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(e) = s.edit.take() else { return };
        if !e.lifted {
            return;
        }
        let changed = s.layer.as_ref().and_then(|l| l.live.as_ref()).is_some_and(|a| *a != e.orig);
        self.layer_do(|l, cx| l.end_edit(changed, cx));
        self.rerender_ui();
    }

    fn poll_shaper(&mut self, block: bool) {
        if self.shaper.is_some() {
            return;
        }
        let job = self.shaper_job.get_or_insert_with(|| std::thread::spawn(FontSystem::new));
        if (block || job.is_finished())
            && let Some(job) = self.shaper_job.take()
            && let Ok(fs) = job.join()
        {
            self.shaper = Some(Rc::new(RefCell::new(Shaper::new(fs))));
        }
    }

    fn rerender_ui(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.ui_dirty = true;
        }
        self.request_redraw();
    }

    fn sync_stroke_size(&mut self) {
        self.rerender_ui();
        if let Some(s) = self.session.as_mut()
            && s.editing
            && s.tool == Some(Tool::Text)
        {
            let size = text_size(s.styles[Tool::Text.index()].width, s.scale);
            if s.layer.as_mut().is_some_and(|l| l.set_live_size(size)) {
                self.layer_do(Layer::refresh);
                self.update_ime_area();
            }
        }
        self.restyle_selected();
    }

    fn finalize_selection(&mut self) {
        let (Some(s), Some(g)) = (self.session.as_mut(), self.gfx.as_mut()) else {
            return;
        };
        let Sel::Dragging { from, to } = s.sel else {
            return;
        };
        let (fw, fh) = (s.frame.w as f32, s.frame.h as f32);
        let r = rect_of(from, to, fw, fh);
        let r = [r[0].floor(), r[1].floor(), r[2].ceil().min(fw), r[3].ceil().min(fh)];
        let (w, h) = ((r[2] - r[0]) as u32, (r[3] - r[1]) as u32);
        if s.record {
            if w >= 16 && h >= 16 {
                let area = [s.frame.x + r[0] as i32, s.frame.y + r[1] as i32, w as i32, h as i32];
                self.begin_recording(area);
            } else {
                s.sel = Sel::None;
                self.request_redraw();
            }
            return;
        }
        let (lw, lh) = (s.frame.w, s.frame.h);
        let layer = if w >= 3 && h >= 3 { Layer::new(lw, lh, (0, 0)) } else { None };
        let Some(layer) = layer else {
            s.sel = Sel::None;
            self.request_redraw();
            return;
        };
        s.sel = Sel::Done(r);
        s.layer = Some(layer);
        g.set_layer(lw, lh, (0.0, 0.0));

        self.place_toolbar();
        if self.session.as_ref().is_some_and(|s| s.copy_on_select) {
            self.copy_selection();
        }
    }

    fn place_toolbar(&mut self) -> bool {
        let (Some(s), Some(g)) = (self.session.as_mut(), self.gfx.as_mut()) else {
            return false;
        };
        let Sel::Done(r) = s.sel else { return false };
        let (fw, fh) = (s.frame.w as f32, s.frame.h as f32);
        let (center_x, center_y) = ((r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0);
        let [mx0, my0, mx1, my1] = self
            .window
            .as_ref()
            .and_then(|w| {
                w.available_monitors().find_map(|m| {
                    let (p, sz) = (m.position(), m.size());
                    let b = [(p.x - s.frame.x) as f32, (p.y - s.frame.y) as f32, sz.width as f32, sz.height as f32];
                    settings::rect_contains(b, center_x, center_y).then_some([b[0], b[1], b[0] + b[2], b[1] + b[3]])
                })
            })
            .unwrap_or([0.0, 0.0, fw, fh]);
        let (tb, origin) = {
            let gap = 8.0 * s.scale;
            let mut tb = Toolbar::new(s.scale, s.tool, false);
            let (total_w, total_h) = (tb.w as f32 - 2.0 * tb.margin, tb.h as f32 - 2.0 * tb.margin);
            let x = (r[2] - tb.pill[2]).min(mx1 - total_w).max(mx0);
            let mut y = r[3] + gap;
            if y + total_h > my1 {
                tb = Toolbar::new(s.scale, s.tool, true);
                y = r[1] - gap - total_h;
                if y < my0 {
                    y = (r[3].min(my1) - gap - total_h).max(my0);
                }
            }
            let m = tb.margin;
            (tb, ((x - m).round(), (y - m).round()))
        };
        let same = s.tb.as_ref().is_some_and(|o| o.origin == origin && o.tb.w == tb.w && o.tb.h == tb.h && o.tb.pill == tb.pill && o.tb.opt_pill == tb.opt_pill && o.tb.items == tb.items);
        if same {
            self.rerender_ui();
            return true;
        }
        let Some(pix) = Pixmap::new(tb.w, tb.h) else { return false };
        g.set_ui(tb.w, tb.h, origin, tb.pill, tb.opt_pill);
        let old = s.tb.take();
        let kept = |i: usize| old.as_ref().filter(|o| o.tb.items.get(i) == tb.items.get(i));
        let fx = (0..tb.items.len()).map(|i| kept(i).and_then(|o| o.fx.get(i).copied()).unwrap_or(ItemFx { hover: Tween::at(0.0), press: Tween::at(0.0), press_ms: PRESS_IN_MS })).collect();
        let hover = old.as_ref().and_then(|o| o.hover).filter(|i| kept(*i).is_some());
        let pressed = old.as_ref().and_then(|o| o.pressed).filter(|i| kept(*i).is_some());
        s.tb = Some(TbState { tb, pix, origin, hover, fx, pressed, held_in: pressed.is_some() });
        self.rerender_ui();
        false
    }

    fn clear_selection(&mut self) {
        self.cancel_text();
        if let (Some(s), Some(g)) = (self.session.as_mut(), self.gfx.as_mut()) {
            (s.sel, s.layer, s.tb, s.tool, s.dragging, s.adjust, s.edit) = (Sel::None, None, None, None, false, None, None);
            s.cur_icon = CursorIcon::Crosshair;
            s.hover = snap::pick(&s.windows, self.cursor);
            g.clear_layer();
            g.clear_ui();
        }
        if let Some(w) = &self.window {
            w.set_cursor(CursorIcon::Crosshair);
        }
        self.request_redraw();
    }

    fn frame_cursor(&self) -> Option<(f32, f32)> {
        let s = self.session.as_ref()?;
        let b = s.layer_reach()?;
        Some((self.cursor.0.clamp(b[0], b[2]), self.cursor.1.clamp(b[1], b[3])))
    }

    fn start_annot(&mut self) {
        self.finish_text();
        self.layer_do(Layer::deselect);
        let Some(p) = self.frame_cursor() else { return };
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(tool) = s.tool else { return };
        let style = s.styles[tool.index()];
        let (color, level, sc) = (style.rgb(), style.width as f32, s.scale);
        let (width, fill, dash) = (level * sc, style.fill, style.dash != 0);
        let annot = match tool {
            Tool::Rect => Annot::Rect { a: p, b: p, color, width, fill, dash },
            Tool::Ellipse => Annot::Ellipse { a: p, b: p, color, width, fill, dash },
            Tool::Arrow => Annot::Arrow { a: p, b: p, color, width, style: style.arrow, dash },
            Tool::Pen => Annot::Pen { pts: vec![p], color, width, dash },
            Tool::Marker => Annot::Marker { pts: vec![p], color, width },
            Tool::Mosaic => {
                let (blur, block) = (style.mosaic == 1, annot::mosaic_block(style.strength as f32, sc));
                let (pts, brush) = if fill == 0 { (vec![p], annot::brush_diameter(level, sc)) } else { (Vec::new(), 0.0) };
                Annot::Mosaic { a: p, b: p, pts, brush, blur, block }
            }
            Tool::Eraser => {
                s.dragging = true;
                self.layer_do(|l, cx| l.erase_at(p, (3.0 + 1.2 * level) * sc, cx).unwrap_or([0; 4]));
                self.rerender_ui();
                return;
            }
            Tool::Number => {
                let n = s.layer.as_ref().map_or(1, |l| l.next_number());
                let radius = annot::number_radius(level, sc);
                self.layer_do(|l, cx| l.commit(Annot::Number { pos: p, n, color, radius }, cx));
                self.rerender_ui();
                return;
            }
            Tool::Text => {
                self.finish_text();
                self.poll_shaper(true);
                let Some(s) = self.session.as_mut() else {
                    return;
                };
                let (size, bold) = (text_size(style.width, sc), style.bold != 0);
                s.editing = true;
                let pos = (p.0, p.1 - size * 0.7);
                if let Some(w) = &self.window {
                    w.set_ime_allowed(true);
                }
                let text = Annot::Text { pos, text: String::new(), preedit: String::new(), color, size, bold, caret: Some(0) };
                self.layer_do(|l, cx| l.set_live(Some(text), cx));
                self.update_ime_area();
                return;
            }
        };
        s.dragging = true;
        self.layer_do(|l, cx| l.set_live(Some(annot), cx));
    }

    fn end_text_edit(&mut self) -> bool {
        let Some(s) = self.session.as_mut().filter(|s| s.editing) else {
            return false;
        };
        s.editing = false;
        if let Some(w) = &self.window {
            w.set_ime_allowed(false);
        }
        true
    }

    fn finish_text(&mut self) {
        if !self.end_text_edit() {
            return;
        }
        let live = self.session.as_mut().and_then(|s| s.layer.as_mut()).and_then(|l| l.live.take());
        match live {
            Some(Annot::Text { pos, text, color, size, bold, .. }) if !text.trim().is_empty() => {
                self.layer_do(|l, cx| l.commit(Annot::Text { pos, text, preedit: String::new(), color, size, bold, caret: None }, cx));
            }
            _ => self.layer_do(|l, cx| l.set_live(None, cx)),
        }
        self.rerender_ui();
    }

    fn cancel_text(&mut self) {
        if self.end_text_edit() {
            self.layer_do(|l, cx| l.set_live(None, cx));
        }
    }

    fn type_text(&mut self, input: &str) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(l) = s.layer.as_mut() else { return };
        if let Some(t) = l.live_text_mut() {
            t.extend(input.chars().filter(|c| !c.is_control()));
            l.set_live_preedit(String::new(), None);
            self.layer_do(Layer::refresh);
            self.update_ime_area();
        }
    }

    fn update_ime_area(&mut self) {
        let (Some(w), Some(s), Some(sh)) = (&self.window, &self.session, &self.shaper) else {
            return;
        };
        let Some(Annot::Text { pos, text, preedit, size, bold, caret, .. }) = s.layer.as_ref().and_then(|l| l.live.as_ref()) else {
            return;
        };
        let (dx, dy) = sh.borrow_mut().layout(text, preedit, *size, *bold).cursor(caret.unwrap_or(preedit.len()));
        w.set_ime_cursor_area(PhysicalPosition::new(pos.0 + dx, pos.1 + dy + (size * 1.3).ceil()), PhysicalSize::new(10u32, 20u32));
    }

    fn remember_styles(&mut self) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        if !self.config.remember_colors {
            return;
        }
        let mut styles = s.styles;
        if let Some((t, color, custom)) = s.picking
            && let Some(st) = styles.get_mut(t)
        {
            st.color = color;
            st.custom = custom;
        }
        let base = Style::default();
        let (base_c, base_o) = (config::color_string(base.color, base.custom), config::options_string(&base));
        let mut changed = false;
        for ((st, c), o) in styles.iter().zip(&mut self.config.colors).zip(&mut self.config.options) {
            for (slot, v, base) in [(c, config::color_string(st.color, st.custom), &base_c), (o, config::options_string(st), &base_o)] {
                let v = if v == *base { String::new() } else { v };
                if *slot != v {
                    *slot = v;
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.config.save();
        }
    }

    fn on_item(&mut self, item: Item) {
        match item {
            Item::Tool(t) => {
                self.finish_text();
                self.layer_do(Layer::deselect);
                if t == Tool::Text {
                    self.poll_shaper(false);
                }
                let marks = self.glide_marks(&[0, 1, 2, 3]);
                if let Some(s) = self.session.as_mut() {
                    s.tool = if s.tool == Some(t) { None } else { Some(t) };
                }
                let same_panel = self.place_toolbar();
                self.start_glides(marks, same_panel);
            }
            Item::Swatch(i) => {
                if let Some(s) = self.session.as_mut() {
                    if let Some(t) = s.tool {
                        let st = &mut s.styles[t.index()];
                        (st.color, st.custom) = (i, None);
                    }
                    if let Some(l) = s.layer.as_mut() {
                        l.set_live_color(PALETTE[i]);
                    }
                }
                self.refresh_style();
            }
            Item::CustomColor => {
                if let Some(text) = self.text.clone()
                    && let Some(s) = self.session.as_mut()
                    && let (Some(t), Some(tool)) = (s.tb.as_ref(), s.tool)
                    && let Some(r) = t.tb.items.iter().find(|(i, _)| *i == Item::CustomColor).map(|(_, r)| *r)
                {
                    let style = s.styles[tool.index()];
                    let at = ((s.frame.x as f32 + t.origin.0 + r[0]).round() as i32, (s.frame.y as f32 + t.origin.1 + r[1] + r[3] + 8.0 * s.scale).round() as i32);
                    let (ti, col, cust) = (tool.index(), style.color, style.custom);
                    let proxy = self.proxy.clone();
                    picker::show(at, style.rgb(), s.scale, s.dark, text, move |rgb, pick| {
                        let ev = if pick == picker::Pick::Cancel { (cust, true) } else { (Some(rgb), pick == picker::Pick::Commit) };
                        let _ = proxy.send_event(UserEvent::PickColor(ti, col, ev.0, ev.1));
                    });
                    if picker::is_open() {
                        s.picking = Some((ti, col, cust));
                    }
                }
            }
            Item::Fill(_) | Item::ArrowStyle(_) | Item::Dash | Item::MosaicKind(_) | Item::MosaicShape(_) | Item::Bold => {
                let marks = toolbar::group(item).and_then(|g| self.glide_marks(&[g]));
                if let Some(s) = self.session.as_mut()
                    && let Some(t) = s.tool
                {
                    let st = &mut s.styles[t.index()];
                    match item {
                        Item::Fill(v) => st.fill = v,
                        Item::ArrowStyle(v) => st.arrow = v,
                        Item::Dash if st.uses_dash(t) => st.dash = 1 - st.dash,
                        Item::MosaicKind(v) => st.mosaic = v,
                        Item::MosaicShape(v) => st.fill = v,
                        Item::Bold => st.bold = 1 - st.bold,
                        _ => {}
                    }
                    let bold = st.bold != 0;
                    if let Some(l) = s.layer.as_mut() {
                        l.set_live_bold(bold);
                    }
                }
                self.refresh_style();
                self.update_ime_area();
                self.start_glides(marks, true);
            }
            Item::Slider | Item::Strength => {}
            Item::Reset => {
                self.finish_text();
                self.layer_do(Layer::deselect);
                picker::dismiss_silently();
                let marks = self.glide_marks(&[1, 2, 3]);
                if let Some(s) = self.session.as_mut() {
                    s.styles = [Style::default(); 9];
                    (s.picking, s.slider_t, s.strength_t) = (None, None, None);
                    if let Some(l) = s.layer.as_mut() {
                        l.set_live_color(Style::default().rgb());
                        l.set_live_bold(false);
                    }
                }
                self.layer_do(Layer::refresh);
                self.rerender_ui();
                self.start_glides(marks, true);
            }
            Item::Undo => self.history_op(Layer::undo),
            Item::Redo => self.history_op(Layer::redo),
            Item::Pin => {
                if let Some((w, h, rgba)) = self.selection_pixels() {
                    if !pin::size_ok(w, h) {
                        beep();
                    } else if let Some(s) = self.session.as_ref()
                        && let Sel::Done(r) = s.sel
                    {
                        self.pending_pins.push(PendingPin { rgba, w, h, place: pin::Place::At(s.frame.x + r[0] as i32, s.frame.y + r[1] as i32) });
                        self.end_capture();
                    }
                }
            }
            Item::Save => self.save_selection(),
            Item::Close => self.end_capture(),
            Item::Confirm => self.copy_selection(),
        }
    }

    fn selection_pixels(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        self.finish_edit();
        self.finish_stroke();
        self.finish_text();
        let s = self.session.as_ref()?;
        let Sel::Done(r) = s.sel else { return None };
        let (w, h, mut px) = s.frame.crop_rgba(r[0] as u32, r[1] as u32, r[2] as u32, r[3] as u32);
        if w == 0 || h == 0 {
            return None;
        }
        if let Some(l) = &s.layer {
            l.composite_over_at(&mut px, w as usize, h as usize, (r[0] as i32 - l.origin.0, r[1] as i32 - l.origin.1));
        }
        Some((w, h, px))
    }

    fn copy_selection(&mut self) {
        let Some((w, h, px)) = self.selection_pixels() else {
            return;
        };
        let (x, y) = match self.session.as_ref() {
            Some(s) => match s.sel {
                Sel::Done(r) => (s.frame.x + r[0] as i32, s.frame.y + r[1] as i32),
                _ => (0, 0),
            },
            None => (0, 0),
        };
        let proxy = self.proxy.clone();
        let owner = self.window.clone();
        self.end_capture();
        std::thread::spawn(move || {
            let Err(e) = app_pins::put_picture_on_clipboard(owner.as_deref(), w, h, &px) else {
                return;
            };
            beep();
            let pinned = if pin::size_ok(w, h) {
                proxy.send_event(UserEvent::CopyFailed(PendingPin { rgba: px, w, h, place: pin::Place::At(x, y) })).is_ok()
            } else {
                drop(px);
                false
            };
            let outcome = if pinned { "It's pinned on the screen, so you can copy or save it from there." } else { "The screenshot was not kept." };
            convert::message_box(&format!("Snipping couldn't copy the screenshot to the clipboard.\n\n{}.\n\n{outcome}", sentence(e)));
        });
    }

    fn save_selection(&mut self) {
        let Some((w, h, px)) = self.selection_pixels() else {
            return;
        };
        let stem = config::expand_name(&self.config.file_name, &config::now_stamp());
        let params = self.config.output_params();
        let ext = params.kind.ext();
        let target = if self.config.auto_save {
            SaveTarget::Folder { dir: self.config.save_dir.clone(), stem }
        } else {
            if self.pending_save.is_some() {
                return;
            }
            self.save_seq += 1;
            let id = self.save_seq;
            let owner = self.window.as_ref().and_then(|w| hwnd_of(w)).map(|h| h.0 as isize);
            let proxy = self.proxy.clone();
            let label = params.kind.label();
            let dialog = dialogs::new_token();
            self.pending_save = Some(PendingSave { id, dialog, params, w, h, px });
            self.save_redraw_until = None;
            self.request_redraw();
            if std::thread::Builder::new().name("save-dialog".into()).spawn(move || {
                let owner = owner.map(|v| HWND(v as *mut c_void));
                let ready_proxy = proxy.clone();
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    dialogs::save_formats_token_ready(dialog, owner, &stem, &[(label, ext)], move || {
                        let _ = ready_proxy.send_event(UserEvent::SaveReady(id));
                    })
                    .map_err(|e| format!("{e:#}"))
                }))
                .unwrap_or_else(|_| Err("the save dialog closed unexpectedly".to_string()));
                let _ = proxy.send_event(UserEvent::SaveChosen(id, res));
            }).is_err() {
                self.pending_save = None;
                beep();
                self.pulse_save();
            }
            return;
        };
        self.write_shot(target, params, w, h, px);
    }

    fn redraw(&mut self) {
        let now = Instant::now();
        let pulsing = self.pending_save.is_some() || self.save_redraw_until.is_some_and(|until| now < until);
        if !pulsing {
            self.save_redraw_until = None;
        }
        if let (Some(s), Some(g)) = (self.session.as_mut(), self.gfx.as_mut())
            && std::mem::take(&mut s.ui_dirty)
        {
            let live: Vec<bool> = s.glides.iter().map(|x| !x.tween.done(now, GLIDE_MS) && s.active_rect(x.group).is_some()).collect();
            let mut keep = live.into_iter();
            s.glides.retain(|_| keep.next().unwrap_or(false));
            let origin = s.tb.as_ref().map_or((0.0, 0.0), |t| t.origin);
            let glide = s
                .glides
                .iter()
                .filter_map(|x| s.shown_rect(x.group, now).map(|r| (x.group, [r[0] - origin.0, r[1] - origin.1, r[2], r[3]])))
                .collect();
            if let Some(t) = s.tb.as_mut() {
                let style = s.tool.map_or(Style::default(), |t| s.styles[t.index()]);
                let val = |tw: &Tween, ms| tw.value(now, ms, EASE_OUT).clamp(0.0, 1.0);
                let st = UiState {
                    tool: s.tool,
                    style,
                    can_undo: s.layer.as_ref().is_some_and(|l| l.can_undo()),
                    can_redo: s.layer.as_ref().is_some_and(|l| l.can_redo()),
                    knob: s.slider_t.filter(|t| 1 + (t * 11.0).round() as u32 == style.width),
                    knob2: s.strength_t.filter(|t| 1 + (t * 11.0).round() as u32 == style.strength as u32),
                    dark: s.dark,
                    glide,
                    fx: t.fx.iter().map(|f| [val(&f.hover, HOVER_MS), val(&f.press, f.press_ms)]).collect(),
                };
                t.tb.draw(&mut t.pix, t.hover, &st);
                g.update_ui(t.pix.data());
            }
        }
        if let (Some(s), Some(g)) = (self.session.as_ref(), self.gfx.as_mut()) {
            if matches!(s.sel, Sel::None | Sel::Dragging { .. }) {
                let (rgb, (px, py)) = s.cursor_rgb(self.cursor);
                let gpu = loupe::layout(self.cursor, (s.frame.w as f32, s.frame.h as f32), s.scale);
                let (scr, bold) = ((s.frame.x + px, s.frame.y + py), self.ui_bold.as_deref());
                let info = self.text.as_deref().and_then(|t| {
                    self.loupe_info.render(t, bold, &gpu, scr, rgb, s.hex_mode, s.color_copied, s.dark, s.scale)
                });
                g.set_loupe(Some(gpu), info);
            } else {
                g.set_loupe(None, None);
                self.loupe_info.reset();
            }
            g.set_handles(if matches!(s.sel, Sel::Done(_)) { 4.5 * s.scale } else { 0.0 });
            g.set_light(!s.dark);
        }
        let selection = self.session.as_ref().and_then(|s| {
            let rect = match s.sel {
                Sel::None => s.hover,
                Sel::Dragging { from, to } => Some(match s.press_hover {
                    Some(r) if is_click(from, to) => r,
                    _ => rect_of(from, to, s.frame.w as f32, s.frame.h as f32),
                }),
                Sel::Done(r) => Some(r),
            }?;
            Some((rect, &s.frame))
        });
        let retry = self.gfx.as_mut().is_some_and(|g| g.draw(selection));
        if self.gfx.as_ref().is_some_and(|g| g.is_lost()) {
            let kept = self.pending_save.take();
            self.gfx = None;
            self.end_capture();
            self.pending_save = kept;
            beep();
            return;
        }
        if retry && self.redraw_retries < 5 {
            self.redraw_retries += 1;
            self.request_redraw();
        } else {
            self.redraw_retries = 0;
            let gliding = self.session.as_mut().is_some_and(|s| {
                let fx = |t: &TbState| t.fx.iter().any(|f| !f.hover.done(now, HOVER_MS) || !f.press.done(now, f.press_ms));
                let busy = !s.glides.is_empty() || s.tb.as_ref().is_some_and(fx);
                s.ui_dirty |= busy;
                busy
            });
            if pulsing || gliding || self.gfx.as_ref().is_some_and(|g| g.ui_animating()) {
                self.request_redraw();
            }
        }
    }

    fn on_move(&mut self) {
        let cursor = self.cursor;
        let shift = self.mods.shift_key();
        let (text, shaper, ctrl) = (self.text.as_deref(), self.shaper.as_deref(), self.mods.control_key());
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if let Some(idx) = s.slider_drag {
            s.apply_slider(idx, cursor.0);
            self.sync_stroke_size();
            return;
        }
        if s.edit.is_some() {
            self.edit_move(shift);
            return;
        }
        if let Some(adj) = s.adjust {
            let (fw, fh) = (s.frame.w as f32, s.frame.h as f32);
            let [x0, y0, x1, y1] = adj.start;
            let (mut dx, mut dy) = ((cursor.0 - adj.press.0).round(), (cursor.1 - adj.press.1).round());
            let r = if adj.grip.is_move() {
                dx = dx.clamp(-x0, fw - x1);
                dy = dy.clamp(-y0, fh - y1);
                [x0 + dx, y0 + dy, x1 + dx, y1 + dy]
            } else {
                    let mv = |on, v: f32, d: f32, lo, hi| if on { (v + d).clamp(lo, hi) } else { v };
                    let g = adj.grip;
                    [mv(g.l, x0, dx, 0.0, x1 - MIN_SEL), mv(g.t, y0, dy, 0.0, y1 - MIN_SEL), mv(g.r, x1, dx, x0 + MIN_SEL, fw), mv(g.b, y1, dy, y0 + MIN_SEL, fh)]
            };
            if r != adj.start && s.tb.is_some() {
                s.tb = None;
                if let Some(g) = self.gfx.as_mut() {
                    g.hide_ui();
                }
            }
            s.sel = Sel::Done(r);
            self.request_redraw();
            return;
        }
        match s.sel {
            Sel::Dragging { from, .. } => {
                s.sel = Sel::Dragging { from, to: cursor };
                s.color_copied = false;
                self.request_redraw();
            }
            Sel::Done(_) if s.dragging => {
                let p = s.clamp_to_layer(cursor);
                if s.tool == Some(Tool::Eraser) {
                    let tol = (3.0 + 1.2 * s.styles[Tool::Eraser.index()].width as f32) * s.scale;
                    self.layer_do(|l, cx| l.erase_at(p, tol, cx).unwrap_or([0; 4]));
                    self.rerender_ui();
                    return;
                }
                if let Some(a) = s.layer.as_mut().and_then(|l| l.live.as_mut()) {
                    a.set_end(p, shift);
                }
                self.layer_do(Layer::refresh);
            }
            Sel::Done(r) => {
                let Some(t) = s.tb.as_mut() else { return };
                let (lx, ly) = (cursor.0 - t.origin.0, cursor.1 - t.origin.1);
                let hover = t.tb.hit(lx, ly);
                let over = t.tb.in_pill(lx, ly);
                let now = Instant::now();
                let mut changed = hover != t.hover;
                t.set_hover(hover, now);
                if let Some(p) = t.pressed {
                    let inside = t.hover == Some(p);
                    if inside != t.held_in {
                        t.held_in = inside;
                        if let Some(fx) = t.fx.get_mut(p) {
                            let (to, ms) = if inside { (1.0, PRESS_IN_MS) } else { (0.0, PRESS_OUT_MS) };
                            fx.press.retarget(to, now, ms, EASE_OUT);
                            fx.press_ms = ms;
                        }
                        changed = true;
                    }
                }
                let icon = if over {
                    CursorIcon::Default
                } else {
                    let (grip, handle, body) = s.hit_sel(r, cursor, ctrl, text, shaper);
                    if let Some(h) = handle {
                        if matches!(s.layer.as_ref().and_then(|l| l.selected()), Some(Annot::Arrow { .. })) {
                            CursorIcon::Crosshair
                        } else {
                            match h {
                                0 | 4 => CursorIcon::NwseResize,
                                2 | 6 => CursorIcon::NeswResize,
                                1 | 5 => CursorIcon::NsResize,
                                _ => CursorIcon::EwResize,
                            }
                        }
                    } else if let Some(g) = grip.filter(|g| !g.is_move()) {
                        g.icon()
                    } else if body {
                        CursorIcon::Move
                    } else {
                        grip.map_or(CursorIcon::Crosshair, Grip::icon)
                    }
                };
                if icon != s.cur_icon {
                    s.cur_icon = icon;
                    if let Some(w) = &self.window {
                        w.set_cursor(icon);
                    }
                }
                if changed {
                    self.rerender_ui();
                }
            }
            Sel::None => {
                s.hover = snap::pick(&s.windows, cursor);
                s.color_copied = false;
                self.request_redraw();
            }
        }
    }

    fn on_press(&mut self) {
        enum Action {
            Item(usize, Item),
            Swallow,
            Annot,
            Edit(Option<usize>),
            Copy,
            NewSel,
            Grab(Grip),
        }
        let (text, shaper) = (self.text.as_deref(), self.shaper.as_deref());
        let (cursor, ctrl) = (self.cursor, self.mods.control_key());
        let action = {
            let Some(s) = self.session.as_mut() else {
                return;
            };
            let now = Instant::now();
            let window = Duration::from_millis(unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() } as u64);
            let near = (cursor.0 - s.last_press_pos.0).abs() <= 6.0 && (cursor.1 - s.last_press_pos.1).abs() <= 6.0;
            let dbl = near && s.last_press.is_some_and(|t| now - t < window);
            s.last_press = Some(now);
            s.last_press_pos = cursor;
            match s.sel {
                Sel::Done(r) => {
                    let on_pill = s.tb.as_ref().and_then(|t| {
                        let (lx, ly) = (cursor.0 - t.origin.0, cursor.1 - t.origin.1);
                        t.tb.in_pill(lx, ly).then(|| t.tb.hit(lx, ly).map(|i| (i, t.tb.items[i].0)))
                    });
                    match on_pill {
                        Some(Some((i, item))) => Action::Item(i, item),
                        Some(None) => Action::Swallow,
                        None => {
                            let (grip, handle, body) = s.hit_sel(r, cursor, ctrl, text, shaper);
                            match (handle, grip, body) {
                                (Some(_), _, _) => Action::Edit(handle),
                                (_, Some(g), _) if !g.is_move() => Action::Grab(g),
                                (_, _, true) => Action::Edit(None),
                                (_, Some(g), _) if g.is_move() && dbl => Action::Copy,
                                (_, Some(g), _) => Action::Grab(g),
                                _ if s.tool.is_some() => Action::Annot,
                                _ => Action::NewSel,
                            }
                        }
                    }
                }
                _ => Action::NewSel,
            }
        };
        match action {
            Action::Item(i, Item::Slider | Item::Strength) => {
                if let Some(s) = self.session.as_mut() {
                    s.slider_drag = Some(i);
                    s.apply_slider(i, cursor.0);
                }
                self.sync_stroke_size();
            }
            Action::Item(i, _) => {
                if let Some(t) = self.session.as_mut().and_then(|s| s.tb.as_mut()) {
                    t.set_press(Some(i), Instant::now());
                }
                self.rerender_ui();
            }
            Action::Swallow => {}
            Action::Edit(handle) => {
                self.finish_text();
                let Some(p) = self.frame_cursor() else { return };
                if handle.is_none() {
                    let reach = PICK_REACH * self.session.as_ref().map_or(1.0, |s| s.scale);
                    self.layer_do(|l, cx| l.select_at(p, reach, cx).unwrap_or([0; 4]));
                }
                let orig = self.session.as_ref().and_then(|s| s.layer.as_ref()).and_then(|l| l.selected().cloned());
                let Some(orig) = orig else { return };
                let grab = handle.and_then(|h| self.layer_query(|_, cx| orig.handles(cx).nth(h).map(|c| (c.0 - p.0, c.1 - p.1)))).flatten().unwrap_or((0.0, 0.0));
                let Some(s) = self.session.as_mut() else {
                    return;
                };
                s.edit = Some(EditDrag { handle, start: p, orig, grab, lifted: false });
                self.sync_tool_to_selection();
            }
            Action::Annot => {
                if self.session.as_ref().is_some_and(|s| s.editing && s.tool != Some(Tool::Text)) {
                    self.finish_text();
                }
                self.start_annot();
            }
            Action::Copy => self.copy_selection(),
            Action::Grab(grip) => {
                self.finish_text();
                self.layer_do(Layer::deselect);
                if let Some(s) = self.session.as_mut()
                    && let Sel::Done(r) = s.sel
                {
                    s.adjust = Some(Adjust { grip, start: r, press: cursor });
                }
                self.request_redraw();
            }
            Action::NewSel => {
                self.finish_text();
                self.layer_do(Layer::deselect);
                self.clear_selection();
                if let Some(s) = self.session.as_mut() {
                    s.press_hover = s.hover;
                    s.sel = Sel::Dragging { from: cursor, to: cursor };
                }
            }
        }
    }

    fn on_release(&mut self) {
        let cursor = self.cursor;
        let released = self.session.as_mut().and_then(|s| s.tb.as_mut()).and_then(|t| {
            let p = t.pressed?;
            t.set_press(None, Instant::now());
            let hit = t.tb.hit(cursor.0 - t.origin.0, cursor.1 - t.origin.1);
            Some(t.tb.items.get(p).map(|x| x.0).filter(|_| hit == Some(p)))
        });
        if let Some(tap) = released {
            self.rerender_ui();
            if let Some(item) = tap {
                self.on_item(item);
                if item == Item::CustomColor {
                    self.settle_toolbar();
                }
            }
            return;
        }
        if self.session.as_mut().is_some_and(|s| s.slider_drag.take().is_some()) {
            return;
        }
        let (adjust, edit, dragging_sel) = match self.session.as_ref() {
            Some(s) => (s.adjust.is_some(), s.edit.is_some(), matches!(s.sel, Sel::Dragging { .. })),
            None => return,
        };
        if let Some(s) = self.session.as_mut()
            && let Sel::Dragging { from, to } = s.sel
            && is_click(from, to)
            && let Some(r) = s.press_hover.take()
        {
            s.sel = Sel::Dragging { from: (r[0], r[1]), to: (r[2], r[3]) };
        }
        if adjust {
            if let (Some(s), Some(_)) = (self.session.as_mut(), self.gfx.as_ref())
                && s.adjust.take().is_some()
                && matches!(s.sel, Sel::Done(_))
            {
                if s.tb.is_none() {
                    self.place_toolbar();
                }
                self.request_redraw();
            }
        } else if edit {
            self.finish_edit();
        } else if dragging_sel {
            self.finalize_selection();
        } else {
            self.finish_stroke();
        }
    }

    fn finish_stroke(&mut self) {
        let Some(s) = self.session.as_mut().filter(|s| s.dragging) else { return };
        s.dragging = false;
        if s.tool != Some(Tool::Eraser) {
            self.layer_do(Layer::finish_stroke);
        }
        self.rerender_ui();
    }

    fn on_key(&mut self, ev: &KeyEvent) {
        use NamedKey::*;
        if !matches!(&ev.logical_key, Key::Named(Shift | Control | Alt | AltGraph | Super | Meta)) {
            self.finish_edit();
        }
        let editing = self.session.as_ref().is_some_and(|s| s.editing);
        let ctrl = self.mods.control_key();
        if editing && !ctrl {
            match &ev.logical_key {
                Key::Named(Escape) => self.cancel_text(),
                Key::Named(Enter) => self.finish_text(),
                Key::Named(Backspace) => {
                    if let Some(t) = self.session.as_mut().and_then(|s| s.layer.as_mut()).and_then(|l| l.live_text_mut()) {
                        if let Some((i, _)) = t.grapheme_indices(true).next_back() {
                            t.truncate(i);
                        }
                        self.layer_do(Layer::refresh);
                        self.update_ime_area();
                    }
                }
                _ => {}
            }
            return;
        }
        let choosing = self.session.as_ref().is_some_and(|s| matches!(s.sel, Sel::None | Sel::Dragging { .. }));
        if choosing && !ctrl {
            match &ev.logical_key {
                Key::Named(Shift) if !ev.repeat => {
                    if let Some(s) = self.session.as_mut() {
                        s.hex_mode = !s.hex_mode;
                    }
                    self.request_redraw();
                    return;
                }
                _ if shortcut_letter(&ev.logical_key, &ev.physical_key) == Some('c') => {
                    if let Some(s) = self.session.as_mut() {
                        let (rgb, _) = s.cursor_rgb(self.cursor);
                        let text = loupe::color_text(rgb, s.hex_mode);
                        match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                            Ok(()) => s.color_copied = true,
                            Err(_) => beep(),
                        }
                        self.request_redraw();
                    }
                    return;
                }
                _ => {}
            }
        }
        match &ev.logical_key {
            Key::Named(Escape) => self.end_capture(),
            Key::Named(Enter) => self.copy_selection(),
            Key::Named(Delete | Backspace) => {
                self.layer_do(|l, cx| l.delete_selected(cx).unwrap_or([0; 4]));
                self.rerender_ui();
            }
            _ if ctrl => match shortcut_letter(&ev.logical_key, &ev.physical_key) {
                Some('c') => self.copy_selection(),
                Some('s') => self.save_selection(),
                Some('z') if !self.mods.shift_key() => self.on_item(Item::Undo),
                Some('z' | 'y') => self.on_item(Item::Redo),
                Some('t') => self.on_item(Item::Pin),
                _ => {}
            },
            _ => {}
        }
    }
}

static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

const TRAY_CHECKS: [Duration; 4] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(60)];

impl App {
    fn abort_capture_gpu(&mut self) {
        self.gfx_deadline = Some(Instant::now() + GPU_HOLD);
        if self.session.is_some() && self.gfx.as_ref().is_none_or(|g| g.is_lost()) {
            self.end_capture();
        }
        beep();
    }

    fn refresh_style(&mut self) {
        self.restyle_selected();
        self.layer_do(Layer::refresh);
        self.rerender_ui();
    }

    fn history_op(&mut self, op: fn(&mut Layer, &Ctx) -> Region) {
        self.finish_stroke();
        self.finish_text();
        self.layer_do(op);
        self.sync_tool_to_selection();
        self.rerender_ui();
    }
}

fn discard_recording(path: &Path) {
    if let Err(error) = record::discard(path) && !session::ending() {
        let text = format!("Snipping couldn't delete the recording.\n\n{}\n\n{error}", path.display());
        std::thread::spawn(move || convert::message_box(&text));
    }
}

fn record_failed(why: &str, hold: Option<DropEvent>) {
    beep();
    let text = if why.contains("Media Foundation is not available") {
        format!("Snipping can't record MP4 video.\n\n{}\n\nChoose GIF or WebP in the recording bar instead.", why.trim_start_matches("MP4: "))
    } else if why == record::NOTHING_RECORDED {
        return;
    } else {
        format!("Snipping couldn't record the screen, and nothing was saved.\n\n{}", sentence(why))
    };
    std::thread::spawn(move || {
        convert::message_box(&text);
        drop(hold);
    });
}

const PRIVACY_UNAVAILABLE: &str = "Snipping couldn't read its settings, so it can't tell which areas to hide. Nothing was captured.\n\nCheck the settings file for invalid privacy entries or close any program using it. Then try again or restart Snipping.";

fn privacy_unavailable(missing: Option<&Path>) {
    static UP: AtomicBool = AtomicBool::new(false);
    if let Some(up) = OneNotice::take(&UP) {
        let text = missing.map_or_else(|| PRIVACY_UNAVAILABLE.to_string(), |dir| {
            format!("Snipping couldn't find its settings folder, so it can't tell which areas to hide. Nothing was captured.\n\nMissing folder: {}\n\nReconnect the drive, or open Settings > General and choose another settings folder or select Reset. Then check the Privacy page.", dir.display())
        });
        std::thread::spawn(move || {
            convert::message_box(&text);
            drop(up);
        });
    }
}

struct OneNotice(&'static AtomicBool);

impl OneNotice {
    fn take(up: &'static AtomicBool) -> Option<OneNotice> {
        (!up.swap(true, AcqRel)).then(|| OneNotice(up))
    }
}

impl Drop for OneNotice {
    fn drop(&mut self) {
        self.0.store(false, Release);
    }
}

fn sentence(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn size_limit_text(ext: &str) -> String {
    let format = if ext == "webp" { "WebP" } else { "GIF" };
    format!(
        "The recording stopped because the {format} file reached the size limit of {} GB.\n\nEverything recorded until then is kept. For longer recordings, choose MP4, or a smaller region or scale.",
        recfmt::BUDGET_BYTES >> 30
    )
}

struct Unsaved {
    file: Mutex<Option<PathBuf>>,
    stem: String,
    save_dir: PathBuf,
    dialog: u64,
}

static UNSAVED: Mutex<Vec<Weak<Unsaved>>> = Mutex::new(Vec::new());

static RECORDING: AtomicBool = AtomicBool::new(false);

impl Unsaved {
    fn new(tmp: PathBuf, stem: String, save_dir: PathBuf) -> Arc<Unsaved> {
        let u = Arc::new(Unsaved { file: Mutex::new(Some(tmp)), stem, save_dir, dialog: dialogs::new_token() });
        let mut all = crate::par::lock(&UNSAVED);
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&u));
        u
    }
}

fn unsaved() -> Vec<Arc<Unsaved>> {
    crate::par::lock(&UNSAVED).iter().filter_map(Weak::upgrade).collect()
}

fn save_waiting() {
    for u in unsaved() {
        let mut file = match u.file.try_lock() {
            Ok(f) => f,
            Err(std::sync::TryLockError::WouldBlock) => continue,
            Err(std::sync::TryLockError::Poisoned(f)) => f.into_inner(),
        };
        let Some(tmp) = file.take() else { continue };
        dialogs::close_dialog(u.dialog);
        let ext = record::ext_of(&tmp);
        let dest = record::SaveDestination::automatic(&u.save_dir, &u.stem, ext).map_err(|e| e.to_string());
        let _ = store_recording(&tmp, dest, &u.stem, ext, true);
    }
}

fn recover_recordings(kept: Vec<PathBuf>, save_dir: &Path, template: &str) {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    for rec in kept {
        let Ok(meta) = std::fs::symlink_metadata(&rec) else { continue };
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            continue;
        }
        let ext = record::ext_of(&rec);
        let at = config::stamp_at(meta.last_write_time()).unwrap_or_else(config::now_stamp);
        let stem = config::expand_name(template, &at);
        let _ = store_recording(&rec, record::SaveDestination::automatic(save_dir, &stem, ext).map_err(|e| e.to_string()), &stem, ext, true);
    }
}

fn store_recording(tmp: &Path, dest: Result<record::SaveDestination, String>, stem: &str, ext: &str, quiet: bool) -> Option<String> {
    let mut rec = tmp.to_path_buf();
    let moved = dest.and_then(|p| record::move_file(&mut rec, &p).map_err(|e| format!("{}: {e}", p.path().display())));
    let Err(_) = moved else { return None };
    if !quiet && !session::ending() {
        beep();
    }
    Some(match record::SaveDestination::automatic(&config::default_save_dir(), stem, ext).and_then(|p| record::move_file(&mut rec, &p)) {
        Ok(p) => {
            format!("Snipping couldn't save the recording where you asked.\n\nIt was saved here instead:\n\n{}", p.display())
        }
        Err(_) => {
            let (kept, note) = match record::keep(&rec) {
                Ok(kept) => (kept, ""),
                Err(_) => (rec, "\n\nCopy it soon: Snipping clears such files out."),
            };
            format!("Snipping couldn't save the recording.\n\nIt is at:\n\n{}{note}", kept.display())
        }
    })
}

fn shortcut_letter(key: &Key, physical: &PhysicalKey) -> Option<char> {
    if let Key::Character(c) = key {
        let mut chars = c.chars();
        if let (Some(l), None) = (chars.next(), chars.next()) {
            if l.is_ascii_alphabetic() {
                return Some(l.to_ascii_lowercase());
            }
            if l.is_ascii_graphic() {
                return None;
            }
        }
    }
    match physical {
        PhysicalKey::Code(KeyCode::KeyC) => Some('c'),
        PhysicalKey::Code(KeyCode::KeyS) => Some('s'),
        PhysicalKey::Code(KeyCode::KeyT) => Some('t'),
        PhysicalKey::Code(KeyCode::KeyY) => Some('y'),
        PhysicalKey::Code(KeyCode::KeyZ) => Some('z'),
        _ => None,
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs =
            app_window_attributes().with_title("Snipping").with_decorations(false).with_resizable(false).with_visible(false).with_skip_taskbar(true).with_window_level(WindowLevel::AlwaysOnTop);
        let window = match el.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(_) => return el.exit(),
        };
        set_window_class_icon(&window);
        settings::set_dwm_attr(&window, DWMWA_TRANSITIONS_FORCEDISABLED, &1i32);
        self.window = Some(window);

        let failed = match GlobalHotKeyManager::new() {
            Ok(m) => {
                self.hotkey_mgr = Some(m);
                let proxy = self.proxy.clone();
                GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                    if e.state == HotKeyState::Pressed {
                        let _ = proxy.send_event(UserEvent::Hotkey(e.id));
                    }
                }));
                self.register_hotkeys()
            }
            Err(_) => Vec::new(),
        };

        use MenuAction::*;
        for (id, action) in [("tray.capture", Capture), ("tray.record", Record), ("tray.settings", Settings), ("tray.convert", Convert), ("tray.hide_pins", ToggleHidePins), ("tray.destroy_pins", DestroyAllPins), ("tray.quit", Quit)] {
            self.menu_actions.insert(MenuId::new(id), action);
        }
        let proxy = self.proxy.clone();
        let double_click = AtomicBool::new(false);
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| match e {
            TrayIconEvent::Click { button: TrayButton::Left, button_state: MouseButtonState::Up, .. } => {
                if !double_click.swap(false, Relaxed) {
                    let _ = proxy.send_event(UserEvent::Capture);
                }
            }
            TrayIconEvent::Click { button: TrayButton::Right, button_state: MouseButtonState::Up, position, .. } => {
                let _ = proxy.send_event(UserEvent::TrayMenu(position.x as i32, position.y as i32));
            }
            TrayIconEvent::DoubleClick { button: TrayButton::Left, .. } => double_click.store(true, Relaxed),
            TrayIconEvent::Move { .. } => {
                let hwnd = TRAY_HWND.load(Relaxed);
                if hwnd != 0 {
                    let _ = unsafe { KillTimer(Some(HWND(hwnd as *mut c_void)), 6007) };
                }
            }
            _ => {}
        }));
        self.tray_dark = theme::taskbar_is_dark();
        if let Ok(t) = TrayIconBuilder::new().with_tooltip("Snipping").with_icon(tray_icon(self.tray_dark)).build() {
            TRAY_HWND.store(t.window_handle() as isize, Relaxed);
            self.tray_check = Some((Instant::now() + TRAY_CHECKS[0], 0));
            self._tray = Some(t);
        }

        self.text = Text::load();
        self.ui_bold = Text::load_semibold();
        if !failed.is_empty() {
            self.open_settings(el, settings::HOTKEYS_TAB);
            if let Some(s) = self.settings.as_mut() {
                s.set_tab(settings::HOTKEYS_TAB);
            }
            self.warn_list(&failed);
        }

        self.convert_from_args(el);

        let _ = shell_menu::sync(self.config.shell_menu);
        mem::trim();
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        if !self.quitting
            && self.session.is_none()
            && (std::mem::take(&mut self.capture_warmup.startup_pending) || self.capture_warmup.retry_at.take_if(|&mut at| now >= at).is_some())
        {
            self.warm_up_gpu();
        }
        RECORDING.store(self.recorder.is_some() || !self.finishing.is_empty(), Release);
        self.flush_pins(el);
        if std::mem::take(&mut self.release_after_pins) && self.session.is_none() {
            self.release_gpu();
        }
        let mut wake = None::<Instant>;
        if let Some(deadline) = self.gfx_deadline.filter(|_| self.session.is_none()) {
            if Instant::now() >= deadline {
                self.gfx = None;
                self.gfx_deadline = None;
                self.shaper = None;
                self.shaper_job = None;
                mem::trim();
            } else {
                wake = Some(deadline);
            }
        }
        if self.quitting {
            self.quit_if_waiting(el);
            if let Some(at) = self.quit_by.filter(|at| *at > Instant::now() && self.writes_pending()) {
                wake = Some(wake.map_or(at, |w| w.min(at)));
            }
        }
        if !self.quitting && self.session.is_none() && let Some(at) = self.capture_warmup.retry_at {
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        if !self.quitting && self.request_retry.take_if(|at| *at <= now).is_some() {
            let _ = self.proxy.send_event(UserEvent::ConvertRequest);
        }
        let due = self.settings.as_mut().map(|s| [s.message_fades_at(), s.marquee_wake(), s.frame_wake()]).unwrap_or_default();
        let convert_due = self.convert.as_mut().and_then(|c| c.frame_wake());
        let tray_wake = (|| {
            let (at, n) = self.tray_check?;
            if Instant::now() < at {
                return Some(at);
            }
            self.tray_check = None;
            let tray = self._tray.as_ref().filter(|t| t.rect().is_none())?;
            unsafe {
                let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
                let _ = PostMessageW(Some(HWND(tray.window_handle())), msg, WPARAM(0), LPARAM(0));
            }
            let next = (Instant::now() + *TRAY_CHECKS.get(n + 1)?, n + 1);
            self.tray_check = Some(next);
            Some(next.0)
        })();
        for at in due.into_iter().flatten().chain(convert_due).chain(tray_wake).chain(self.request_retry.filter(|_| !self.quitting)) {
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        el.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, el: &ActiveEventLoop, ev: UserEvent) {
        let action = if let UserEvent::Menu(id) = &ev { self.menu_actions.get(id).copied() } else { None };
        let work = match &ev {
            UserEvent::Menu(_) => !matches!(action, Some(MenuAction::Quit)),
            UserEvent::Capture | UserEvent::Hotkey(_) | UserEvent::TrayMenu(..) | UserEvent::ConvertRequest => true,
            UserEvent::RecBar(e) => matches!(e, recbar::Ev::Begin | recbar::Ev::Reselect),
            _ => false,
        };
        if self.quitting && work {
            return;
        }
        match ev {
            UserEvent::Capture if self.recorder.is_some() || recbar::is_open() => self.toggle_record(),
            UserEvent::Capture => self.begin_capture(false),
            UserEvent::RecordDone(id, res) => {
                self.finish_recording(id, res);
                self.quit_if_waiting(el);
            }
            UserEvent::RecordSaved => {
                self.saving = self.saving.saturating_sub(1);
                self.trim_at_rest();
                self.quit_if_waiting(el);
            }
            UserEvent::SessionEnding => {
                recbar::close();
                self.stop_recorder(false);
            }
            UserEvent::TaskbarTheme => self.match_taskbar(),
            UserEvent::CloseApp if !self.quitting => self.quit(el),
            UserEvent::CloseApp => {}
            UserEvent::ShotWritten => {
                self.writing = self.writing.saturating_sub(1);
                self.trim_at_rest();
                self.quit_if_waiting(el);
            }
            UserEvent::PinSaveFinished(dialog) => {
                self.pin_saves.retain(|&token| token != dialog);
                self.trim_at_rest();
                self.quit_if_waiting(el);
            }
            UserEvent::RecBar(ev) => self.on_rec_bar(ev),
            UserEvent::Menu(id) => {
                use MenuAction::*;
                match self.menu_actions.get(&id).copied() {
                    Some(Capture) => self.begin_capture(false),
                    Some(Record) => self.toggle_record(),
                    Some(Settings) => self.open_settings(el, 0),
                    Some(Convert) => self.open_convert(el, Vec::new()),
                    Some(ConvertPick(pick)) => {
                        if let Some(w) = self.convert.as_mut() {
                            match pick {
                                app_convert::ConvertPick::Format(k) => w.set_kind(k),
                                app_convert::ConvertPick::Filter(f) => w.filter = f,
                            }
                            w.window.request_redraw();
                            self.pump_estimate();
                        }
                    }
                    Some(Pin(window, PinCmd::Convert)) => {
                        if let Some(i) = self.pins.iter().position(|p| p.id() == window) {
                            let (w, h, px) = self.pins[i].image();
                            if let Ok(px) = convert::copied_pixels(px) {
                                self.open_convert_pixels(el, px, w, h);
                            } else {
                                beep();
                            }
                        }
                    }
                    Some(ToggleHidePins) => self.toggle_pins_visible(),
                    Some(DestroyAllPins) => {
                        self.pins.clear();
                        crate::mem::trim();
                    }
                    Some(Quit) => self.quit(el),
                    Some(Pin(window, cmd)) => self.pin_command(window, cmd),
                    None => self.privacy_pick(&id.0),
                }
            }
            UserEvent::Hotkey(id) => {
                use Action::*;
                match Action::ALL.iter().copied().find(|a| self.hotkeys[a.index()].is_some_and(|h| h.id() == id)) {
                    Some(Snip) => self.begin_capture(false),
                    Some(SnipCopy) => self.begin_capture(true),
                    Some(Paste) => {
                        static PASTE_BUSY: AtomicBool = AtomicBool::new(false);
                        struct PasteGuard;
                        impl Drop for PasteGuard {
                            fn drop(&mut self) {
                                PASTE_BUSY.store(false, Release);
                            }
                        }
                        if PASTE_BUSY.compare_exchange(false, true, AcqRel, Acquire).is_ok() {
                            let p = menu::cursor();
                            let proxy = self.proxy.clone();
                            if std::thread::Builder::new()
                                .spawn(move || {
                                    let _guard = PasteGuard;
                                    let _ = proxy.send_event(UserEvent::PastePin(crate::app_pins::clipboard_image(), (p.x, p.y)));
                                })
                                .is_err()
                            {
                                PASTE_BUSY.store(false, Release);
                            }
                        }
                    }
                    Some(TogglePins) => self.toggle_pins_visible(),
                    Some(ClickThrough) => {
                        self.pins_click_through = !self.pins_click_through;
                        let on = self.pins_click_through;
                        self.pins.iter_mut().for_each(|p| p.set_click_through(on));
                    }
                    Some(SnipNested) => {
                        if self.session.is_none() {
                            self.start_capture(false, false);
                        } else {
                            if picker::is_open() {
                                picker::close(false);
                            }
                            menu::dismiss();
                            self.cancel_text();
                            let copy = self.session.as_ref().is_some_and(|s| s.copy_on_select);
                            self.start_capture(copy, false);
                            if let Some(p) = self.pending_save.take() {
                                dialogs::close_dialog(p.dialog);
                            }
                        }
                    }
                    Some(Record) => self.toggle_record(),
                    None => {}
                }
            }
            UserEvent::ConvertRequest => self.convert_request(el),
            UserEvent::ConvertProgress => {
                self.converting.retain(|p| !p.ended.load(Acquire));
                if let Some(w) = &mut self.convert {
                    if self.converting.is_empty() && w.status.as_ref().is_some_and(|(s, _)| s == app_convert::STILL_FINISHING) {
                        w.status = None;
                    }
                    w.window.request_redraw();
                    if !self.quitting && !w.running() {
                        self.pump_estimate();
                    }
                }
                if self.converting.is_empty() {
                    self.trim_at_rest();
                }
                self.quit_if_waiting(el);
            }
            UserEvent::TrayMenu(x, y) => self.tray_menu(el, (x, y)),
            UserEvent::Char(c) => {
                if !picker::is_open()
                    && !self.settings_char(c)
                    && !self.convert_char(c)
                    && self.session.as_ref().is_some_and(|s| s.editing)
                {
                    self.type_text(c.encode_utf8(&mut [0; 4]));
                }
            }
            UserEvent::PickColor(tool, color, custom, done) => {
                if let Some(s) = self.session.as_mut()
                    && let Some(st) = s.styles.get_mut(tool)
                {
                    st.color = color;
                    st.custom = custom;
                    if done {
                        s.picking = None;
                    }
                    let rgb = st.rgb();
                    if s.tool.is_some_and(|t| t.index() == tool)
                        && let Some(l) = s.layer.as_mut()
                    {
                        l.set_live_color(rgb);
                    }
                    self.refresh_style();
                }
            }
            UserEvent::GpuWarmed => self.adopt_warm_gpu(false),
            UserEvent::PinFile(window, res) => {
                if let Some(pin) = self.pins.iter_mut().find(|p| p.id() == window) {
                    pin.replacing = false;
                    match res {
                        Ok(Some((rgba, w, h))) => {
                            if !pin.set_image(rgba, w, h) {
                                beep();
                            }
                        }
                        Err(_) => beep(),
                        Ok(None) => {}
                    }
                }
            }
            UserEvent::PastePin(Some((rgba, w, h)), at) => self.pending_pins.push(PendingPin { rgba, w, h, place: crate::pin::Place::Around(at.0, at.1) }),
            UserEvent::PastePin(None, _) => beep(),
            UserEvent::CopyFailed(shot) => self.pending_pins.push(shot),
            UserEvent::SettingsFolder(window, hit, res) => self.settings_folder_chosen(window, hit, res),
            UserEvent::ConvertFolder(window, res) => {
                if let Some(w) = self.convert.as_mut().filter(|w| w.id() == window)
                    && let Ok(Some(dir)) = res
                {
                    w.out_dir = Some(dir);
                    w.window.request_redraw();
                }
            }
            UserEvent::ConvertFiles(window, res) => {
                if self.convert.as_ref().is_some_and(|w| w.id() == window)
                    && let Ok(Some(files)) = res
                {
                    self.look_up_files(window, files, false);
                }
            }
            UserEvent::ConvertLooked(window, looked, incomplete) => {
                if let Some(w) = self.convert.as_mut().filter(|w| w.id() == window) {
                    w.add_looked(looked, incomplete);
                    w.window.request_redraw();
                    self.pump_estimate();
                }
            }
            UserEvent::ConvertEstimate(round, res) => {
                self.estimating = false;
                if let Some(w) = self.convert.as_mut() {
                    w.set_estimate(round, res);
                }
                self.pump_estimate();
            }
            UserEvent::SaveReady(id) => {
                if !self.quitting && self.session.is_some() && self.pending_save.as_ref().is_some_and(|p| p.id == id) {
                    self.pulse_save();
                }
            }
            UserEvent::SaveChosen(id, res) => {
                let Some(p) = self.pending_save.take_if(|p| p.id == id) else {
                    return;
                };
                match res {
                    Ok(Some((path, overwrite))) => {
                        let target = SaveTarget::chosen(path, p.params.kind.ext(), overwrite);
                        self.write_shot(target, p.params, p.w, p.h, p.px);
                    }
                    _ if self.quitting => self.end_capture(),
                    Ok(None) if self.session.is_none() => {
                        drop(p);
                        self.trim_at_rest();
                    }
                    Err(e) if self.session.is_none() => {
                        drop(p);
                        self.trim_at_rest();
                        beep();
                        std::thread::spawn(move || convert::message_box(&format!("Snipping couldn't open the Save dialog.\n\n{e}\n\nThe screenshot was not saved.")));
                    }
                    Ok(None) => {
                        drop(p);
                        self.take_foreground();
                        self.pulse_save();
                    }
                    Err(e) => {
                        self.take_foreground();
                        self.request_redraw();
                        beep();
                        std::thread::spawn(move || convert::message_box(&format!("Snipping couldn't open the Save dialog.\n\n{e}\n\nThe screenshot is still open.")));
                    }
                }
                self.quit_if_waiting(el);
            }
        }
    }

    fn window_event(&mut self, _el: &ActiveEventLoop, id: WindowId, ev: WindowEvent) {
        if self.settings.as_ref().is_some_and(|s| s.id() == id) {
            self.settings_event(ev);
            return recbar::set_settings(self.config.rec);
        }
        if self.convert.as_ref().is_some_and(|c| c.id() == id) {
            return self.convert_event(ev);
        }
        if let Some(i) = self.pins.iter().position(|p| p.id() == id) {
            return self.pin_event(i, ev);
        }
        match ev {
            WindowEvent::CloseRequested => self.end_capture(),
            WindowEvent::Resized(sz) if self.session.is_some() => {
                if let Some(g) = &mut self.gfx { g.resize(sz.width, sz.height); }
                self.enforce_overlay_geometry();
            }
            WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. } if self.session.is_some() => self.enforce_overlay_geometry(),
            WindowEvent::RedrawRequested if self.session.is_some() => self.redraw(),
            WindowEvent::Focused(true) if self.session.is_some() => {
                if self.pending_save.is_some() { self.pulse_save() } else { self.request_redraw() }
            }
            WindowEvent::CursorLeft { .. } => self.settle_toolbar(),
            WindowEvent::Focused(false) => {
                self.settle_toolbar();
                let fg = unsafe { GetForegroundWindow() };
                let ours = !fg.is_invalid() && unsafe {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(fg, Some(&mut pid));
                    pid == GetCurrentProcessId()
                };
                if self.session.is_some() && self.pending_save.is_none() && !ours {
                    self.end_capture();
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = m.state();
                if self.session.as_ref().is_some_and(|s| s.dragging) {
                    self.on_move();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x as f32, position.y as f32);
                self.on_move();
                if self.session.is_some() {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta { MouseScrollDelta::LineDelta(_, y) => y, MouseScrollDelta::PixelDelta(p) => p.y as f32 };
                if let Some(s) = self.session.as_mut()
                    && let (Some(t), true) = (s.tool, dy != 0.0 && s.edit.is_none())
                {
                    let st = &mut s.styles[t.index()];
                    if st.uses_size(t) {
                        st.width = (st.width as i32 + dy.signum() as i32).clamp(1, 12) as u32;
                        self.sync_stroke_size();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => match (button, state) {
                (MouseButton::Left, ElementState::Pressed) => self.on_press(),
                (MouseButton::Left, ElementState::Released) => self.on_release(),
                (MouseButton::Right, ElementState::Pressed) => {
                    let has_sel = self.session.as_ref().is_some_and(|s| matches!(s.sel, Sel::Done(_) | Sel::Dragging { .. }));
                    if has_sel {
                        self.clear_selection();
                    } else {
                        self.end_capture();
                    }
                }
                _ => {}
            },
            WindowEvent::Ime(Ime::Commit(s)) => self.type_text(&s),
            WindowEvent::Ime(Ime::Preedit(s, cursor)) => {
                if self.session.as_ref().is_some_and(|s| s.editing) {
                    if let Some(l) = self.session.as_mut().and_then(|s| s.layer.as_mut()) {
                        l.set_live_preedit(s, cursor.map(|(_, end)| end));
                    }
                    self.layer_do(Layer::refresh);
                    self.update_ime_area();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => self.on_key(&event),
            _ => {}
        }
    }
}

pub(crate) enum SaveTarget {
    Folder { dir: PathBuf, stem: String },
    File { path: PathBuf, overwrite: bool },
}

impl SaveTarget {
    pub(crate) fn chosen(mut path: PathBuf, ext: &str, overwrite: bool) -> Self {
        let overwrite = if matches_extension(&path, ext) {
            overwrite
        } else {
            path.as_mut_os_string().push(format!(".{ext}"));
            false
        };
        Self::File { path, overwrite }
    }

    fn png_fallback(&mut self) {
        if let Self::File { path, overwrite } = self {
            path.set_extension("png");
            *overwrite = false;
        }
    }

    pub(crate) fn write(&self, ext: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        match self {
            Self::Folder { dir, stem } => write_unique(&convert::prepare_output_path(dir, stem, ext)?, bytes),
            Self::File { path, overwrite: true } => convert::write_atomic(path, bytes).map(|()| path.clone()),
            Self::File { path, overwrite: false } => write_unique(path, bytes),
        }
    }
}

fn write_unique(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    if path.file_stem().is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "save path has no file name"));
    }
    let part = convert::write_part(path, bytes, None)?;
    convert::clean_part_on_error(&part, convert::rename_unique(&part, path))
}

fn place_overlay(window: &Window, frame: &capture::Frame) {
    if let Some(hwnd) = hwnd_of(window) {
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), frame.x, frame.y, frame.w as i32, frame.h as i32, SWP_NOACTIVATE);
        }
    } else {
        window.set_outer_position(PhysicalPosition::new(frame.x, frame.y));
        let _ = window.request_inner_size(PhysicalSize::new(frame.w, frame.h));
    }
}

fn hwnd_of(window: &Window) -> Option<HWND> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut c_void)),
        _ => None,
    }
}

pub(crate) fn icon_id() -> u16 {
    if theme::taskbar_is_dark() { 2 } else { 1 }
}

fn tray_icon(dark: bool) -> Icon {
    let side = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32;
    Icon::from_resource(if dark { 2 } else { 1 }, Some((side, side)))
        .or_else(|_| Icon::from_rgba(icon::render_rgba(side, dark), side, side))
        .expect("valid tray icon")
}

fn window_icon() -> winit::window::Icon {
    winit::window::Icon::from_resource(icon_id(), Some(PhysicalSize::new(64, 64)))
        .or_else(|_| winit::window::Icon::from_rgba(icon::render_rgba(64, theme::taskbar_is_dark()), 64, 64))
        .expect("valid window icon")
}

pub(crate) fn app_window_attributes() -> winit::window::WindowAttributes {
    let icon = window_icon();
    Window::default_attributes().with_window_icon(Some(icon.clone())).with_taskbar_icon(Some(icon))
}

fn set_window_class_icon(window: &Window) {
    let Some(hwnd) = hwnd_of(window) else { return };
    let _ = window_identity::attach(hwnd);
    load_class_icon(hwnd);
}

fn load_class_icon(hwnd: HWND) {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let Ok(icon) = LoadIconW(Some(HINSTANCE(module.0)), PCWSTR(std::ptr::without_provenance(icon_id().into()))) else {
            return;
        };
        SetClassLongPtrW(hwnd, GCLP_HICON, icon.0 as isize);
        SetClassLongPtrW(hwnd, GCLP_HICONSM, icon.0 as isize);
    }
}

pub(crate) fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

fn beep() {
    let mut at = POINT::default();
    if unsafe { GetCursorPos(&mut at) }.is_err() {
        return;
    }
    unsafe {
        let _ = MessageBeep(MB_ICONHAND);
    }
}

pub(crate) fn is_foreground(window: &Window) -> bool {
    hwnd_of(window).is_some_and(|h| unsafe { GetForegroundWindow() } == h)
}

fn matches_extension(path: &Path, ext: &str) -> bool {
    let wanted = convert::Kind::from_extension(ext);
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext) || (wanted.is_some() && e.to_str().and_then(convert::Kind::from_extension) == wanted))
}

pub(crate) fn append_missing_extension(path: &mut PathBuf, ext: &str) -> bool {
    if matches_extension(path, ext) {
        return false;
    }
    *path = convert::with_added_extension(path, ext);
    true
}

fn short_path(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
    let Some((head, rest)) = parts.split_first() else {
        return path.to_string();
    };
    let mut tail: Vec<&str> = Vec::new();
    let mut len = head.chars().count() + 3;
    for p in rest.iter().rev() {
        len += p.chars().count() + 1;
        if len > max && !tail.is_empty() {
            break;
        }
        tail.push(p);
    }
    tail.reverse();
    let lead = if path.starts_with("\\\\") { "\\\\" } else { "" };
    format!("{lead}{head}\\…\\{}", tail.join("\\"))
}

pub(crate) fn ipc_suffix() -> &'static str {
    use std::sync::OnceLock;
    use windows::Win32::Security::{GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel};
    static SUFFIX: OnceLock<&'static str> = OnceLock::new();
    SUFFIX.get_or_init(|| unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return "-isolated";
        }
        let mut buf = [0u64; 16];
        let mut needed = 0u32;
        let ok = GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), size_of_val(&buf) as u32, &mut needed).is_ok();
        let _ = CloseHandle(token);
        if !ok || (needed as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
            return "-isolated";
        }
        let sid = (*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())).Label.Sid;
        if sid.0.is_null() {
            return "-isolated";
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return "-isolated";
        }
        let rid_ptr = GetSidSubAuthority(sid, u32::from(*count_ptr - 1));
        if rid_ptr.is_null() {
            return "-isolated";
        }
        match *rid_ptr {
            0x2000 => "",
            r if r >= 0x3000 => "-high",
            _ => "-low",
        }
    })
}

fn ipc_name(base: &str) -> Vec<u16> {
    ipc_name_of(base, ipc_suffix())
}

fn ipc_name_of(base: &str, suffix: &str) -> Vec<u16> {
    wide(format!("{base}{suffix}"))
}

fn other_level(own: &str) -> Option<&'static str> {
    match own {
        "" => Some("-high"),
        "-high" => Some(""),
        _ => None,
    }
}

fn mutex_exists(name: &[u16]) -> bool {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(mutex) => {
            let _ = unsafe { CloseHandle(mutex) };
            true
        }
        Err(e) => e.code() == E_ACCESSDENIED,
    }
}

fn stays_running(suffix: &str, wait: Duration) -> bool {
    let single = ipc_name_of("Local\\snipping-single-instance", suffix);
    let quitting = ipc_name_of("Local\\snipping-quitting", suffix);
    let until = Instant::now() + wait;
    while mutex_exists(&single) {
        if !mutex_exists(&quitting) || Instant::now() >= until {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn on_default_desktop() -> bool {
    #[link(name = "user32", kind = "raw-dylib")]
    unsafe extern "system" {
        fn GetThreadDesktop(thread: u32) -> *mut c_void;
        fn GetUserObjectInformationW(object: *mut c_void, index: i32, info: *mut c_void, len: u32, needed: *mut u32) -> i32;
    }
    let mut name = [0u16; 256];
    let mut needed = 0u32;
    let desktop = unsafe {
        let d = GetThreadDesktop(GetCurrentThreadId());
        if !d.is_null() && GetUserObjectInformationW(d, 2, name.as_mut_ptr().cast(), size_of_val(&name) as u32, &mut needed) != 0 {
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            Some(String::from_utf16_lossy(&name[..len]))
        } else {
            None
        }
    };
    desktop.is_some_and(|d| d.eq_ignore_ascii_case("Default"))
}

fn launch_request() -> Option<String> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = args.first().and_then(|a| a.to_str());
    let command = first.filter(|a| matches!(*a, "--settings" | "--record" | "--capture"));
    if command.is_none() && (first != Some("--convert-ui") || args.len() < 2) {
        return None;
    }
    let absolute = |a: &OsString| app_convert::request_line(std::path::absolute(a).as_deref().map_or(a.as_os_str(), Path::as_os_str));
    Some(command.map_or_else(|| args[1..].iter().map(absolute).collect::<Vec<_>>().join("\n"), str::to_string))
}

pub(crate) fn hand_to_running(body: &str) -> bool {
    hand_to(ipc_suffix(), body)
}

fn hand_to(suffix: &str, body: &str) -> bool {
    let quitting = ipc_name_of("Local\\snipping-quitting", suffix);
    if let Ok(mark) = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(quitting.as_ptr())) } {
        unsafe {
            let _ = CloseHandle(mark);
        }
        return false;
    }
    let event_name = ipc_name_of("Local\\snipping-show-settings", suffix);
    let Ok(ev) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr())) }) else {
        return false;
    };
    let handed = app_convert::queue_request(&app_convert::requests_dir_of(suffix), body).is_ok() && unsafe { SetEvent(ev) }.is_ok();
    unsafe {
        let _ = CloseHandle(ev);
    }
    handed
}

fn acquire_single_instance() -> Option<isize> {
    let own = ipc_suffix();
    if let Some(other) = other_level(own).filter(|other| stays_running(other, Duration::from_millis(QUIT_MARK_WAIT_MS.into()))) {
        let handed = own == "-high" && launch_request().is_some_and(|body| hand_to(other, &body));
        if !handed && on_default_desktop() {
            convert::message_box(if own == "-high" { RUNNING_NORMALLY } else { RUNNING_ELEVATED });
        }
        return None;
    }
    let single_name = ipc_name("Local\\snipping-single-instance");
    let quitting = ipc_name("Local\\snipping-quitting");
    let event_name = ipc_name("Local\\snipping-show-settings");
    unsafe {
        let mut waits = 0;
        let mutex = loop {
            let Ok(mutex) = CreateMutexW(None, false, PCWSTR(single_name.as_ptr())) else {
                return Some(0);
            };
            if GetLastError() != ERROR_ALREADY_EXISTS {
                break mutex;
            }
            let _ = CloseHandle(mutex);
            let left = waits < 50
                && OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE, false, PCWSTR(quitting.as_ptr())).is_ok_and(|mark| {
                    let woke = WaitForSingleObject(mark, QUIT_MARK_WAIT_MS);
                    let left = woke == WAIT_OBJECT_0 || woke == WAIT_ABANDONED;
                    if left {
                        let _ = ReleaseMutex(mark);
                    }
                    let _ = CloseHandle(mark);
                    left
                });
            if left {
                waits += 1;
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            if on_default_desktop() && let Some(body) = launch_request() {
                let _ = hand_to_running(&body);
            }
            return None;
        };
        let _ = mutex;
        let ev = match CreateEventW(None, false, false, PCWSTR(event_name.as_ptr())) {
            Ok(h) if GetLastError() == ERROR_ALREADY_EXISTS => {
                let _ = CloseHandle(h);
                0
            }
            Ok(h) => h.0 as isize,
            Err(_) => 0,
        };
        Some(ev)
    }
}

const QUIT_MARK_WAIT_MS: u32 = 30_000;
const RUNNING_NORMALLY: &str = "Snipping is already running without administrator rights.\n\nTo run it as administrator, quit it from the tray icon first.";
const RUNNING_ELEVATED: &str = "Snipping is already running as administrator, so it can't take requests from other programs.\n\nUse its tray icon, or quit it there and start Snipping again.";

fn main() -> Result<()> {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP);
    }
    mem::init();
    std::panic::set_hook(Box::new(|_| {}));
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = convert::run_decode_helper(&args) {
        std::process::exit(code);
    }
    if shell_pkg::is_server_launch(&args) {
        return shell_pkg::serve();
    }
    if !shell_pkg::has_identity() {
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(w!("Snipping.Desktop"));
        }
        if let Ok(exe) = std::env::current_exe() {
            let key = r"Software\Classes\AppUserModelId\Snipping.Desktop";
            let _ = shell_menu::put(key, Some("DisplayName"), "Snipping");
            let _ = shell_menu::put(key, Some("IconUri"), &exe.display().to_string());
        }
    }
    if let Some(code) = convert::run_cli(&args) {
        std::process::exit(code);
    }
    let Some(relaunch_event) = acquire_single_instance() else {
        return Ok(());
    };
    let _ = shell_pkg::ensure_package_assets();
    let config = Config::load();
    shell_pkg::prepare_package(config.shell_menu == config::SHELL_MODERN);
    let (save_dir, template) = (config.save_dir.clone(), config.file_name.clone());
    std::thread::spawn(move || recover_recordings(record::clean_stale(), &save_dir, &template));
    Text::preload();
    let proxy_slot: Rc<RefCell<Option<EventLoopProxy<UserEvent>>>> = Rc::default();
    let hook_slot = proxy_slot.clone();
    let mut high_surrogate = 0u16;
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    builder.with_msg_hook(move |msg| {
        if msg.is_null() {
            return false;
        }
        let msg = unsafe { &*(msg as *const MSG) };
        if msg.message == WM_CHAR {
            let unit = msg.wParam.0 as u16;
            let ch = match unit {
                0xD800..=0xDBFF => {
                    high_surrogate = unit;
                    None
                }
                0xDC00..=0xDFFF => {
                    let hi = std::mem::take(&mut high_surrogate);
                    char::decode_utf16([hi, unit]).next().and_then(|r| r.ok())
                }
                _ => {
                    high_surrogate = 0;
                    char::from_u32(unit as u32)
                }
            };
            if let (Some(c), Some(p)) = (ch, hook_slot.borrow().as_ref())
                && !c.is_control()
            {
                let _ = p.send_event(UserEvent::Char(c));
            }
        }
        false
    });
    let event_loop = builder.build()?;
    *proxy_slot.borrow_mut() = Some(event_loop.create_proxy());
    if relaunch_event != 0 {
        let proxy = event_loop.create_proxy();
        std::thread::spawn(move || {
            let ev = HANDLE(relaunch_event as *mut c_void);
            while unsafe { WaitForSingleObject(ev, INFINITE) } == WAIT_OBJECT_0 {
                if proxy.send_event(UserEvent::ConvertRequest).is_err() {
                    break;
                }
            }
        });
    }
    let (ending, themed) = (event_loop.create_proxy(), event_loop.create_proxy());
    let end = move |closing_app: bool| {
        let _ = ending.send_event(if closing_app { UserEvent::CloseApp } else { UserEvent::SessionEnding });
    };
    session::watch(
        || {
            RECORDING.load(Acquire)
                || unsaved().iter().any(|u| match u.file.try_lock() {
                    Ok(f) => f.is_some(),
                    Err(std::sync::TryLockError::WouldBlock) => true,
                    Err(std::sync::TryLockError::Poisoned(f)) => f.into_inner().is_some(),
                })
        },
        end,
        save_waiting,
        move || {
            let _ = themed.send_event(UserEvent::TaskbarTheme);
        },
    );
    event_loop.set_control_flow(ControlFlow::Wait);
    event_loop.listen_device_events(DeviceEvents::Never);
    let mut app = App {
        proxy: event_loop.create_proxy(),
        window: None,
        gfx: None,
        text: None,
        ui_bold: None,
        loupe_info: loupe::Info::new(),
        shaper: None,
        shaper_job: None,
        redraw_retries: 0,
        gfx_deadline: None,
        warm: None,
        capture_warmup: CaptureWarmup { startup_pending: true, first_capture_pending: true, ..Default::default() },
        suspended: Vec::new(),
        pending_pins: Vec::new(),
        release_after_pins: false,
        pins: Vec::new(),
        pins_click_through: false,
        menu_actions: HashMap::new(),
        config,
        autostart: config::autostart_enabled(),
        settings: None,
        convert: None,
        request_retry: None,
        hotkeys: [None; config::ACTION_COUNT],
        recorder: None,
        pending_save: None,
        save_redraw_until: None,
        save_seq: 0,
        rec_area: [0; 4],
        rec_seq: 0,
        rec_id: 0,
        finishing: HashMap::new(),
        saving: 0,
        quitting: false,
        writing: 0,
        pin_saves: Vec::new(),
        quit_by: None,
        converting: Vec::new(),
        estimating: false,
        hotkey_mgr: None,
        session: None,
        cursor: (0.0, 0.0),
        mods: ModifiersState::empty(),
        _tray: None,
        tray_dark: false,
        tray_check: None,
    };
    event_loop.run_app(&mut app)?;
    menu::dismiss();
    Ok(())
}
