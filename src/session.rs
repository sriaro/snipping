use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const GRACE: Duration = Duration::from_secs(25);

const LOOK: Duration = Duration::from_millis(50);

const SAVERS: usize = 4;

const REASON: PCWSTR = w!("Saving a screen recording.");

struct Hooks {
    busy: fn() -> bool,
    end: Box<dyn Fn(bool) + Send>,
    step: fn(),
    theme: Box<dyn Fn() + Send>,
    grace: Duration,
}

thread_local! {
    static HOOKS: RefCell<Option<Hooks>> = const { RefCell::new(None) };
}

static ENDING: AtomicBool = AtomicBool::new(false);

pub fn ending() -> bool {
    ENDING.load(Ordering::Acquire)
}

pub fn watch(busy: fn() -> bool, end: impl Fn(bool) + Send + 'static, step: fn(), theme: impl Fn() + Send + 'static) {
    start(Hooks { busy, end: Box::new(end), step, theme: Box::new(theme), grace: GRACE }, |_| {});
}

fn start(hooks: Hooks, made: impl FnOnce(Option<isize>) + Send + 'static) {
    let _ = std::thread::Builder::new().name("snipping-session".into()).spawn(move || {
        HOOKS.with(|h| *h.borrow_mut() = Some(hooks));
        let hwnd = window();
        made(hwnd.map(|h| h.0 as isize));
        if hwnd.is_some() {
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    });
}

fn window() -> Option<HWND> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let hinst = crate::menu::register_class(&ONCE, w!("SnippingSession"), Some(wndproc), None, true)?;
    unsafe { CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("SnippingSession"), w!("Snipping"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None) }.ok()
}

fn with<R>(f: impl FnOnce(&Hooks) -> R) -> Option<R> {
    HOOKS.with(|c| {
        let h = c.try_borrow().ok()?;
        h.as_ref().map(f)
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_QUERYENDSESSION => {
            if with(|h| (h.busy)()).unwrap_or(false) {
                let _ = unsafe { ShutdownBlockReasonCreate(hwnd, REASON) };
            }
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                with(|h| end_of_session(hwnd, h, lparam.0 as u32 & ENDSESSION_CLOSEAPP != 0));
            }
            let _ = unsafe { ShutdownBlockReasonDestroy(hwnd) };
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if lparam.0 != 0 && unsafe { PCWSTR(lparam.0 as *const u16).to_string() }.is_ok_and(|name| name == "ImmersiveColorSet") {
                with(|h| (h.theme)());
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => LRESULT(0),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

struct Saver {
    go: std::sync::mpsc::Sender<()>,
    done: std::sync::mpsc::Receiver<()>,
    busy: bool,
}

impl Saver {
    fn start(step: fn()) -> Option<Saver> {
        let (go, going) = std::sync::mpsc::channel::<()>();
        let (done, finished) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("snipping-session-save".into())
            .spawn(move || {
                while going.recv().is_ok() {
                    step();
                    if done.send(()).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Saver { go, done: finished, busy: false })
    }

    fn settled(&mut self) -> bool {
        self.busy = self.busy && matches!(self.done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        !self.busy
    }

    fn run(&mut self, wait: Duration) -> Option<bool> {
        self.go.send(()).ok()?;
        self.busy = match self.done.recv_timeout(wait) {
            Ok(()) => false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => true,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        };
        Some(!self.busy)
    }
}

fn service_saver(savers: &mut Vec<Saver>, wait: Duration, start: impl FnOnce() -> Option<Saver>) -> bool {
    let index = match savers.iter_mut().position(Saver::settled) {
        Some(i) => i,
        None if savers.len() < SAVERS => {
            let Some(saver) = start() else { return true };
            savers.push(saver);
            savers.len() - 1
        }
        None => return true,
    };
    if let Some(quick) = savers[index].run(wait) {
        return quick;
    }
    savers.swap_remove(index);
    true
}

fn end_of_session(hwnd: HWND, h: &Hooks, closing_app: bool) {
    let busy = (h.busy)();
    if busy {
        let _ = unsafe { ShutdownBlockReasonCreate(hwnd, REASON) };
        ENDING.store(true, Ordering::Release);
    }
    (h.end)(closing_app);
    if !busy {
        return;
    }
    let until = Instant::now() + h.grace;
    let mut savers: Vec<Saver> = Vec::new();
    loop {
        let wait = until.saturating_duration_since(Instant::now()).min(LOOK);
        if wait.is_zero() {
            break;
        }
        let quick = service_saver(&mut savers, wait, || Saver::start(h.step));
        if !(h.busy)() {
            break;
        }
        if quick {
            std::thread::sleep(until.saturating_duration_since(Instant::now()).min(LOOK));
        }
    }
    ENDING.store(false, Ordering::Release);
}
