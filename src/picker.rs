use crate::menu::{self, LayeredDib, grab_backdrop, pal};
use crate::settings::{PixExt, fill_round_rect, gradient_paint, paint, rect_contains};
use crate::text::Text;
use crate::toolbar::rrect4;
use std::{cell::RefCell, ffi::c_void, rc::Rc, sync::Arc};
use tiny_skia::*;
use windows::Win32::Foundation::*;
use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
use windows::core::w;

const W: f32 = 244.0;
const H: f32 = 302.0;
const MARGIN: f32 = 2.0;
const SV: [f32; 4] = [16.0, 16.0, 212.0, 150.0];
const HUE: [f32; 4] = [16.0, 178.0, 212.0, 14.0];
const PREVIEW: [f32; 3] = [30.0, 218.0, 13.0];
const HEX: [f32; 4] = [56.0, 204.0, 108.0, 28.0];
const RECENT_Y: f32 = 262.0;
const RECENT: usize = 8;

type Rgb = [u8; 3];
#[derive(PartialEq)]
pub enum Pick {
    Live,
    Commit,
    Cancel,
}

type Callback = Rc<dyn Fn(Rgb, Pick)>;

enum Drag {
    None,
    Sv,
    Hue,
}

struct Popup {
    hwnd: HWND,
    dib: LayeredDib,
    body: [i32; 4],
    scale: f32,
    dark: bool,
    text: Arc<Text>,
    backdrop: Option<Pixmap>,
    h: f32,
    sat: f32,
    val: f32,
    hex: String,
    initial: Rgb,
    drag: Drag,
    sv: Option<(f32, Pixmap)>,
    cb: Callback,
}

thread_local! {
    static STATE: RefCell<Option<Popup>> = const { RefCell::new(None) };
    static RECENTS: RefCell<Vec<Rgb>> = const { RefCell::new(Vec::new()) };
}

fn with<R>(f: impl FnOnce(&mut Popup) -> R) -> Option<R> {
    menu::with_tls(&STATE, f)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> Rgb {
    let h = h.rem_euclid(360.0) / 60.0;
    let (i, f) = (h.floor() as i32 % 6, h - h.floor());
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - s * f), v * (1.0 - s * (1.0 - f)));
    let (r, g, b) = match i {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [(r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8]
}

fn rgb_to_hsv(c: Rgb) -> (f32, f32, f32) {
    let (r, g, b) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max == 0.0 { 0.0 } else { d / max }, max)
}

