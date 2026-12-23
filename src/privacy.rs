use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, CloseHandle, FILETIME, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, PWSTR, w};

pub const FILLS: [[u8; 3]; 4] = [[0, 0, 0], [128, 128, 128], [255, 255, 255], [0, 128, 128]];
const SKIP_CLASSES: [&str; 3] = ["Progman", "WorkerW", OWN_BORDER];
const DESKTOPS: [&str; 2] = ["Progman", "WorkerW"];
const OWN_BORDER: &str = "SnippingRecBorder";
const TASKBARS: [&str; 2] = ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"];
const FRAME_HOST: &str = "ApplicationFrameWindow";
const FRAME_HOST_EXE: &str = "applicationframehost.exe";
const SWITCHERS: [&str; 5] = ["XamlExplorerHostIslandWindow", "XamlExplorerHostIslandWindow_WASDK", "MultitaskingViewFrame", "TaskListThumbnailWnd", "ForegroundStaging"];
const PID_TTL: Duration = Duration::from_millis(250);
const LAG: Duration = Duration::from_millis(150);
const LAST_FRAME: Duration = Duration::from_secs(1);
const MAX_RECENT: usize = 64;
const GRACE: Duration = Duration::from_millis(600);
const MAX_TRACKED: usize = 4096;
const MAX_APPS: usize = 512;

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Settings {
    pub desktop: bool,
    pub taskbar: bool,
    pub apps: Vec<String>,
    pub fill: u8,
}

fn app_key(name: &str) -> Option<String> {
    let key = name.trim().to_lowercase();
    (!key.is_empty() && key.encode_utf16().count() <= 260 && !key.contains(['|', '\\', '/', '\u{FFFD}']) && !key.chars().any(char::is_control)).then_some(key)
}

impl Settings {
    pub fn active(&self) -> bool {
        self.desktop || self.taskbar || !self.apps.is_empty()
    }

    pub fn color(&self) -> [u8; 3] {
        FILLS[usize::from(self.fill).min(FILLS.len() - 1)]
    }

    pub fn hides(&self, app: &str) -> bool {
        self.apps.binary_search_by(|a| a.as_str().cmp(app)).is_ok()
    }

    pub fn toggle_app(&mut self, name: &str) -> Result<bool, &'static str> {
        let key = app_key(name).ok_or("This app name is not supported")?;
        match self.apps.binary_search(&key) {
            Ok(i) => {
                self.apps.remove(i);
                Ok(false)
            }
            Err(i) if self.apps.len() < MAX_APPS => {
                self.apps.insert(i, key);
                Ok(true)
            }
            Err(_) => Err("The hidden apps list is full. Unhide another app first."),
        }
    }

    pub fn valid_lines(text: &str) -> bool {
        let mut seen = [false; 4];
        for line in text.lines() {
            if !line.trim_start().get(..7).is_some_and(|s| s.eq_ignore_ascii_case("privacy")) {
                continue;
            }
            let Some((key, value)) = line.strip_prefix("privacy_").and_then(|s| s.split_once('=')) else { return false };
            let value = value.trim();
            let index = match key {
                "desktop" if matches!(value, "0" | "1") => 0,
                "taskbar" if matches!(value, "0" | "1") => 1,
                "fill" if value.parse::<usize>().is_ok_and(|n| n < FILLS.len()) => 2,
                "apps" if value.is_empty() || value.split('|').enumerate().all(|(i, name)| i < MAX_APPS && app_key(name).is_some()) => 3,
                _ => return false,
            };
            if std::mem::replace(&mut seen[index], true) {
                return false;
            }
        }
        true
    }

    pub fn parse_line(&mut self, line: &str) -> bool {
        let Some((k, v)) = line.strip_prefix("privacy_").and_then(|r| r.split_once('=')) else {
            return false;
        };
        let v = v.trim();
        match k {
            "desktop" | "taskbar" => {
                let flag = if k == "desktop" { &mut self.desktop } else { &mut self.taskbar };
                match v {
                    "0" => *flag = false,
                    "1" => *flag = true,
                    _ => {}
                }
            }
            "fill" => {
                if let Some(n) = v.parse::<u8>().ok().filter(|n| usize::from(*n) < FILLS.len()) {
                    self.fill = n;
                }
            }
            "apps" => {
                self.apps = v.split('|').filter_map(app_key).collect();
                self.apps.sort();
                self.apps.dedup();
                self.apps.truncate(MAX_APPS);
            }
            _ => return false,
        }
        true
    }

    pub fn lines(&self) -> String {
        format!(
            "privacy_desktop={}\nprivacy_taskbar={}\nprivacy_apps={}\nprivacy_fill={}\n",
            u8::from(self.desktop),
            u8::from(self.taskbar),
            self.apps.join("|"),
            self.fill
        )
    }
}

