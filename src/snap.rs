use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{ClientToScreen, EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;

pub struct SnapWin {
    pub rect: [f32; 4],
    pub client: Option<[f32; 4]>,
    pub children: Vec<[f32; 4]>,
}

struct State {
    skip: HWND,
    out: Vec<SnapWin>,
    frame: (i32, i32, i32, i32),
    kids: Vec<[f32; 4]>,
}

fn to_frame(r: RECT, frame: (i32, i32, i32, i32), min: i32) -> Option<[f32; 4]> {
    let (fx, fy, fw, fh) = frame;
    let x = |v: i32| v.saturating_sub(fx).clamp(0, fw.max(0));
    let y = |v: i32| v.saturating_sub(fy).clamp(0, fh.max(0));
    let (x0, y0, x1, y1) = (x(r.left), y(r.top), x(r.right), y(r.bottom));
    (x1 - x0 >= min && y1 - y0 >= min).then_some([x0 as f32, y0 as f32, x1 as f32, y1 as f32])
}

fn window_rect(hwnd: HWND, extended: bool) -> Option<RECT> {
    let mut r = RECT::default();
    let found = unsafe {
        (extended && DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut _, size_of::<RECT>() as u32).is_ok())
            || GetWindowRect(hwnd, &mut r).is_ok()
    };
    found.then_some(r)
}

fn client_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetClientRect(hwnd, &mut r) }.ok()?;
    let mut a = POINT { x: r.left, y: r.top };
    let mut b = POINT { x: r.right, y: r.bottom };
    (unsafe { ClientToScreen(hwnd, &mut a) }.as_bool() && unsafe { ClientToScreen(hwnd, &mut b) }.as_bool()).then_some(RECT { left: a.x, top: a.y, right: b.x, bottom: b.y })
}

fn inner(rect: [f32; 4], client: [f32; 4]) -> Option<[f32; 4]> {
    let r = [client[0].max(rect[0]), client[1].max(rect[1]), client[2].min(rect[2]), client[3].min(rect[3])];
    (r[1] - rect[1] >= 8.0 && r[2] - r[0] >= 16.0 && r[3] - r[1] >= 16.0).then_some(r)
}

unsafe fn with_state(lparam: LPARAM, f: impl FnOnce(&mut State)) -> BOOL {
    if lparam.0 != 0 {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f(unsafe { &mut *(lparam.0 as *mut State) });
        }));
    }
    true.into()
}

unsafe extern "system" fn on_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        with_state(lparam, |st| {
            if hwnd == st.skip || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_LAYERED.0 != 0 && ex & WS_EX_TRANSPARENT.0 != 0 {
                return;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            let mut cls = [0u16; 64];
            let cn = GetClassNameW(hwnd, &mut cls).max(0) as usize;
            let desktop = ["Progman", "WorkerW"].into_iter().any(|s| s.encode_utf16().eq(cls[..cn].iter().copied()));
            if cloaked != 0 || desktop {
                return;
            }
            let Some(rect) = window_rect(hwnd, true).and_then(|r| to_frame(r, st.frame, 24)) else {
                return;
            };
            st.kids.clear();
            let _ = EnumChildWindows(Some(hwnd), Some(on_child), LPARAM(st as *mut State as isize));
            let children = st
                .kids
                .drain(..)
                .filter_map(|c| {
                    let r = [c[0].max(rect[0]), c[1].max(rect[1]), c[2].min(rect[2]), c[3].min(rect[3])];
                    (r[2] - r[0] >= 16.0 && r[3] - r[1] >= 16.0).then_some(r)
                })
                .collect();
            let client = client_rect(hwnd).and_then(|r| to_frame(r, st.frame, 16)).and_then(|c| inner(rect, c));
            st.out.push(SnapWin { rect, client, children });
        })
    }
}

unsafe extern "system" fn on_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        with_state(lparam, |st| {
            if st.kids.len() < 200 && IsWindowVisible(hwnd).as_bool()
                && let Some(rect) = window_rect(hwnd, false).and_then(|r| to_frame(r, st.frame, 16))
            {
                st.kids.push(rect);
            }
        })
    }
}

unsafe extern "system" fn on_monitor(_: HMONITOR, _: HDC, r: *mut RECT, lparam: LPARAM) -> BOOL {
    if r.is_null() {
        return true.into();
    }
    unsafe {
        with_state(lparam, |st| {
            if let Some(rect) = to_frame(*r, st.frame, 24) {
                st.out.push(SnapWin { rect, client: None, children: Vec::new() });
            }
        })
    }
}

pub fn collect(frame: (i32, i32, i32, i32), skip: Option<HWND>) -> Vec<SnapWin> {
    let mut st = State { skip: skip.unwrap_or_default(), out: Vec::new(), frame, kids: Vec::new() };
    let context = LPARAM(&mut st as *mut State as isize);
    unsafe {
        let _ = EnumWindows(Some(on_window), context);
        let _ = EnumDisplayMonitors(None, None, Some(on_monitor), context);
    }
    st.out
}

fn contains(r: [f32; 4], p: (f32, f32)) -> bool {
    p.0 >= r[0] && p.0 < r[2] && p.1 >= r[1] && p.1 < r[3]
}

pub fn pick(list: &[SnapWin], p: (f32, f32)) -> Option<[f32; 4]> {
    let win = list.iter().find(|w| contains(w.rect, p))?;
    let area = |r: &[f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
    let limit = area(&win.rect) * 0.98;
    let child = win.children.iter().filter(|c| contains(**c, p)).filter_map(|c| {
        let size = area(c);
        (size < limit).then_some((size, *c))
    }).min_by(|a, b| a.0.total_cmp(&b.0));
    Some(child.map(|(_, rect)| rect).or(win.client.filter(|c| contains(*c, p))).unwrap_or(win.rect))
}
