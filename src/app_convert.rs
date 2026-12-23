use crate::app_settings::finish_close_panel;
use crate::convert::*;
use crate::convert_ui::*;
use crate::menu::{self, Entry, Open};
use crate::settings::{self, CommonEv};
use crate::text::Text;
use crate::{App, MenuAction, UserEvent, config, dialogs, hwnd_of, par};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Error, ErrorKind, Read, Result as IoResult, Write};
use std::mem::take;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{Arc, atomic::{AtomicU64, Ordering::Relaxed}};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::MenuId;
use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GENERIC_READ, WIN32_ERROR};
use windows::Win32::Storage::FileSystem::{DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, NamedKey};
use winit::window::WindowId;

#[derive(Clone, Copy)]
pub enum ConvertPick {
    Format(Kind),
    Filter(ResizeFilter),
}

pub(crate) fn windows_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n >= buf.len() { PathBuf::from(r"C:\Windows") } else { PathBuf::from(String::from_utf16_lossy(&buf[..n])) }
}

const MAX_DROP_INPUTS: usize = MAX_FILES * 4;

fn queue_drop(paths: &mut Vec<PathBuf>, path: PathBuf) -> bool {
    if paths.len() >= MAX_DROP_INPUTS {
        return false;
    }
    paths.push(path);
    true
}

fn expand(paths: Vec<PathBuf>, limit: usize) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut incomplete = false;
    let max_scan = limit.saturating_mul(4).max(1024);
    for p in paths {
        if out.len() > limit {
            break;
        }
        if !seen.insert(list_key(&p)) {
            continue;
        }
        if !p.is_dir() {
            out.push(p);
            continue;
        }
        let Ok(entries) = fs::read_dir(&p) else {
            incomplete = true;
            continue;
        };
        let mut inner = Vec::new();
        for (scanned, entry) in entries.enumerate() {
            if out.len() + inner.len() > limit {
                break;
            }
            if scanned >= max_scan {
                incomplete = true;
                break;
            }
            let Ok(e) = entry else { incomplete = true; continue };
            let q = e.path();
            if q.extension().and_then(|e| e.to_str()).is_some_and(can_read) {
                let Ok(t) = e.file_type() else { incomplete = true; continue };
                if (t.is_file() || (t.is_symlink() && q.is_file())) && seen.insert(list_key(&q)) {
                    inner.push(q);
                }
            }
        }
        inner.sort();
        out.extend(inner);
    }
    incomplete |= out.len() > limit;
    (out, incomplete)
}

fn rehover(w: &mut ConvertWindow, text: &Text) {
    let hit = w.hit(text, w.cursor.0, w.cursor.1).map(|(id, _)| id);
    if hit != w.hover {
        w.hover = hit;
        w.set_pointer(hit.is_some(), matches!(hit, Some(Wd::FPercent | Wd::FW | Wd::FH | Wd::FTemplate)));
    }
}

const MAX_REQUEST_BYTES: u64 = 4 << 20;

fn is_regular_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
}

pub(crate) fn requests_dir() -> PathBuf {
    requests_dir_of(crate::ipc_suffix())
}

pub(crate) fn requests_dir_of(suffix: &str) -> PathBuf {
    env::temp_dir().join(format!("snipping-requests{suffix}"))
}

pub(crate) fn queue_request(dir: &Path, body: &str) -> IoResult<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if body.len() as u64 > MAX_REQUEST_BYTES || body.lines().take(MAX_FILES + 1).count() > MAX_FILES {
        return Err(Error::new(ErrorKind::InvalidInput, "the request is too large"));
    }
    let bad = || Error::new(ErrorKind::InvalidInput, "request directory is not a regular folder");
    if fs::symlink_metadata(dir).is_ok_and(|m| !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0) {
        return Err(bad());
    }
    fs::create_dir_all(dir)?;
    if !is_regular_dir(dir) {
        return Err(bad());
    }
    let name = || dir.join(format!("{}-{}.txt", process::id(), NEXT.fetch_add(1, Relaxed)));
    let mut part = PartFile::new(dir.join("request.txt"), None);
    part.write_all(body.as_bytes())?;
    part.publish_new(name)?;
    Ok(())
}