struct Rgn(HRGN);

impl Drop for Rgn {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.0.0));
        }
    }
}

impl Rgn {
    fn new(r: RECT, radius: i32) -> Option<Self> {
        let h = unsafe {
            if radius > 0 {
                let d = radius.saturating_mul(2);
                CreateRoundRectRgn(r.left, r.top, r.right.saturating_add(1), r.bottom.saturating_add(1), d, d)
            } else {
                CreateRectRgn(r.left, r.top, r.right, r.bottom)
            }
        };
        (!h.is_invalid()).then_some(Self(h))
    }

    fn mix(&self, other: &Rgn, mode: RGN_COMBINE_MODE) -> Option<GDI_REGION_TYPE> {
        let res = unsafe { CombineRgn(Some(self.0), Some(self.0), Some(other.0), mode) };
        (res != RGN_ERROR).then_some(res)
    }

    fn is_empty(&self) -> bool {
        let mut r = RECT::default();
        unsafe { GetRgnBox(self.0, &mut r) == NULLREGION }
    }
}

struct Brush {
    color: [u8; 3],
    handle: HBRUSH,
    owned: bool,
}

impl Brush {
    fn new(c: [u8; 3]) -> Self {
        let made = unsafe { CreateSolidBrush(COLORREF(u32::from(c[0]) | u32::from(c[1]) << 8 | u32::from(c[2]) << 16)) };
        if made.is_invalid() {
            Self { color: c, handle: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH).0 }), owned: false }
        } else {
            Self { color: c, handle: made, owned: true }
        }
    }

    fn update(&mut self, c: [u8; 3]) {
        if self.color != c {
            *self = Self::new(c);
        }
    }
}

impl Drop for Brush {
    fn drop(&mut self) {
        if self.owned && !self.handle.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.handle.0));
            }
        }
    }
}

enum Mask {
    Clear,
    Part(Rgn),
    All,
}

impl Mask {
    fn join(self, other: Mask) -> Mask {
        match (self, other) {
            (Mask::All, _) | (_, Mask::All) => Mask::All,
            (Mask::Clear, m) | (m, Mask::Clear) => m,
            (Mask::Part(a), Mask::Part(b)) => match a.mix(&b, RGN_OR) {
                Some(_) => Mask::Part(a),
                None => Mask::All,
            },
        }
    }