fn hex_of(c: Rgb) -> String {
    format!("{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

pub fn parse_hex(s: &str) -> Option<Rgb> {
    let t = s.trim().trim_start_matches('#');
    if !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digits = |x: &str| u8::from_str_radix(x, 16).ok();
    match t.len() {
        6 => Some([digits(&t[0..2])?, digits(&t[2..4])?, digits(&t[4..6])?]),
        3 => {
            let d = |i: usize| digits(&t[i..i + 1]).map(|v| v * 17);
            Some([d(0)?, d(1)?, d(2)?])
        }
        _ => None,
    }
}

pub fn show(at: (i32, i32), initial: Rgb, scale: f32, dark: bool, text: Arc<Text>, cb: impl Fn(Rgb, Pick) + 'static) {
    dismiss_silently();
    let (bw, bh) = ((W * scale).round() as i32, (H * scale).round() as i32);
    let wa = menu::work_area(POINT { x: at.0, y: at.1 });
    let x = at.0.clamp(wa[0], (wa[2] - bw).max(wa[0]));
    let y = if at.1 + bh > wa[3] { (wa[3] - bh).max(wa[1]) } else { at.1.max(wa[1]) };
    let m = (MARGIN * scale).round() as i32;
    let (ww, wh) = (bw + 2 * m, bh + 2 * m);
    static ONCE: std::sync::Once = std::sync::Once::new();
    let Some(hinst) = menu::register_class(&ONCE, w!("SnippingPicker"), Some(wndproc), Some(IDC_ARROW), false) else {
        return;
    };
    let Some((hwnd, dib)) = menu::make_layered_window(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("SnippingPicker"), w!(""), [0; 4], hinst, ww, wh) else {
        return;
    };
    let (h, sat, val) = rgb_to_hsv(initial);
    let popup = Popup {
        hwnd,
        dib,
        body: [x, y, bw, bh],
        scale,
        dark,
        text,
        backdrop: grab_backdrop(x, y, bw, bh, scale),
        h,
        sat,
        val,
        hex: hex_of(initial),
        initial,
        drag: Drag::None,
        sv: None,
        cb: Rc::new(cb),
    };
    STATE.with(|c| *c.borrow_mut() = Some(popup));
    render();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        SetCapture(hwnd);
    }
}

fn take() -> Option<Popup> {
    let p = menu::take_tls(&STATE)?;
    unsafe {
        let _ = ReleaseCapture();
    }
    menu::destroy_window(p.hwnd);
    Some(p)
}

pub fn dismiss_silently() {
    let _ = take();
}

pub fn close(commit: bool) {
    let Some(p) = take() else {
        return;
    };
    let rgb = if commit { hsv_to_rgb(p.h, p.sat, p.val) } else { p.initial };
    if commit {
        RECENTS.with(|r| {
            let mut r = r.borrow_mut();
            r.retain(|c| *c != rgb);
            r.insert(0, rgb);
            r.truncate(RECENT);
        });
    }
    (p.cb)(rgb, if commit { Pick::Commit } else { Pick::Cancel });
}

pub fn is_open() -> bool {
    with(|_| ()).is_some()
}

fn render() {
    with(|p| {
        let (s, c) = (p.scale, pal(p.dark));
        let m = MARGIN * s;
        let mut pix = Pixmap::new(p.dib.size.0 as u32, p.dib.size.1 as u32)?;
        menu::paint_glass(&mut pix, m, p.body[2] as f32, p.body[3] as f32, 16.0 * s, s, p.backdrop.as_ref(), p.dark)?;
        let to_px = |r: [f32; 4]| [m + r[0] * s, m + r[1] * s, r[2] * s, r[3] * s];

        let sv = to_px(SV);
        let (sw, sh) = (sv[2].round() as u32, sv[3].round() as u32);
        if p.sv.as_ref().is_none_or(|(h, pm)| *h != p.h || pm.width() != sw || pm.height() != sh) {
            p.sv = Pixmap::new(sw, sh).map(|mut pm| {
                let data = pm.data_mut();
                for y in 0..sh {
                    let v = 1.0 - y as f32 / (sh - 1).max(1) as f32;
                    for x in 0..sw {
                        let [r, g, b] = hsv_to_rgb(p.h, x as f32 / (sw - 1).max(1) as f32, v);
                        let i = ((y * sw + x) * 4) as usize;
                        data[i..i + 4].copy_from_slice(&[r, g, b, 255]);
                    }
                }
                (p.h, pm)
            });
        }
        if let Some((_, pm)) = &p.sv {
            if let Some(path) = rrect4(sv, 8.0 * s) {
                let fill = Paint {
                    shader: Pattern::new(pm.as_ref(), SpreadMode::Pad, FilterQuality::Nearest, 1.0, Transform::from_translate(sv[0], sv[1])),
                    anti_alias: true,
                    ..Default::default()
                };
                pix.fill_p(&path, &fill);
            }
            pix.stroke_rr(sv, 8.0 * s, &paint([255, 255, 255], 40), s.max(1.0));
        }
        let (kx, ky) = (sv[0] + sv[2] * p.sat, sv[1] + sv[3] * (1.0 - p.val));
        if let Some(ring) = PathBuilder::from_circle(kx, ky, 6.5 * s) {
            pix.stroke_p(&ring, &paint([0, 0, 0], 120), 3.0 * s);
            pix.stroke_p(&ring, &paint([255, 255, 255], 255), 1.8 * s);
        }

        let hu = to_px(HUE);
        let stops: [_; 7] = std::array::from_fn(|i| {
            let [r, g, b] = hsv_to_rgb(i as f32 * 60.0, 1.0, 1.0);
            (i as f32 / 6.0, [r, g, b, 255])
        });
        let fill = gradient_paint(Point::from_xy(hu[0], 0.0), Point::from_xy(hu[0] + hu[2], 0.0), &stops);
        fill_round_rect(&mut pix, hu, hu[3] / 2.0, &fill);
        let hx = hu[0] + hu[2] * (p.h / 360.0);
        if let Some(ring) = PathBuilder::from_circle(hx, hu[1] + hu[3] / 2.0, 8.0 * s) {
            pix.fill_p(&ring, &paint(hsv_to_rgb(p.h, 1.0, 1.0), 255));
            pix.stroke_p(&ring, &paint([255, 255, 255], 255), 2.2 * s);
        }

        let cur = hsv_to_rgb(p.h, p.sat, p.val);
        if let Some(circle) = PathBuilder::from_circle(m + PREVIEW[0] * s, m + PREVIEW[1] * s, PREVIEW[2] * s) {
            pix.fill_p(&circle, &paint(cur, 255));
            pix.stroke_p(&circle, &paint([255, 255, 255], 70), s.max(1.0));
        }
        let hexr = to_px(HEX);
        if let Some(path) = rrect4(hexr, 8.0 * s) {
            pix.fill_p(&path, &paint([255, 255, 255], if p.dark { 22 } else { 120 }));
            let edge = if p.hex.len() == 6 && parse_hex(&p.hex).is_some() { c.dim } else { [230, 90, 90] };
            pix.stroke_p(&path, &paint(edge, 120), s.max(1.0));
        }
        let px = 13.0 * s;
        let ty = hexr[1] + hexr[3] / 2.0 - p.text.line_height(px) / 2.0;
        p.text.draw(&mut pix, "#", hexr[0] + 10.0 * s, ty, px, c.dim);
        let hex_x = hexr[0] + 10.0 * s + p.text.measure("#", px) + 3.0 * s;
        p.text.draw(&mut pix, &p.hex, hex_x, ty, px, c.ink);
        let cx = (hex_x + p.text.measure(&p.hex, px) + 1.0 * s).round();
        pix.fill_box([cx, ty + 1.0 * s, 1.5 * s, p.text.line_height(px) - 2.0 * s], &paint(c.ink, 255));

        let recents = RECENTS.with(|r| r.borrow().clone());
        p.text.draw(&mut pix, "Recent", m + 16.0 * s, m + (RECENT_Y - 17.0) * s, 10.5 * s, c.dim);
        for i in 0..RECENT {
            let sw = 20.0 * s;
            let (x, y) = (m + 16.0 * s + i as f32 * (sw + 7.4 * s), m + RECENT_Y * s);
            if let Some(path) = rrect4([x, y, sw, sw], 5.0 * s) {
                let fill = recents.get(i).map_or_else(|| paint([255, 255, 255], if p.dark { 14 } else { 90 }), |col| paint(*col, 255));
                pix.fill_p(&path, &fill);
                pix.stroke_p(&path, &paint([255, 255, 255], 60), s.max(1.0));
            }
        }
        let im = (MARGIN * s).round() as i32;
        let pos = POINT { x: p.body[0] - im, y: p.body[1] - im };
        let size = SIZE { cx: p.dib.size.0, cy: p.dib.size.1 };
        Some(p.dib.present(p.hwnd, &pix, 255, Some((pos, size))))
    });
}

fn pointer(x: f32, y: f32, down: bool) {
    let hit = with(|p| {
        let (lx, ly) = (x / p.scale - MARGIN, y / p.scale - MARGIN);
        if down {
            if !rect_contains([0.0, 0.0, W, H], lx, ly) {
                return Some(false);
            }
            if rect_contains(SV, lx, ly) {
                p.drag = Drag::Sv;
            } else if rect_contains([HUE[0] - 6.0, HUE[1] - 6.0, HUE[2] + 12.0, HUE[3] + 12.0], lx, ly) {
                p.drag = Drag::Hue;
            } else {
                let col = RECENTS.with(|r| {
                    r.borrow().iter().enumerate().find_map(|(i, c)| {
                        rect_contains([16.0 + i as f32 * 27.4, RECENT_Y, 20.0, 20.0], lx, ly).then_some(*c)
                    })
                });
                if let Some(col) = col {
                    (p.h, p.sat, p.val) = rgb_to_hsv(col);
                    return Some(true);
                }
                return None;
            }
        }
        match p.drag {
            Drag::Sv => {
                p.sat = ((lx - SV[0]) / SV[2]).clamp(0.0, 1.0);
                p.val = (1.0 - (ly - SV[1]) / SV[3]).clamp(0.0, 1.0);
                Some(true)
            }
            Drag::Hue => {
                p.h = (((lx - HUE[0]) / HUE[2]).clamp(0.0, 1.0) * 360.0).min(359.99);
                Some(true)
            }
            Drag::None => None,
        }
    })
    .flatten();
    match hit {
        Some(true) => {
            let report = with(|p| {
                let rgb = hsv_to_rgb(p.h, p.sat, p.val);
                p.hex = hex_of(rgb);
                (p.cb.clone(), rgb)
            });
            render();
            if let Some((cb, rgb)) = report {
                cb(rgb, Pick::Live);
            }
        }
        Some(false) => close(true),
        None => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    menu::catch_wndproc(hwnd, msg, wparam, lparam, || match msg {
        WM_LBUTTONDOWN | WM_MOUSEMOVE if msg == WM_LBUTTONDOWN || wparam.0 & 1 != 0 => {
            let (x, y) = menu::signed(lparam);
            pointer(x as f32, y as f32, msg == WM_LBUTTONDOWN);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            with(|p| p.drag = Drag::None);
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(c) = char::from_u32(wparam.0 as u32).filter(|c| c.is_ascii_hexdigit()) {
                let report = with(|p| {
                    if p.hex.len() >= 6 {
                        p.hex.clear();
                    }
                    p.hex.push(c.to_ascii_uppercase());
                    parse_hex(&p.hex).filter(|_| p.hex.len() == 6).map(|rgb| {
                        (p.h, p.sat, p.val) = rgb_to_hsv(rgb);
                        (p.cb.clone(), hsv_to_rgb(p.h, p.sat, p.val))
                    })
                })
                .flatten();
                if let Some((cb, rgb)) = report {
                    cb(rgb, Pick::Live);
                }
                render();
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 || vk == VK_RETURN.0 {
                close(vk == VK_RETURN.0);
            } else if vk == VK_BACK.0 {
                with(|p| p.hex.pop());
                render();
            }
            LRESULT(0)
        }
        WM_ACTIVATE if wparam.0 & 0xFFFF == 0 => {
            close(true);
            LRESULT(0)
        }
        WM_CAPTURECHANGED if HWND(lparam.0 as *mut c_void) != hwnd => {
            if with(|p| p.hwnd == hwnd) == Some(true) {
                close(true);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    })
}