const WIDE_REQUEST: &str = "--utf16=";

pub(crate) fn request_line(path: &OsStr) -> String {
    if let Some(s) = path.to_str()
        && !s.is_empty()
        && !s.starts_with("--")
        && !s.trim().is_empty()
        && !s.chars().any(char::is_control)
    {
        return s.to_owned();
    }
    WIDE_REQUEST.to_owned() + &path.encode_wide().map(|u| format!("{u:04x}")).collect::<String>()
}

fn request_path(line: &str) -> PathBuf {
    let Some(hex) = line.strip_prefix(WIDE_REQUEST).filter(|h| !h.is_empty() && h.len() % 4 == 0 && h.bytes().all(|b| b.is_ascii_hexdigit())) else {
        return PathBuf::from(line);
    };
    let units: Option<Vec<u16>> = (0..hex.len()).step_by(4).map(|i| u16::from_str_radix(hex.get(i..i + 4)?, 16).ok()).collect();
    units.map_or_else(|| PathBuf::from(line), |u| PathBuf::from(OsString::from_wide(&u)))
}

pub(crate) fn reveal_in_explorer(path: &Path) {
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    let eq_lit = |a: &[u16], s: &[u8]| a.len() == s.len() && a.iter().zip(s).all(|(&u, &b)| u == u16::from(b));
    let mut trimmed = if raw.len() >= 8 && eq_lit(&raw[..8], br"\\?\UNC\") {
        let mut unc = Vec::with_capacity(raw.len() - 6);
        unc.extend_from_slice(&[92, 92]);
        unc.extend_from_slice(&raw[8..]);
        unc
    } else if raw.len() >= 4 && eq_lit(&raw[..4], br"\\?\") {
        raw[4..].to_vec()
    } else {
        raw
    };
    while trimmed.last().is_some_and(|&u| u == 92 || u == 47) {
        trimmed.pop();
    }
    if trimmed.is_empty() || trimmed.iter().any(|&u| u == 34 || u < 32 || u == 127) {
        return;
    }
    let mut arg: Vec<u16> = "/select,\"".encode_utf16().collect();
    arg.extend_from_slice(&trimmed);
    arg.push(34);
    let _ = Command::new(windows_dir().join("explorer.exe")).raw_arg(OsString::from_wide(&arg)).spawn();
}

const REQUEST_RETRY: Duration = Duration::from_millis(250);

fn request_locked(err: &Error) -> bool {
    matches!(err.raw_os_error().map(|code| WIN32_ERROR(code as u32)), Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION))
}

fn take_requests(dir: &Path) -> (Vec<String>, Option<Duration>) {
    let mut lines = Vec::new();
    let commands = ["--settings", "--record", "--capture"];
    let mut asked = [false; 3];
    let mut bytes = 0;
    let mut retry = None;
    if !is_regular_dir(dir) {
        return (lines, retry);
    }
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let fresh = |m: fs::Metadata| m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
        && m.len() <= MAX_REQUEST_BYTES && m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age <= Duration::from_secs(120));
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        let valid = e.file_name().to_str().and_then(|s| s.strip_suffix(".txt")).and_then(|s| s.split_once('-')).is_some_and(|(a, b)| is_digits(a) && is_digits(b));
        if !valid {
            continue;
        }
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .access_mode(GENERIC_READ.0 | DELETE.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) => {
                if request_locked(&err) && e.metadata().is_ok_and(fresh) {
                    retry = Some(REQUEST_RETRY);
                }
                continue;
            }
        };
        let Ok(meta) = file.metadata() else { continue };
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            continue;
        }
        if !fresh(meta) {
            let _ = delete_on_close(&file, true);
            continue;
        }
        let mut buf = Vec::new();
        if let Err(err) = (&mut file).take(MAX_REQUEST_BYTES + 1).read_to_end(&mut buf) {
            if request_locked(&err) {
                retry = Some(REQUEST_RETRY);
            }
            continue;
        }
        let Some(text) = String::from_utf8(buf).ok().filter(|s| s.len() as u64 <= MAX_REQUEST_BYTES) else {
            let _ = delete_on_close(&file, true);
            continue;
        };
        let incoming = text.lines().filter(|l| !l.trim().is_empty());
        let count = incoming.clone().filter(|l| !commands.contains(l)).take(MAX_FILES).count();
        if count > 0 && !lines.is_empty() && (lines.len() + count > MAX_FILES || bytes + text.len() > MAX_REQUEST_BYTES as usize) {
            retry = Some(Duration::ZERO);
            break;
        }
        if let Err(err) = delete_on_close(&file, true) {
            if request_locked(&err) {
                retry = Some(REQUEST_RETRY);
            }
            continue;
        }
        drop(file);
        for line in incoming {
            if let Some(i) = commands.iter().position(|c| *c == line) {
                asked[i] = true;
            } else if lines.len() < MAX_FILES && line.len() <= MAX_REQUEST_BYTES as usize - bytes {
                bytes += line.len();
                lines.push(line.to_string());
            }
        }
    }
    lines.extend(commands.into_iter().zip(asked).filter(|(_, on)| *on).map(|(c, _)| c.to_string()));
    (lines, retry)
}