    fn dup(&self) -> Mask {
        match self {
            Mask::Clear => Mask::Clear,
            Mask::All => Mask::All,
            Mask::Part(r) => match Rgn::new(RECT::default(), 0) {
                Some(copy) if unsafe { CombineRgn(Some(copy.0), Some(r.0), None, RGN_COPY) } != RGN_ERROR => Mask::Part(copy),
                _ => Mask::All,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Capture,
    Fill,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Layer {
    pub hwnd: isize,
    pub rect: RECT,
    pub step: Step,
}

fn stack(top_down: impl IntoIterator<Item = Layer>, area: &RECT) -> Vec<Layer> {
    let mut fills: Vec<RECT> = Vec::new();
    let mut out = Vec::new();
    for layer in top_down {
        let Some(visible) = clip(&layer.rect, area) else { continue };
        if fills.iter().any(|f| contains(f, &visible)) {
            continue;
        }
        if layer.step == Step::Fill {
            fills.push(visible);
        }
        out.push(layer);
    }
    out.reverse();
    out
}

#[derive(Clone, Copy)]
struct Win {
    rect: RECT,
    radius: i32,
    hide: bool,
    veil: bool,
}

fn contains(outer: &RECT, inner: &RECT) -> bool {
    outer.left <= inner.left && outer.top <= inner.top && outer.right >= inner.right && outer.bottom >= inner.bottom
}

fn enclosing(a: RECT, b: RECT) -> RECT {
    RECT { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) }
}

fn shrinking(from: RECT, to: RECT) -> bool {
    let (w, h) = (from.right.abs_diff(from.left), from.bottom.abs_diff(from.top));
    let (next_w, next_h) = (to.right.abs_diff(to.left), to.bottom.abs_diff(to.top));
    next_w <= w && next_h <= h && (next_w < w || next_h < h)
}

fn protected_bounds(window: RECT, frame: RECT) -> RECT {
    if frame.right <= frame.left || frame.bottom <= frame.top {
        window
    } else if window.right <= window.left || window.bottom <= window.top {
        frame
    } else {
        enclosing(window, frame)
    }
}

fn clip(a: &RECT, b: &RECT) -> Option<RECT> {
    let r = RECT { left: a.left.max(b.left), top: a.top.max(b.top), right: a.right.min(b.right), bottom: a.bottom.min(b.bottom) };
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

fn build(wins: &[Win], area: RECT, desktop: bool) -> Mask {
    if area.right <= area.left || area.bottom <= area.top {
        return Mask::Clear;
    }
    if let Some(w) = wins.first()
        && !w.veil
        && (w.hide || w.radius == 0)
        && contains(&w.rect, &area)
    {
        return if w.hide { Mask::All } else { Mask::Clear };
    }
    let last = if desktop { wins.len() } else { wins.iter().rposition(|w| w.hide).map_or(0, |i| i + 1) };
    if last == 0 && !desktop {
        return Mask::Clear;
    }
    let made = (|| {
        let (uncovered, bare, hide) = (Rgn::new(area, 0)?, Rgn::new(area, 0)?, Rgn::new(RECT::default(), 0)?);
        for w in &wins[..last] {
            let Some(clipped) = clip(&w.rect, &area) else {
                continue;
            };
            if w.hide {
                let part = Rgn::new(clipped, 0)?;
                bare.mix(&part, RGN_DIFF)?;
                if part.mix(&uncovered, RGN_AND)? != NULLREGION {
                    hide.mix(&part, RGN_OR)?;
                    if uncovered.mix(&part, RGN_DIFF)? == NULLREGION {
                        break;
                    }
                }
            } else {
                let shape = Rgn::new(if w.radius > 0 { w.rect } else { clipped }, w.radius)?;
                bare.mix(&shape, RGN_DIFF)?;
                if !w.veil && uncovered.mix(&shape, RGN_DIFF)? == NULLREGION {
                    break;
                }
            }
        }
        if desktop {
            hide.mix(&bare, RGN_OR)?;
        }
        Some(hide)
    })();
    match made {
        Some(h) if h.is_empty() => Mask::Clear,
        Some(h) => Mask::Part(h),
        None => Mask::All,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coverage {
    Clear,
    Masked,
}

fn paint(dc: HDC, area: [i32; 4], mask: Mask, brush: HBRUSH) -> Option<Coverage> {
    unsafe {
        let whole = RECT { left: 0, top: 0, right: area[2], bottom: area[3] };
        let filled = match &mask {
            Mask::Clear => return Some(Coverage::Clear),
            Mask::Part(rgn) if let (Some(x), Some(y)) = (area[0].checked_neg(), area[1].checked_neg()) => {
                OffsetRgn(rgn.0, x, y) != RGN_ERROR && FillRgn(dc, rgn.0, brush).as_bool()
            }
            _ => false,
        };
        ((filled || FillRect(dc, &whole, brush) != 0) && GdiFlush().as_bool()).then_some(Coverage::Masked)
    }
}

unsafe extern "system" fn push_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    if list.len() == list.capacity() && list.try_reserve(256).is_err() {
        return false.into();
    }
    list.push(hwnd);
    true.into()
}

fn fill_windows(list: &mut Vec<HWND>) -> bool {
    list.clear();
    if list.capacity() < 512 && list.try_reserve(512 - list.capacity()).is_err() {
        return false;
    }
    unsafe { EnumWindows(Some(push_window), LPARAM(list as *mut Vec<HWND> as isize)) }.is_ok()
}

fn is_in(units: &[u16], list: &[&str]) -> bool {
    list.iter().any(|lit| units.len() == lit.len() && units.iter().zip(lit.bytes()).all(|(&u, b)| u == u16::from(b)))
}

fn class_utf16(hwnd: HWND, buf: &mut [u16; 64]) -> &[u16] {
    let n = unsafe { GetClassNameW(hwnd, buf) }.max(0) as usize;
    &buf[..n.min(buf.len())]
}

fn cloaked(hwnd: HWND) -> bool {
    let mut v = 0u32;
    unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut v as *mut u32 as *mut _, 4) }.is_ok() && v != 0
}

fn overlaps(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

unsafe extern "system" fn child_pid(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut (u32, u32)) };
    let pid = window_pid(hwnd);
    if pid != 0 && pid != state.0 {
        state.1 = pid;
        return false.into();
    }
    true.into()
}

fn app_pid(hwnd: HWND, class: &[u16]) -> Option<u32> {
    let host = window_pid(hwnd);
    if !is_in(class, &[FRAME_HOST]) {
        return (host != 0).then_some(host);
    }
    if let Ok(core) = unsafe { FindWindowExW(Some(hwnd), None, w!("Windows.UI.Core.CoreWindow"), PCWSTR::null()) } {
        let pid = window_pid(core);
        if pid != 0 && pid != host {
            return Some(pid);
        }
    }
    let mut state = (host, 0u32);
    unsafe { let _ = EnumChildWindows(Some(hwnd), Some(child_pid), LPARAM(&mut state as *mut (u32, u32) as isize)); }
    (state.1 != 0).then_some(state.1)
}

fn with_process<R>(pid: u32, f: impl FnOnce(HANDLE) -> R) -> Option<R> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let res = f(h);
    unsafe { let _ = CloseHandle(h); }
    Some(res)
}

fn creation_time(h: HANDLE) -> Option<u64> {
    let mut ft = [FILETIME::default(); 4];
    let [ref mut ct, ref mut et, ref mut kt, ref mut ut] = ft;
    unsafe { GetProcessTimes(h, ct, et, kt, ut) }.ok()?;
    Some((u64::from(ct.dwHighDateTime) << 32) | u64::from(ct.dwLowDateTime))
}

fn image_name(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    app_key(path.rsplit(['\\', '/']).next()?)
}

fn layered_is_opaque(ex: u32, attrs: Option<(u8, u32)>) -> bool {
    if ex & WS_EX_TRANSPARENT.0 != 0 {
        return false;
    }
    if ex & WS_EX_LAYERED.0 == 0 {
        return true;
    }
    let Some((alpha, flags)) = attrs else {
        return false;
    };
    flags & LWA_COLORKEY.0 == 0 && (flags & LWA_ALPHA.0 == 0 || alpha == 255)
}

fn composed_is_opaque(style: u32, ex: u32) -> bool {
    ex & WS_EX_NOREDIRECTIONBITMAP.0 == 0 || style & WS_CAPTION.0 == WS_CAPTION.0 || style & WS_THICKFRAME.0 != 0
}

fn window_cover(info: &WINDOWINFO, rect: RECT, backdrop: DWM_SYSTEMBACKDROP_TYPE, radius: impl FnOnce() -> i32) -> Option<Win> {
    let (style, ex) = (info.dwStyle.0, info.dwExStyle.0);
    if style & (WS_VISIBLE.0 | WS_MINIMIZE.0) != WS_VISIBLE.0 || !composed_is_opaque(style, ex) {
        return None;
    }
    let composed = ex & WS_EX_NOREDIRECTIONBITMAP.0 != 0;
    let acrylic = backdrop == DWMSBT_TRANSIENTWINDOW;
    if acrylic || ex & WS_EX_TRANSPARENT.0 != 0 {
        return None;
    }
    let custom_frame = composed && style & WS_SYSMENU.0 == 0 && contains(&info.rcClient, &info.rcWindow);
    if custom_frame {
        let mica = matches!(backdrop, DWMSBT_MAINWINDOW | DWMSBT_TABBEDWINDOW);
        if !mica || ex & WS_EX_LAYERED.0 != 0 || info.rcClient != info.rcWindow || !contains(&info.rcWindow, &rect) {
            return None;
        }
    }
    Some(Win { rect, radius: radius(), hide: false, veil: custom_frame })
}

fn window_is_opaque(hwnd: HWND, ex: u32, wr: &RECT) -> bool {
    let attrs = (ex & WS_EX_LAYERED.0 != 0 && ex & WS_EX_TRANSPARENT.0 == 0).then(|| {
        let (mut alpha, mut flags) = (0u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
        unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)) }.ok().map(|()| (alpha, flags.0))
    });
    if !layered_is_opaque(ex, attrs.flatten()) {
        return false;
    }
    let mut rb = RECT::default();
    let kind = unsafe { GetWindowRgnBox(hwnd, &mut rb) };
    kind == RGN_ERROR || (kind == SIMPLEREGION && rb.left <= 0 && rb.top <= 0 && rb.right >= wr.right.saturating_sub(wr.left) && rb.bottom >= wr.bottom.saturating_sub(wr.top))
}