pub(crate) const STILL_FINISHING: &str = "The previous conversion is still finishing";

pub(crate) fn running(batches: &[Arc<Progress>]) -> u32 {
    batches.iter().filter(|p| !p.ended.load(Relaxed)).count() as u32
}

impl App {
    pub(crate) fn open_convert(&mut self, el: &ActiveEventLoop, files: Vec<PathBuf>) {
        self.open_convert_with(el, files, |_| {});
    }

    fn open_convert_with(&mut self, el: &ActiveEventLoop, files: Vec<PathBuf>, fill: impl FnOnce(&mut ConvertWindow)) {
        if self.session.is_some() {
            self.end_capture();
        }
        let mut fill = Some(fill);
        if self.convert.is_none() {
            settings::refresh_motion();
            let Ok(mut w) = ConvertWindow::new(el, self.config.theme.is_dark(), &self.config.convert) else {
                return;
            };
            if let Some(f) = fill.take() {
                f(&mut w);
            }
            self.open_panel(|a| &mut a.convert, w, Self::draw_convert);
        }
        if let Some(id) = self.convert.as_ref().map(|w| w.id()) {
            self.look_up_files(id, files, true);
        }
        if let Some(w) = self.convert.as_mut() {
            if let Some(f) = fill.take() {
                f(w);
            }
            w.window.request_redraw();
            w.window.focus_window();
        }
        self.pump_estimate();
    }

    pub(crate) fn open_convert_pixels(&mut self, el: &ActiveEventLoop, rgba: Vec<u8>, w: u32, h: u32) {
        let name = config::expand_name(&self.config.file_name, &config::now_stamp());
        let dir = self.config.save_dir.clone();
        self.open_convert_with(el, Vec::new(), move |win| win.add_pixels(Arc::new(rgba), w, h, name, Some(dir)));
    }

    pub(crate) fn convert_request(&mut self, el: &ActiveEventLoop) {
        if self.quitting {
            return;
        }
        let mut files: Vec<PathBuf> = Vec::new();
        let mut settings = false;
        let (mut record, mut capture) = (false, false);
        let (lines, retry) = take_requests(&requests_dir());
        self.request_retry = retry.map(|delay| Instant::now() + delay);
        for line in lines {
            match line.as_str() {
                "--settings" => settings = true,
                "--record" => record = true,
                "--capture" => capture = true,
                _ => files.push(request_path(&line)),
            }
        }
        if settings {
            self.open_settings(el, 0);
        }
        if !files.is_empty() {
            self.open_convert(el, files);
        }
        if record || capture {
            self.capture_request(record);
        }
    }

    pub(crate) fn convert_from_args(&mut self, el: &ActiveEventLoop) {
        let args: Vec<OsString> = env::args_os().skip(1).collect();
        match args.first().and_then(|a| a.to_str()) {
            Some("--record") => return self.capture_request(true),
            Some("--capture") => return self.capture_request(false),
            Some("--convert-ui") if args.len() > 1 => self.open_convert(el, args[1..].iter().map(PathBuf::from).collect()),
            Some("--settings") => self.open_settings(el, 0),
            _ => {}
        }
        self.convert_request(el);
    }