fn snapshot_name(pid: u32) -> Option<String> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut found = None;
    let mut more = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while more {
        if entry.th32ProcessID == pid {
            let len = entry.szExeFile.iter().position(|&u| u == 0).unwrap_or(entry.szExeFile.len());
            found = app_key(&String::from_utf16_lossy(&entry.szExeFile[..len]));
            break;
        }
        more = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    unsafe { let _ = CloseHandle(snap); }
    found
}

fn window_backdrop(hwnd: HWND) -> DWM_SYSTEMBACKDROP_TYPE {
    let mut backdrop = DWMSBT_AUTO;
    if unsafe { DwmGetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &mut backdrop as *mut DWM_SYSTEMBACKDROP_TYPE as *mut _, size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32) }.is_ok() {
        backdrop
    } else {
        DWMSBT_AUTO
    }
}

fn screen_of(hwnd: HWND, fallback: RECT) -> RECT {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool() { info.rcMonitor } else { fallback }
}

#[derive(Clone, Copy)]
struct Track {
    rect: RECT,
    shown: bool,
    pass: u32,
    flash: Option<(Instant, RECT)>,
}

impl Track {
    fn new(shown: Option<RECT>, pass: u32) -> Self {
        Self { rect: shown.unwrap_or_default(), shown: shown.is_some(), pass, flash: None }
    }