    pub(crate) fn draw_convert(&mut self) {
        let dark = self.config.theme.is_dark();
        let text = self.text.clone();
        if let Some(w) = self.convert.as_mut() {
            w.draw(text.as_deref(), dark);
        }
    }

    pub(crate) fn close_convert(&mut self) {
        menu::dismiss();
        if let Some(p) = self.convert.as_ref().and_then(|w| w.progress.as_ref()) {
            p.cancel.store(true, Relaxed);
        }
        self.remember_convert_options();
        finish_close_panel(&mut self.convert);
    }

    pub(crate) fn remember_convert_options(&mut self) {
        let Some(w) = &self.convert else { return };
        let prefs = w.prefs();
        if prefs != self.config.convert {
            self.config.convert = prefs;
            let _ = self.config.save();
        }
    }

    pub(crate) fn convert_char(&mut self, c: char) -> bool {
        let Some(w) = self.convert.as_mut() else {
            return false;
        };
        if !crate::is_foreground(&w.window) {
            return false;
        }
        let Some(e) = w.editor_mut() else {
            return false;
        };
        e.insert_str(c.encode_utf8(&mut [0; 4]));
        w.window.request_redraw();
        self.pump_estimate();
        true
    }

    pub(crate) fn convert_event(&mut self, ev: WindowEvent) {
        let redraw = matches!(ev, WindowEvent::RedrawRequested | WindowEvent::Resized(_));
        self.convert_event_inner(ev);
        if !redraw {
            self.pump_estimate();
        }
    }