    fn protect(&mut self, rect: RECT, now: Instant) {
        let bounds = self.ghost(now).map_or(rect, |old| enclosing(old, rect));
        self.flash = Some((now + GRACE, bounds));
    }

    fn see(&mut self, shown: Option<RECT>, pass: u32, now: Instant, screen: impl FnOnce(RECT) -> RECT) {
        if self.shown != shown.is_some() {
            let frame = shown.unwrap_or(self.rect);
            self.protect(enclosing(frame, screen(frame)), now);
        } else if let Some(r) = shown && shrinking(self.rect, r) {
            self.protect(enclosing(self.rect, r), now);
        }
        if let Some(r) = shown {
            self.rect = r;
        }
        self.shown = shown.is_some();
        self.pass = pass;
    }

    fn lost(&mut self, now: Instant) -> bool {
        if self.shown {
            self.protect(self.rect, now);
            self.shown = false;
        }
        self.ghost(now).is_some()
    }

    fn ghost(&self, now: Instant) -> Option<RECT> {
        self.flash.filter(|&(until, _)| until > now).map(|(_, r)| r)
    }
}

pub fn running_apps() -> Vec<String> {
    let me = unsafe { GetCurrentProcessId() };
    let mut names: HashMap<u32, Option<String>> = HashMap::new();
    let mut hwnds = Vec::new();
    let _ = fill_windows(&mut hwnds);
    let mut cbuf = [0u16; 64];
    for hwnd in hwnds {
        let listed = unsafe {
            IsWindowVisible(hwnd).as_bool() && GetWindowTextLengthW(hwnd) > 0 && GetWindow(hwnd, GW_OWNER).is_err() && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
        };
        if !listed || cloaked(hwnd) {
            continue;
        }
        let class = class_utf16(hwnd, &mut cbuf);
        if is_in(class, &SKIP_CLASSES) || is_in(class, &TASKBARS) {
            continue;
        }
        if let Some(pid) = app_pid(hwnd, class) && pid != me {
            names.entry(pid).or_insert_with(|| with_process(pid, image_name).flatten());
        }
    }
    let mut out: Vec<String> = names.into_values().flatten().filter(|n| n != FRAME_HOST_EXE).collect();
    out.sort();
    out.dedup();
    out
}

pub struct Scanner {
    set: Settings,
    names: HashMap<u32, (u64, bool, Instant)>,
    tracked: HashMap<isize, Track>,
    recent: VecDeque<(Instant, Mask)>,
    pass: u32,
    win11: bool,
    me: u32,
    brush: Brush,
    hwnds: Vec<HWND>,
    wins: Vec<Win>,
}

impl Scanner {
    pub fn new(set: &Settings) -> Option<Self> {
        set.active().then(|| Self {
            set: set.clone(),
            names: HashMap::new(),
            tracked: HashMap::new(),
            recent: VecDeque::new(),
            pass: 0,
            win11: crate::shell_pkg::is_windows_11(),
            me: unsafe { GetCurrentProcessId() },
            brush: Brush::new(set.color()),
            hwnds: Vec::with_capacity(512),
            wins: Vec::with_capacity(64),
        })
    }

    pub fn update(&mut self, set: &Settings) {
        if self.set.apps != set.apps {
            self.names.clear();
        }
        self.set = set.clone();
        self.brush.update(self.set.color());
    }

    pub fn run(&mut self, dc: HDC, area: [i32; 4], skip: Option<HWND>, blit: impl FnOnce() -> bool) -> Option<Coverage> {
        let before = self.scan(area, skip);
        if !blit() {
            return None;
        }
        let current = before.join(self.scan(area, skip));
        let mask = self.with_recent(current);
        paint(dc, area, mask, self.brush.handle)
    }

    pub(crate) fn remember(&mut self, area: [i32; 4]) {
        let mask = self.scan(area, None);
        let now = Instant::now();
        self.trim_recent(now);
        self.recent.push_back((now, mask));
    }

    fn trim_recent(&mut self, now: Instant) {
        while self.recent.len() >= MAX_RECENT || self.recent.front().is_some_and(|(at, _)| now.duration_since(*at) > LAST_FRAME) {
            self.recent.pop_front();
        }
    }

    #[must_use]
    fn with_recent(&mut self, current: Mask) -> Mask {
        let now = Instant::now();
        self.trim_recent(now);
        let keep = current.dup();
        let newest = self.recent.len().checked_sub(1);
        let mut mask = current;
        for (i, (at, old)) in self.recent.iter().enumerate() {
            if Some(i) == newest || now.duration_since(*at) <= LAG {
                mask = mask.join(old.dup());
            }
        }
        self.recent.push_back((now, keep));
        mask
    }

    fn scan(&mut self, area: [i32; 4], skip: Option<HWND>) -> Mask {
        let rect = RECT { left: area[0], top: area[1], right: area[0].saturating_add(area[2]), bottom: area[1].saturating_add(area[3]) };
        if !fill_windows(&mut self.hwnds) {
            return Mask::All;
        }
        let skip = skip.unwrap_or_default();
        self.pass = self.pass.wrapping_add(1);
        self.wins.clear();
        let hwnds = std::mem::take(&mut self.hwnds);
        let mut wins = std::mem::take(&mut self.wins);
        for &h in &hwnds {
            if h != skip
                && let Some(w) = self.visit(h, &rect)
            {
                wins.push(w);
            }
        }
        self.ghosts(&rect, &mut wins);
        let mask = build(&wins, rect, self.set.desktop);
        self.hwnds = hwnds;
        self.wins = wins;
        mask
    }