    fn convert_event_inner(&mut self, ev: WindowEvent) {
        let (Some(text), Some(w)) = (self.text.clone(), self.convert.as_mut()) else { return };
        let close = w.hover == Some(Wd::Close);
        let (interrupted, common) = w.common_event(&ev, close);
        if interrupted {
            self.draw_convert();
        }
        match common {
            CommonEv::Close => return self.close_convert(),
            CommonEv::Handled => return,
            CommonEv::Redraw => {
                if let Some((id, dropped)) = self.convert.as_mut().map(|w| (w.id(), take(&mut w.dropped))) {
                    self.look_up_files(id, dropped, true);
                }
                return self.draw_convert();
            }
            CommonEv::Dragged => return self.revive_frames(),
            CommonEv::None => {}
        }
        let Some(w) = self.convert.as_mut() else { return };
        let mut redraw = false;
        let mut effect = None;
        match ev {
            WindowEvent::DroppedFile(path) => {
                if !queue_drop(&mut w.dropped, path) {
                    w.status = Some((format!("Only the first {MAX_DROP_INPUTS} dropped items were scanned. Add the rest separately."), true));
                }
                redraw = true;
            }
            WindowEvent::ThemeChanged(_) => redraw = true,
            WindowEvent::MouseWheel { delta, .. } => {
                let (lx, ly) = (w.cursor.0 / w.scale(), w.cursor.1 / w.scale());
                if (16.0..312.0).contains(&lx) && (126.0..644.0).contains(&ly) {
                    let dy = match delta {
                        MouseScrollDelta::LineDelta(_, y) => -y * 42.0,
                        MouseScrollDelta::PixelDelta(p) => -(p.y as f32) / w.window.scale_factor() as f32,
                    };
                    w.scroll_by(dy);
                    rehover(w, &text);
                    redraw = true;
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                w.cursor = (position.x as f32, position.y as f32);
                if let Some(drag) = w.drag {
                    if let Some(r) = w.layout(&text).items.iter().find(|p| p.id == drag).map(|p| p.rect) {
                        w.slider_from_x(drag, r, w.cursor.0);
                    }
                } else {
                    rehover(w, &text);
                }
                redraw = true;
            }
            WindowEvent::CursorLeft { .. } if w.hover.take().is_some() => redraw = true,
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                w.presses.release(Instant::now());
                if w.drag.take().is_some() { rehover(w, &text); }
                redraw = true;
            }
            WindowEvent::Focused(false) => {
                if menu::is_open() { menu::close(); }
                if let Some(w) = self.convert.as_mut() {
                    w.presses.release(Instant::now());
                    w.window.request_redraw();
                }
                return;
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                effect = match w.hit(&text, w.cursor.0, w.cursor.1) {
                    Some((wd, rect)) => {
                        if !matches!(wd, Wd::FPercent | Wd::FW | Wd::FH | Wd::FTemplate) {
                            w.presses.press(wd, Instant::now());
                        }
                        w.click(wd, rect)
                    }
                    None => { w.focus = None; None }
                };
                if matches!(effect, Some(Effect::FormatMenu(_) | Effect::FilterMenu(_) | Effect::AddFiles | Effect::ChooseFolder)) {
                    w.presses.release(Instant::now());
                }
                rehover(w, &text);
                redraw = true;
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if menu::is_open() {
                    if let Key::Named(k) = event.logical_key
                        && let Some((_, vk)) = [(NamedKey::ArrowDown, VK_DOWN), (NamedKey::ArrowUp, VK_UP), (NamedKey::ArrowLeft, VK_LEFT), (NamedKey::ArrowRight, VK_RIGHT), (NamedKey::Enter, VK_RETURN), (NamedKey::Space, VK_SPACE), (NamedKey::Escape, VK_ESCAPE)].into_iter().find(|(n, _)| *n == k)
                    {
                        menu::key(vk.0);
                    }
                    return;
                }
                let ctrl = w.mods.control_key();
                if w.focus.is_some() {
                    match &event.logical_key {
                        Key::Named(NamedKey::Escape | NamedKey::Enter | NamedKey::Tab) => w.focus = None,
                        Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                            if let Ok(t) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) && let Some(e) = w.editor_mut() {
                                e.insert_str(t.lines().next().unwrap_or(""));
                            }
                        }
                        key => { if let Some(e) = w.editor_mut() { e.handle_key(key, ctrl); } }
                    }
                    redraw = true;
                } else if matches!(&event.logical_key, Key::Named(NamedKey::Escape)) {
                    return self.close_convert();
                }
            }
            _ => {}
        }
        if redraw { w.window.request_redraw(); }
        if let Some(effect) = effect { self.convert_effect(effect); }
    }

    fn convert_effect(&mut self, effect: Effect) {
        match effect {
            Effect::Close => self.close_convert(),
            Effect::AddFiles | Effect::ChooseFolder => {
                if let Some(w) = &self.convert {
                    let start = matches!(effect, Effect::ChooseFolder).then(|| w.out_dir.clone().unwrap_or_else(|| self.config.save_dir.clone()));
                    let (id, proxy) = (w.window.id(), self.proxy.clone());
                    dialogs::in_background(id.into(), hwnd_of(&w.window), move |owner| {
                        let _ = proxy.send_event(match start {
                            Some(dir) => UserEvent::ConvertFolder(id, dialogs::pick_folder(owner, &dir).map_err(|e| format!("{e:#}"))),
                            None => UserEvent::ConvertFiles(id, dialogs::open_images(owner).map_err(|e| format!("{e:#}"))),
                        });
                    });
                }
            }
            Effect::FormatMenu(rect) => {
                let kinds: &[Kind] = if self.convert.as_ref().is_some_and(|w| w.animation) { &Kind::ANIMATIONS } else { &Kind::IMAGES };
                self.convert_dropdown(rect, kinds.iter().map(|&k| (k.label(), ConvertPick::Format(k))));
            }
            Effect::FilterMenu(rect) => {
                let filters = [ResizeFilter::Lanczos, ResizeFilter::CatmullRom, ResizeFilter::Bilinear, ResizeFilter::Nearest];
                self.convert_dropdown(rect, filters.into_iter().map(|f| (filter_label(f), ConvertPick::Filter(f))));
            }
            Effect::Cancel => {
                if let Some(w) = &self.convert {
                    if let Some(p) = &w.progress {
                        p.cancel.store(true, Relaxed);
                    }
                    w.window.request_redraw();
                }
            }
            Effect::OpenFolder => {
                if let Some(p) = self.convert.as_ref().and_then(ConvertWindow::first_output) {
                    reveal_in_explorer(p);
                }
            }
            Effect::Convert => {
                self.remember_convert_options();
                self.start_convert();
            }
        }
    }

    pub(crate) fn look_up_files(&mut self, window: WindowId, paths: Vec<PathBuf>, folders: bool) {
        if paths.is_empty() {
            return;
        }
        let proxy = self.proxy.clone();
        if let Err(e) = thread::Builder::new().name("convert-look".into()).spawn(move || {
            let (paths, incomplete) = if folders { expand(paths, MAX_FILES) } else { (paths, false) };
            let _ = proxy.send_event(UserEvent::ConvertLooked(window, look_up(paths), incomplete));
        }) && let Some(w) = self.convert.as_mut().filter(|w| w.id() == window) {
            w.status = Some((format!("Cannot start reading files: {e}"), true));
            w.window.request_redraw();
        }
    }

    fn convert_dropdown(&mut self, rect: [f32; 4], entries: impl IntoIterator<Item = (&'static str, ConvertPick)>) {
        let (Some(text), Some(w)) = (self.text.clone(), self.convert.as_ref()) else {
            return;
        };
        let origin = w.window.inner_position().map_or((0, 0), |p| (p.x, p.y));
        let scale = w.window.scale_factor() as f32;
        let at = (origin.0 + rect[0] as i32, origin.1 + (rect[1] + rect[3]) as i32 + (4.0 * scale) as i32);
        self.menu_actions.retain(|_, a| !matches!(a, MenuAction::ConvertPick(_)));
        let list = entries
            .into_iter()
            .enumerate()
            .map(|(i, (label, pick))| {
                let id = format!("convert{i}");
                self.menu_actions.insert(MenuId::new(&id), MenuAction::ConvertPick(pick));
                Entry::item(id, label)
            })
            .collect();
        let proxy = self.proxy.clone();
        menu::show_with(at, list, scale, self.config.theme.is_dark(), text, move |id| {
            let _ = proxy.send_event(UserEvent::Menu(MenuId::new(id)));
        }, Open::Passive);
    }

    pub(crate) fn pump_estimate(&mut self) {
        let (Some(w), false) = (self.convert.as_mut(), self.estimating) else {
            return;
        };
        let Some((round, src, params)) = w.estimate_wanted() else {
            return;
        };
        let proxy = self.proxy.clone();
        self.estimating = true;
        if let Err(e) = thread::Builder::new().name("convert-estimate".into()).spawn(move || {
            par::lower_priority();
            let res = estimate(&src, &params).map_err(|e| format!("{e:#}"));
            let _ = proxy.send_event(UserEvent::ConvertEstimate(round, res));
        }) {
            self.estimating = false;
            w.set_estimate(round, Err(format!("Cannot start image estimation: {e}")));
        }
    }

    fn start_convert(&mut self) {
        let proxy = self.proxy.clone();
        let Some(w) = self.convert.as_mut().filter(|w| !w.running() && !w.files.is_empty()) else {
            return;
        };
        if running(&self.converting) > 0 {
            w.status = Some((STILL_FINISHING.to_string(), false));
            w.window.request_redraw();
            return;
        }
        let (params, out) = match w.build() {
            Ok(v) => v,
            Err(msg) => {
                w.status = Some((msg, true));
                w.window.request_redraw();
                return;
            }
        };
        let items: Vec<Source> = w.files.iter().map(|f| f.src.clone()).collect();
        let batch = Progress::new(items.len());
        let progress = batch.clone();
        let threads = w.threads;
        w.window.request_redraw();
        if let Err(e) = thread::Builder::new().name("convert-batch".into()).spawn(move || {
            let notify = || {
                if progress.request_draw() {
                    let _ = proxy.send_event(UserEvent::ConvertProgress);
                }
            };
            let result = catch_unwind(AssertUnwindSafe(|| run_batch(items, params, out, threads, progress.clone(), notify)));
            progress.finish(result.is_err());
            let _ = proxy.send_event(UserEvent::ConvertProgress);
        }) {
            w.status = Some((format!("Cannot start conversion: {e}"), true));
            return;
        }
        w.begin_batch(batch.clone());
        self.converting.retain(|p| !p.ended.load(Relaxed));
        self.converting.push(batch);
    }
}