    fn visit(&mut self, hwnd: HWND, area: &RECT) -> Option<Win> {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return None;
        }
        let mut cbuf = [0u16; 64];
        let class = class_utf16(hwnd, &mut cbuf);
        if is_in(class, &SKIP_CLASSES) {
            return None;
        }
        let shell = if is_in(class, &TASKBARS) {
            Some(self.set.taskbar)
        } else if is_in(class, &SWITCHERS) {
            Some(!self.set.apps.is_empty())
        } else {
            None
        };
        let hide = shell.unwrap_or_else(|| self.app_hidden(hwnd, class));
        if unsafe { IsIconic(hwnd) }.as_bool() || cloaked(hwnd) {
            if hide {
                self.track(hwnd, None);
            }
            return None;
        }
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut wr) }.is_err() {
            if !hide {
                return None;
            }
            wr = RECT::default();
        }
        if !hide {
            let coarse = RECT { left: wr.left.saturating_sub(16), top: wr.top.saturating_sub(16), right: wr.right.saturating_add(16), bottom: wr.bottom.saturating_add(16) };
            if !overlaps(&coarse, area) {
                return None;
            }
        }
        let mut rect = RECT::default();
        if unsafe { DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut rect as *mut RECT as *mut _, size_of::<RECT>() as u32) }.is_err() {
            rect = wr;
        }
        if hide {
            rect = protected_bounds(wr, rect);
        }
        let placed = rect.right > rect.left && rect.bottom > rect.top;
        if hide {
            self.track(hwnd, placed.then_some(rect));
        }
        if !placed || !overlaps(&rect, area) {
            return None;
        }
        let mut affinity = 0u32;
        if unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok() && affinity == WDA_EXCLUDEFROMCAPTURE.0 {
            return None;
        }
        if hide {
            return Some(Win { rect, radius: 0, hide: true, veil: false });
        }
        let mut info = WINDOWINFO { cbSize: size_of::<WINDOWINFO>() as u32, ..Default::default() };
        if unsafe { GetWindowInfo(hwnd, &mut info) }.is_err() || info.rcWindow != wr || !window_is_opaque(hwnd, info.dwExStyle.0, &wr) {
            return None;
        }
        window_cover(&info, rect, window_backdrop(hwnd), || self.radius(hwnd, &rect, info.dwStyle.0))
    }

    fn track(&mut self, hwnd: HWND, shown: Option<RECT>) {
        let (key, pass, now) = (hwnd.0 as isize, self.pass, Instant::now());
        if let Some(t) = self.tracked.get_mut(&key) {
            t.see(shown, pass, now, |fallback| screen_of(hwnd, fallback));
        } else if self.tracked.len() < MAX_TRACKED {
            self.tracked.insert(key, Track::new(shown, pass));
        }
    }

    fn ghosts(&mut self, area: &RECT, wins: &mut Vec<Win>) {
        let (now, pass) = (Instant::now(), self.pass);
        self.tracked.retain(|_, t| t.pass == pass || t.lost(now));
        let front: Vec<Win> = self.tracked.values().filter_map(|t| t.ghost(now)).filter_map(|r| clip(&r, area)).map(|rect| Win { rect, radius: 0, hide: true, veil: false }).collect();
        if !front.is_empty() {
            wins.splice(0..0, front);
        }
    }

    fn app_hidden(&mut self, hwnd: HWND, class: &[u16]) -> bool {
        if self.set.apps.is_empty() {
            return false;
        }
        let Some(pid) = app_pid(hwnd, class) else {
            return true;
        };
        if pid == self.me {
            return false;
        }
        let now = Instant::now();
        let cached = self.names.get(&pid).copied();
        if let Some((_, true, at)) = cached
            && now.duration_since(at) < PID_TTL
        {
            return true;
        }
        let set = &self.set;
        let (born, hidden) = with_process(pid, |h| {
            let born = creation_time(h).unwrap_or(0);
            if let Some((was, hidden, _)) = cached
                && born != 0
                && born == was
            {
                return (born, hidden);
            }
            (born, image_name(h).or_else(|| snapshot_name(pid)).is_none_or(|n| set.hides(&n)))
        })
        .unwrap_or_else(|| (0, snapshot_name(pid).is_none_or(|n| set.hides(&n))));
        if self.names.len() >= MAX_TRACKED {
            self.names.clear();
        }
        self.names.insert(pid, (born, hidden, now));
        hidden
    }

    pub(crate) fn fill(&self) -> [u8; 3] {
        self.set.color()
    }

    pub(crate) fn layers(&mut self, area: [i32; 4], skip: Option<HWND>) -> Option<Vec<Layer>> {
        let rect = RECT { left: area[0], top: area[1], right: area[0].saturating_add(area[2]), bottom: area[1].saturating_add(area[3]) };
        if !fill_windows(&mut self.hwnds) {
            return None;
        }
        let skip = skip.unwrap_or_default();
        let hwnds = std::mem::take(&mut self.hwnds);
        let placed: Vec<Layer> = hwnds.iter().filter(|&&h| h != skip).filter_map(|&h| self.place(h, &rect)).collect();
        self.hwnds = hwnds;
        Some(stack(placed, &rect))
    }

    fn place(&mut self, hwnd: HWND, area: &RECT) -> Option<Layer> {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return None;
        }
        let mut cbuf = [0u16; 64];
        let class = class_utf16(hwnd, &mut cbuf);
        if is_in(class, &[OWN_BORDER]) {
            return None;
        }
        let desktop = is_in(class, &DESKTOPS);
        let hide = if desktop {
            self.set.desktop
        } else if is_in(class, &TASKBARS) {
            self.set.taskbar
        } else if is_in(class, &SWITCHERS) {
            !self.set.apps.is_empty()
        } else {
            self.app_hidden(hwnd, class)
        };
        if (desktop && hide) || unsafe { IsIconic(hwnd) }.as_bool() || cloaked(hwnd) {
            return None;
        }
        let mut wr = RECT::default();
        let window_known = unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok();
        let mut frame = RECT::default();
        let frame_known = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut _, size_of::<RECT>() as u32) }.is_ok();
        let rect = match (window_known, frame_known) {
            (true, true) if hide => protected_bounds(wr, frame),
            (_, true) => frame,
            (true, false) => wr,
            (false, false) => return None,
        };
        if rect.right <= rect.left || rect.bottom <= rect.top || !overlaps(&rect, area) {
            return None;
        }
        let mut affinity = 0u32;
        if unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok() && affinity == WDA_EXCLUDEFROMCAPTURE.0 {
            return None;
        }
        Some(Layer { hwnd: hwnd.0 as isize, rect, step: if hide { Step::Fill } else { Step::Capture } })
    }

    fn radius(&self, hwnd: HWND, rect: &RECT, style: u32) -> i32 {
        unsafe {
            if IsZoomed(hwnd).as_bool() {
                return 0;
            }
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() && info.rcMonitor == *rect {
                return 0;
            }
            let mut pref = DWMWCP_DEFAULT;
            let known = DwmGetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &mut pref as *mut DWM_WINDOW_CORNER_PREFERENCE as *mut _, size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32).is_ok();
            let framed = style & WS_CAPTION.0 == WS_CAPTION.0 || style & WS_THICKFRAME.0 != 0;
            let dip = match pref {
                DWMWCP_ROUND if known => 8,
                DWMWCP_ROUNDSMALL if known => 4,
                DWMWCP_DEFAULT if self.win11 && framed => 8,
                _ => 0,
            };
            (dip * GetDpiForWindow(hwnd).max(96) as i32 + 48) / 96
        }
    }
}
