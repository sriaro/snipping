use crate::app_convert::reveal_in_explorer;
use crate::menu::{self, FramePacer, LayeredDib, MenuPal};
use crate::settings::{self, *};
use crate::text::{self, Text};
use crate::toolbar::{self, rrect, rrect4};
use crate::{config, icon, theme};
use std::cell::RefCell;
use std::iter::from_fn;
use std::mem::{replace, size_of, take};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};
use tiny_skia::*;
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
use windows::core::{BOOL, PCWSTR, w};

const W: f32 = 456.0;
const SHADOW: f32 = 26.0;
const BLUR: f32 = 18.0;
const DROP: f32 = 5.0;
const RADIUS: f32 = 12.0;
const TITLE_H: f32 = 40.0;
const PAD: f32 = 24.0;
const ICON: f32 = 28.0;
const GAP: f32 = 14.0;
const HEAD_PX: f32 = 16.0;
const BODY_PX: f32 = 13.5;
const SMALL_PX: f32 = 12.5;
const BTN_H: f32 = 32.0;
const FOOT_H: f32 = 64.0;
const ANIM_MS: f32 = 180.0;
const ANIM_TIMER: usize = 1;
const WM_FRAME: u32 = WM_APP + 1;
const HEAD_LINES: usize = 3;
const TEXT_LINES: usize = 10;
const PATH_LINES: usize = 4;
const WHY_LINES: usize = 3;
const MAX_ROWS: usize = 6;
const MAX_LINE: usize = 2_000;
const KEY_GRACE_MS: u128 = 350;
const SCREEN_MARGIN: f32 = 24.0;

#[derive(Clone)]
enum Block {
    Text(String),
    Path(String),
    Row { name: String, why: String },
}

#[derive(Clone)]
struct Notice {
    heading: String,
    blocks: Vec<Block>,
    copy: String,
}

fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn pieces(mut rest: &str, path: bool) -> impl Iterator<Item = &str> {
    from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let bytes = rest.as_bytes();
        let end = bytes
            .iter()
            .enumerate()
            .find_map(|(i, &b)| {
                if i > 0 && bytes[i - 1] == b' ' && b != b' ' {
                    Some(i)
                } else if path && matches!(b, b'\\' | b'/') {
                    Some(i + 1)
                } else {
                    None
                }
            })
            .unwrap_or(bytes.len());
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(piece)
    })
}

fn wrap(t: &Text, s: &str, px: f32, max_w: f32, path: bool, most: usize) -> Vec<String> {
    let mut out = Vec::new();
    for hard in s.split('\n') {
        if out.len() >= most {
            break;
        }
        let trimmed = hard.trim_end();
        let hard = trimmed.char_indices().nth(MAX_LINE).map_or(trimmed, |(i, _)| &trimmed[..i]);
        if hard.is_empty() {
            out.push(String::new());
            continue;
        }
        let (mut line, mut width) = (String::new(), 0.0f32);
        for piece in pieces(hard, path) {
            let visible = piece.trim_end_matches(' ');
            let prefix = (visible.len() > 48 && px >= 0.0 && px.is_finite() && visible.is_ascii())
                .then(|| span(t, &visible[..48], px));
            let vw = prefix.filter(|&width| width > max_w).unwrap_or_else(|| span(t, visible, px));
            if !line.is_empty() && width + vw > max_w {
                out.push(line.trim_end().to_string());
                if out.len() == most {
                    return out;
                }
                line.clear();
                width = 0.0;
            }
            if vw > max_w {
                for g in visible.graphemes(true) {
                    let gw = span(t, g, px);
                    if !line.is_empty() && width + gw > max_w {
                        out.push(take(&mut line));
                        if out.len() == most {
                            return out;
                        }
                        width = 0.0;
                    }
                    line.push_str(g);
                    width += gw;
                }
                if piece.len() > visible.len() && !line.is_empty() {
                    line.push(' ');
                    width += span(t, " ", px);
                }
            } else {
                line.push_str(piece);
                width += span(t, piece, px);
            }
        }
        if !line.is_empty() {
            out.push(line.trim_end().to_string());
        }
    }
    out
}

fn span(t: &Text, s: &str, px: f32) -> f32 {
    if text::needs_shaping(s)
        && let Some(w) = t.measure_system(s, px)
    {
        return w;
    }
    t.advance(s, px)
}

fn cap(mut lines: Vec<String>, n: usize, t: &Text, px: f32, max_w: f32, keep_tail: bool) -> Vec<String> {
    if lines.len() <= n || n == 0 {
        return lines;
    }
    let line = if keep_tail {
        lines.drain(..lines.len() - n);
        &mut lines[0]
    } else {
        lines.truncate(n);
        &mut lines[n - 1]
    };
    let ellipsis = span(t, "…", px);
    let parts: Vec<_> = line.graphemes(true).map(|g| (g.len(), span(t, g, px))).collect();
    let mut width: f32 = parts.iter().map(|p| p.1).sum();
    let mut parts = parts.into_iter();
    let mut removed = 0;
    while width + ellipsis > max_w {
        let next = if keep_tail { parts.next() } else { parts.next_back() };
        let Some((bytes, part_width)) = next else { break };
        removed += bytes;
        width -= part_width;
    }
    if keep_tail {
        line.replace_range(..removed, "…");
    } else {
        line.truncate(line.len() - removed);
        line.push('…');
    }
    lines
}

#[derive(Clone, Copy)]
enum Tone {
    Ink,
    Soft,
    Hint,
}

enum Cmd {
    Text { x: f32, y: f32, s: String, px: f32, bold: bool, tone: Tone },
    Chip([f32; 4]),
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Reveal,
    Copy,
    Ok,
}

struct Btn {
    rect: [f32; 4],
    act: Act,
    label: String,
    primary: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Close,
    Button(usize),
}

struct Plan {
    w: f32,
    h: f32,
    title_h: f32,
    foot_y: f32,
    icon: [f32; 4],
    cmds: Vec<Cmd>,
    buttons: Vec<Btn>,
    close: [f32; 4],
}

fn plan(n: &Notice, (reg, bold): (&Text, &Text), s: f32, reveal: bool, copied: bool, max_h: f32) -> Plan {
    let w = (W * s).round();
    let x0 = (PAD + ICON + GAP) * s;
    let col = w - x0 - PAD * s;
    let title_h = TITLE_H * s;
    let mut cmds = Vec::new();
    let mut y = title_h + 8.0 * s;
    let push = |cmds: &mut Vec<Cmd>, lines: Vec<String>, x: f32, y: &mut f32, (lh, px, is_bold, tone): (f32, f32, bool, Tone)| {
        for line in lines {
            cmds.push(Cmd::Text { x, y: *y, s: line, px, bold: is_bold, tone });
            *y += lh;
        }
    };
    let fit = |f: &Text, s: &str, px: f32, n: usize| cap(wrap(f, s, px, col, false, n + 1), n, f, px, col, false);

    let hp = HEAD_PX * s;
    let head_lh = (bold.line_height(hp) * 1.1).round();
    let head_top = y;
    push(&mut cmds, fit(bold, &n.heading, hp, HEAD_LINES), x0, &mut y, (head_lh, hp, true, Tone::Ink));
    let isz = ICON * s;
    let icon = [PAD * s, head_top + (head_lh - isz) / 2.0, isz, isz];

    let (bp, sp) = (BODY_PX * s, SMALL_PX * s);
    let lh = |p| (reg.line_height(p) + 3.0 * s).round();
    let (body_lh, small_lh) = (lh(bp), lh(sp));
    let limit = max_h - (22.0 * s + FOOT_H * s + 8.0 * s + small_lh);
    let lines_in = |from: f32, lh: f32| ((limit - from) / lh).floor().max(1.0) as usize;
    let (mut rows, mut hidden, mut first, mut full) = (0, 0, true, false);
    for b in &n.blocks {
        if full || (matches!(b, Block::Row { .. }) && {
            rows += 1;
            rows > MAX_ROWS
        }) {
            hidden += 1;
            continue;
        }
        let top = y + if first || matches!(b, Block::Row { .. }) { 8.0 } else { 10.0 } * s;
        let mut fits_or_hide = |need_h: f32| -> bool {
            let over = !first && top + need_h > limit;
            if over {
                (full, hidden) = (true, hidden + 1);
            }
            !over
        };
        match b {
            Block::Text(t) => {
                let lines = wrap(reg, t, bp, col, false, TEXT_LINES + 1);
                let fits = lines.len().min(TEXT_LINES);
                if !fits_or_hide(fits as f32 * body_lh) {
                    continue;
                }
                let room = lines_in(top, body_lh);
                full = fits > room;
                y = top;
                push(&mut cmds, cap(lines, TEXT_LINES.min(room), reg, bp, col, false), x0, &mut y, (body_lh, bp, false, Tone::Soft));
            }
            Block::Path(p) => {
                let (pad_x, pad_y) = (10.0 * s, 7.0 * s);
                let inner = col - 2.0 * pad_x;
                let lines = wrap(reg, p, sp, inner, true, usize::MAX);
                let fits = lines.len().min(PATH_LINES);
                if !fits_or_hide(fits as f32 * small_lh + 2.0 * pad_y) {
                    continue;
                }
                let room = lines_in(top + 2.0 * pad_y, small_lh);
                full = fits > room;
                let lines = cap(lines, PATH_LINES.min(room), reg, sp, inner, true);
                let h = lines.len() as f32 * small_lh + 2.0 * pad_y;
                cmds.push(Cmd::Chip([x0, top, col, h]));
                let mut py = top + pad_y;
                push(&mut cmds, lines, x0 + pad_x, &mut py, (small_lh, sp, false, Tone::Ink));
                y = top + h;
            }
            Block::Row { name, why } => {
                let names = cap(wrap(bold, name, bp, col, true, 3), 2, bold, bp, col, false);
                let whys = if why.is_empty() { Vec::new() } else { fit(reg, why, sp, WHY_LINES) };
                if !fits_or_hide(names.len() as f32 * body_lh + whys.len() as f32 * small_lh) {
                    continue;
                }
                y = top;
                push(&mut cmds, names, x0, &mut y, (body_lh, bp, true, Tone::Ink));
                push(&mut cmds, whys, x0, &mut y, (small_lh, sp, false, Tone::Hint));
            }
        }
        first = false;
    }
    if hidden > 0 {
        y += 8.0 * s;
        push(&mut cmds, vec![format!("… and {hidden} more")], x0, &mut y, (small_lh, sp, false, Tone::Hint));
    }

    let foot_y = (y.max(icon[1] + icon[3]) + 22.0 * s).ceil();
    let foot_h = FOOT_H * s;
    let h = (foot_y + foot_h).ceil();
    let bh = BTN_H * s;
    let by = (foot_y + (foot_h - bh) / 2.0).round();
    let mut buttons = Vec::new();
    let mut right = w - 20.0 * s;
    let copy = if copied { "Copied" } else { "Copy" };
    let wanted = [(Act::Ok, "OK", true, true), (Act::Copy, copy, false, true), (Act::Reveal, "Show in folder", false, reveal)];
    for (act, label, primary, _) in wanted.into_iter().filter(|w| w.3) {
        let font = if primary { bold } else { reg };
        let bw = (font.advance(label, bp) + 36.0 * s).max(84.0 * s).round();
        buttons.push(Btn { rect: [right - bw, by, bw, bh], act, label: label.to_string(), primary });
        right -= bw + 8.0 * s;
    }
    buttons.reverse();

    let close = [w - (8.0 + 36.0) * s, ((title_h - 28.0 * s) / 2.0).round(), 36.0 * s, 28.0 * s];
    Plan { w, h, title_h, foot_y, icon, cmds, buttons, close }
}

fn hit_at(p: &Plan, x: f32, y: f32) -> Option<Hit> {
    if rect_contains(p.close, x, y) {
        return Some(Hit::Close);
    }
    p.buttons.iter().position(|b| rect_contains(b.rect, x, y)).map(Hit::Button)
}

#[derive(Default, Clone, Copy)]
struct View {
    hover: Option<Hit>,
    press: Option<Hit>,
    focus: usize,
    kbd: bool,
}

fn tone_colour(t: Tone, c: &MenuPal) -> [u8; 3] {
    match t {
        Tone::Ink => c.ink,
        Tone::Soft => mix(c.ink, c.hint, 0.3),
        Tone::Hint => mix(c.ink, c.hint, 0.55),
    }
}

fn shadow(pix: &mut Pixmap, m: f32, bw: f32, bh: f32, radius: f32, s: f32, dark: bool) {
    let layers = (BLUR * s).round().max(1.0) as i32;
    let peak = if dark { 0.50 } else { 0.20 };
    for i in 1..=layers {
        let t = (layers - i) as f32 / layers as f32;
        let a = 3.0 * peak / layers as f32 * t * t;
        if a < 0.002 {
            continue;
        }
        let e = i as f32;
        let Some(colour) = Color::from_rgba(0.0, 0.0, 0.0, a.min(1.0)) else {
            continue;
        };
        let mut p = Paint { anti_alias: true, ..Default::default() };
        p.set_color(colour);
        fill_round_rect(pix, [m - e, m - e + DROP * s, bw + 2.0 * e, bh + 2.0 * e], radius + e, &p);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Contrast {
    back: [u8; 3],
    ink: [u8; 3],
    face: [u8; 3],
    face_ink: [u8; 3],
    hot: [u8; 3],
    hot_ink: [u8; 3],
}

fn system_contrast() -> Option<Contrast> {
    #[repr(C)]
    struct HighContrast {
        size: u32,
        flags: u32,
        scheme: *mut u16,
    }
    let mut hc = HighContrast { size: size_of::<HighContrast>() as u32, flags: 0, scheme: null_mut() };
    let ptr = Some((&mut hc as *mut HighContrast).cast());
    if unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.size, ptr, Default::default()) }.is_err() || hc.flags & 1 == 0 {
        return None;
    }
    let c = |i| {
        let v = unsafe { GetSysColor(i) };
        [(v & 0xFF) as u8, (v >> 8 & 0xFF) as u8, (v >> 16 & 0xFF) as u8]
    };
    Some(Contrast { back: c(COLOR_WINDOW), ink: c(COLOR_WINDOWTEXT), face: c(COLOR_BTNFACE), face_ink: c(COLOR_BTNTEXT), hot: c(COLOR_HIGHLIGHT), hot_ink: c(COLOR_HIGHLIGHTTEXT) })
}

#[allow(clippy::too_many_arguments)]
fn draw(
    p: &Plan, (reg, bold): (&Text, &Text), logo: &Pixmap, dark: bool, s: f32, v: &View, backdrop: Option<&Pixmap>, contrast: Option<&Contrast>,
) -> Option<Pixmap> {
    let id = Transform::identity();
    let c = menu::pal(dark);
    let m = (SHADOW * s).round();
    let mut pix = Pixmap::new((p.w + 2.0 * m) as u32, (p.h + 2.0 * m) as u32)?;
    let (radius, line) = (RADIUS * s, s.max(1.0));
    let at = |r: [f32; 4]| [r[0] + m, r[1] + m, r[2], r[3]];
    if let Some(k) = contrast {
        let body = rrect(m, m, p.w, p.h, radius)?;
        pix.fill_p(&body, &paint(k.back, 255));
        let rr = [m + line / 2.0, m + line / 2.0, p.w - line, p.h - line];
        pix.stroke_rr(rr, radius - line / 2.0, &paint(k.ink, 255), line);
        pix.fill_box([m, m + p.foot_y, p.w, line], &paint(k.ink, 255));
    } else {
        shadow(&mut pix, m, p.w, p.h, radius, s, dark);
        let veil = backdrop.map_or(0, |b| {
            let data = b.data();
            let (mut sum, mut n) = (0.0f32, 0.0f32);
            for px in data.as_chunks::<4>().0.iter().step_by((data.len() / 4 / 2_000).max(1)) {
                sum += 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;
                n += 1.0;
            }
            let luma = if n > 0.0 { sum / n } else { 128.0 };
            let t = if dark { (luma - 70.0) / 115.0 } else { (190.0 - luma) / 120.0 };
            (t.clamp(0.0, 1.0) * 215.0) as u8
        });
        menu::paint_glass_veiled(&mut pix, m, p.w, p.h, radius, s, backdrop, dark, veil)?;
        let frame = toolbar::frame(m, m, p.w, p.h, radius);
        if let (Some(body), Some(mut mask)) = (frame, Mask::new(pix.width(), pix.height())) {
            mask.fill_path(&body, FillRule::Winding, true, id);
            let (col, alpha) = if dark { ([0, 0, 0], 58) } else { ([20, 32, 64], 14) };
            if let Some(r) = Rect::from_xywh(m, m + p.foot_y, p.w, p.h - p.foot_y) {
                pix.fill_rect(r, &paint(col, alpha), id, Some(&mask));
            }
        }
        pix.fill_box([m, m + p.foot_y, p.w, s.floor().max(1.0)], &paint4(c.sep));
    }

    let lp = logo.width() as f32;
    let ly = (m + (p.title_h - lp) / 2.0).round() as i32;
    pix.draw_pixmap((m + 16.0 * s) as i32, ly, logo.as_ref(), &PixmapPaint::default(), id, None);
    let (sm, hc) = (12.0 * s, contrast.map_or_else(|| tone_colour(Tone::Hint, &c), |k| k.ink));
    let (tx, ty) = (m + 24.0 * s + lp, m + (p.title_h - reg.line_height(sm)) / 2.0);
    reg.draw(&mut pix, "Snipping", tx, ty, sm, hc);

    let cl = at(p.close);
    let cl_hot = v.hover == Some(Hit::Close);
    if cl_hot {
        let pa = if v.press == Some(Hit::Close) { 200 } else { 255 };
        let fill = contrast.map_or_else(|| paint([196, 43, 28], pa), |k| paint(k.hot, 255));
        fill_round_rect(&mut pix, cl, 7.0 * s, &fill);
    }
    let cc = contrast.map_or(if cl_hot { [255; 3] } else { c.ink }, |k| if cl_hot { k.hot_ink } else { k.ink });
    stroke_cross(&mut pix, [cl[0] + cl[2] / 2.0, cl[1] + cl[3] / 2.0], 4.2 * s, cc, &cap_stroke(1.4 * s));

    let [ix, iy, isz, _] = at(p.icon);
    let icx = ix + isz / 2.0;
    let tri = [(icx, iy + 0.10 * isz), (ix + 0.95 * isz, iy + 0.86 * isz), (ix + 0.05 * isz, iy + 0.86 * isz)];
    if let Some(tri) = menu::polyline(&tri, true) {
        let grad = menu::gradient(iy, iy + isz, &[(0.0, [255, 208, 72, 255]), (1.0, [248, 158, 16, 255])]);
        let fill = contrast.map_or(grad, |k| paint(k.ink, 255));
        pix.fill_p(&tri, &fill);
        pix.stroke_opt(Some(tri), &fill, &Stroke { width: 2.6 * s, line_join: LineJoin::Round, ..Default::default() });
    }
    let w_ink = paint(contrast.map_or([58, 38, 4], |k| k.back), 255);
    pix.stroke_opt(menu::polyline(&[(icx, iy + 0.36 * isz), (icx, iy + 0.60 * isz)], false), &w_ink, &cap_stroke(2.5 * s));
    pix.fill_circle(icx, iy + 0.72 * isz, 1.5 * s, &w_ink);

    for cmd in &p.cmds {
        match cmd {
            Cmd::Chip(r) => {
                let cr = at(*r);
                if let Some(k) = contrast {
                    pix.stroke_rr(cr, 8.0 * s, &paint(k.ink, 255), line);
                } else if let Some(path) = rrect4(cr, 8.0 * s) {
                    pix.fill_p(&path, &paint(c.ink, if dark { 20 } else { 16 }));
                    pix.stroke_p(&path, &paint(c.ink, 30), line);
                }
            }
            Cmd::Text { x, y, s: text, px, bold: is_bold, tone } => {
                let font = if *is_bold { bold } else { reg };
                let col = contrast.map_or_else(|| tone_colour(*tone, &c), |k| k.ink);
                if font.draw_system(&mut pix, text, m + x, m + y, *px, p.w - x - 8.0 * s, col).is_none() {
                    font.draw(&mut pix, text, m + x, m + y, *px, col);
                }
            }
        }
    }

    let bp = BODY_PX * s;
    for (i, b) in p.buttons.iter().enumerate() {
        let hot = v.hover == Some(Hit::Button(i));
        let r = at(b.rect);
        let Some(path) = rrect4(r, 7.0 * s) else {
            continue;
        };
        let font = if b.primary { bold } else { reg };
        let down = hot && v.press == Some(Hit::Button(i));
        let label_col = if let Some(k) = contrast {
            let (fill, text, edge) = match (b.primary, hot) {
                (true, false) => (k.hot, k.hot_ink, k.hot),
                (false, false) => (k.face, k.face_ink, k.face_ink),
                (true, true) => (k.hot_ink, k.hot, k.hot),
                (false, true) => (k.hot, k.hot_ink, k.hot),
            };
            pix.fill_p(&path, &paint(fill, 255));
            pix.stroke_p(&path, &paint(edge, 255), line);
            text
        } else if b.primary {
            let (a, b_col) = theme::accent(dark);
            let deep = |rgb: [u8; 3]| mix(rgb, [0; 3], 0.30);
            let (top, bot) = (deep(a), deep(b_col));
            let stops = [(0.0, [top[0], top[1], top[2], 255]), (1.0, [bot[0], bot[1], bot[2], 255])];
            let p0 = Point::from_xy(r[0], r[1]);
            let p1 = Point::from_xy(r[0] + r[2], r[1] + r[3]);
            pix.fill_p(&path, &gradient_paint(p0, p1, &stops));
            let dim = if down { 46 } else if hot { 24 } else { 0 };
            if dim > 0 {
                pix.fill_p(&path, &paint([0; 3], dim));
            }
            [255; 3]
        } else {
            let (base, edge, a_map) = if dark { ([255; 3], 26, [12, 38, 20]) } else { ([20, 32, 64], 34, [8, 26, 14]) };
            let alpha = a_map[if down { 0 } else if hot { 1 } else { 2 }];
            pix.fill_p(&path, &paint(base, alpha));
            pix.stroke_p(&path, &paint(base, edge), line);
            c.ink
        };
        let (tw, lh) = (font.advance(&b.label, bp), font.line_height(bp));
        font.draw(&mut pix, &b.label, r[0] + (r[2] - tw) / 2.0, r[1] + (r[3] - lh) / 2.0, bp, label_col);
        if v.kbd && v.focus == i {
            let (pad, rad, w, col, a) = contrast.map_or((2.5 * s, 9.0 * s, 1.6 * s, c.ink, 215), |k| (3.0 * s, 10.0 * s, 2.0 * s, k.ink, 255));
            let fr = [r[0] - pad, r[1] - pad, r[2] + 2.0 * pad, r[3] + 2.0 * pad];
            pix.stroke_rr(fr, rad, &paint(col, a), w);
        }
    }
    Some(pix)
}

struct Dlg {
    hwnd: HWND,
    dib: LayeredDib,
    origin: (i32, i32),
    notice: Notice,
    plan: Plan,
    fonts: (Arc<Text>, Arc<Text>),
    logo: Pixmap,
    dark: bool,
    contrast: Option<Contrast>,
    s: f32,
    backdrop: Option<Pixmap>,
    view: View,
    reveal: Option<String>,
    copied: bool,
    tracking: bool,
    done: bool,
    pic: Option<Pixmap>,
    born: Instant,
    animate: bool,
    pacer: Option<Arc<FramePacer>>,
    placed: bool,
    replace: bool,
    max_h: f32,
    space_down: bool,
    last_reveal: Option<Instant>,
}

impl Drop for Dlg {
    fn drop(&mut self) {
        if let Some(p) = &self.pacer {
            p.stop();
        }
        menu::destroy_window(self.hwnd);
    }
}

thread_local! {
    static STATE: RefCell<Option<Dlg>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Dlg) -> R) -> Option<R> {
    menu::with_tls(&STATE, f)
}

pub fn show(given: &str) {
    let text = &*text::normalize_display(given);
    let mut reader = BOOL(0);
    let screen_reader = unsafe { SystemParametersInfoW(SPI_GETSCREENREADER, 0, Some((&mut reader as *mut BOOL).cast()), Default::default()).is_ok() && reader.as_bool() };
    let shown = if screen_reader {
        false
    } else {
        let clean = unix_lines(text);
        let mut paras = clean.split("\n\n").map(|p| p.trim_matches('\n')).filter(|p| !p.trim().is_empty());
        let first = paras.next().map_or("Snipping", str::trim);
        let list = first.ends_with(':');
        let mut blocks = Vec::new();
        for p in paras {
            let one = p.trim();
            let b = one.as_bytes();
            let is_path = !one.contains('\n') && ((b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || one.starts_with("\\\\"));
            if is_path {
                blocks.push(Block::Path(one.to_string()));
            } else if list {
                for line in p.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    let (name, why) = line.split_once(": ").unwrap_or((line, ""));
                    blocks.push(Block::Row { name: name.trim().to_string(), why: why.trim().to_string() });
                }
            } else {
                blocks.push(Block::Text(p.trim_end().to_string()));
            }
        }
        let notice = Notice { heading: first.trim_end_matches(':').trim_end().to_string(), blocks, copy: unix_lines(given).trim().to_string() };
        catch_unwind(AssertUnwindSafe(|| {
            if STATE.with(|c| c.try_borrow().map_or(true, |g| g.is_some())) {
                return false;
            }
            let _leave = Leave(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) });
            let ok = open(&notice);
            if ok {
                let mut msg = MSG::default();
                while !with(|d| d.done).unwrap_or(true) && unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            ok
        }))
        .unwrap_or(false)
    };
    if !shown {
        let (t, c) = (crate::wide(text), crate::wide("Snipping"));
        unsafe {
            MessageBoxW(None, PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), MB_OK | MB_ICONWARNING);
        }
    }
    crate::mem::release();
}

struct Leave(DPI_AWARENESS_CONTEXT);

impl Drop for Leave {
    fn drop(&mut self) {
        drop(menu::take_tls(&STATE));
        if !self.0.is_invalid() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

fn cursor_monitor() -> ([i32; 4], f32) {
    let mon = unsafe { MonitorFromPoint(menu::cursor(), MONITOR_DEFAULTTONEAREST) };
    let (mut dx, mut dy) = (96u32, 96u32);
    let ok = unsafe { GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) }.is_ok();
    (menu::monitor_work(mon), if ok && dx >= 96 { (dx as f32 / 96.0).clamp(1.0, 4.0) } else { 1.0 })
}

fn app_logo(s: f32, dark: bool) -> Pixmap {
    icon::render((16.0 * s).round().max(16.0) as u32, dark)
}

fn open(n: &Notice) -> bool {
    let (Some(reg), Some(bold)) = (Text::load(), Text::load_semibold()) else {
        return false;
    };
    static ONCE: Once = Once::new();
    let Some(hinst) = menu::register_class(&ONCE, w!("SnippingMessage"), Some(wndproc), Some(IDC_ARROW), true) else {
        return false;
    };
    settings::refresh_motion();
    let dark = config::saved_theme().is_dark();
    let (work, s) = cursor_monitor();
    let reveal = n.blocks.iter().find_map(|b| if let Block::Path(p) = b { Some(p.as_str()) } else { None }).filter(|p| p.starts_with("\\\\") || Path::new(p).exists()).map(str::to_string);
    let max_h = (work[3] - work[1]) as f32 - SCREEN_MARGIN * s;
    let plan = plan(n, (&reg, &bold), s, reveal.is_some(), false, max_h);

    let m = (SHADOW * s).round() as i32;
    let (bw, bh) = (plan.w as i32, plan.h as i32);
    let (ww, wh) = (bw + 2 * m, bh + 2 * m);
    let (mut open_n, mut prev) = (0usize, None);
    while open_n < 64 && let Ok(h) = unsafe { FindWindowExW(None, prev, w!("SnippingMessage"), PCWSTR::null()) } {
        open_n += 1;
        prev = Some(h);
    }
    let off = ((open_n % 6) as f32 * 30.0 * s) as i32;
    let bx = (work[0] + (work[2] - work[0] - bw) / 2 + off).min(work[2] - bw).max(work[0]);
    let by = (work[1] + (work[3] - work[1] - bh) * 9 / 20 + off).min(work[3] - bh).max(work[1]);
    let mut title: Vec<u16> = Vec::new();
    for c in n.heading.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        let mut buf = [0u16; 2];
        let units = c.encode_utf16(&mut buf);
        if title.len() + units.len() > 119 {
            title.push(0x2026);
            break;
        }
        title.extend_from_slice(units);
    }
    title.push(0);
    let contrast = system_contrast();
    let backdrop = contrast.is_none().then(|| menu::grab_backdrop(bx, by, bw, bh, s)).flatten();
    let animate = settings::animations_on();

    let Some((hwnd, dib)) = menu::make_layered_window(WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_APPWINDOW, w!("SnippingMessage"), PCWSTR(title.as_ptr()), [bx - m, by - m, ww, wh], hinst, ww, wh) else {
        return false;
    };
    let focus = plan.buttons.iter().position(|b| b.act == Act::Ok).unwrap_or(0);
    let dlg = Dlg {
        hwnd,
        dib,
        origin: (bx - m, by - m),
        notice: n.clone(),
        plan,
        fonts: (reg, bold),
        logo: app_logo(s, dark),
        dark,
        contrast,
        s,
        backdrop,
        view: View { focus, ..View::default() },
        reveal,
        copied: false,
        tracking: false,
        done: false,
        pic: None,
        born: Instant::now(),
        animate,
        pacer: None,
        placed: false,
        replace: false,
        max_h,
        space_down: false,
        last_reveal: None,
    };
    STATE.with(|c| *c.borrow_mut() = Some(dlg));
    if !redraw() {
        return false;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        if !SetForegroundWindow(hwnd).as_bool() {
            let flash = FLASHWINFO { cbSize: size_of::<FLASHWINFO>() as u32, hwnd, dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG, uCount: 3, dwTimeout: 0 };
            let _ = FlashWindowEx(&flash);
        }
        if animate {
            let paced = FramePacer::start("message-frames", hwnd, WM_FRAME, 0, Some(Duration::from_millis(ANIM_MS as u64 + 2000)));
            if paced.is_none() {
                SetTimer(Some(hwnd), ANIM_TIMER, USER_TIMER_MINIMUM, None);
            }
            with(|d| d.pacer = paced);
        }
    }
    true
}

fn rescale(dpi: u32, to: Option<RECT>) {
    let s = (dpi as f32 / 96.0).clamp(1.0, 4.0);
    let work = to.map_or_else(|| cursor_monitor().0, |r| menu::monitor_work(unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST) }));
    let top_left = to.map(|r| (r.left, r.top));
    if with(|d| {
        if (s - d.s).abs() < 0.01 {
            return false;
        }
        let max_h = (work[3] - work[1]) as f32 - SCREEN_MARGIN * s;
        let plan = plan(&d.notice, (&d.fonts.0, &d.fonts.1), s, d.reveal.is_some(), d.copied, max_h);
        let m = (SHADOW * s).round() as i32;
        if d.dib.resize(plan.w as i32 + 2 * m, plan.h as i32 + 2 * m).is_none() {
            return false;
        }
        (d.plan, d.s, d.max_h, d.logo, d.backdrop, d.replace) = (plan, s, max_h, app_logo(s, d.dark), None, true);
        if let Some(p) = top_left {
            d.origin = p;
        }
        true
    }) == Some(true)
    {
        redraw();
    }
}

fn redraw() -> bool {
    with(|d| d.pic = draw(&d.plan, (&d.fonts.0, &d.fonts.1), &d.logo, d.dark, d.s, &d.view, d.backdrop.as_ref(), d.contrast.as_ref()));
    present()
}

fn present() -> bool {
    with(|d| {
        let pic = d.pic.as_ref()?;
        let t = if !d.animate { 1.0 } else if !d.placed { 0.0 } else { (d.born.elapsed().as_secs_f32() * 1000.0 / ANIM_MS).min(1.0) };
        let frame;
        let shown = if t < 1.0 {
            frame = menu::compose(pic, t, (d.dib.size.0 as f32 / 2.0, d.dib.size.1 as f32 / 2.0), d.s)?;
            &frame
        } else {
            pic
        };
        let mut now = RECT::default();
        let at = if !d.placed || d.replace || unsafe { GetWindowRect(d.hwnd, &mut now) }.is_err() { POINT { x: d.origin.0, y: d.origin.1 } } else { POINT { x: now.left, y: now.top } };
        let place = Some((at, SIZE { cx: d.dib.size.0, cy: d.dib.size.1 }));
        if !d.placed {
            d.born = Instant::now();
        }
        (d.placed, d.replace) = (true, false);
        let pushed = d.dib.present(d.hwnd, shown, 255, place);
        if let Some(p) = &d.pacer {
            p.ack();
        }
        if t >= 1.0 {
            if let Some(p) = d.pacer.take() {
                p.stop();
            }
            unsafe {
                let _ = KillTimer(Some(d.hwnd), ANIM_TIMER);
            }
        }
        Some(pushed)
    })
    .flatten()
    .unwrap_or(false)
}

fn close() {
    if let Some(h) = with(|d| {
        d.done = true;
        take(&mut d.hwnd)
    }) {
        menu::destroy_window(h);
    }
}

fn copy_text() {
    let Some(text) = with(|d| d.notice.copy.clone()) else {
        return;
    };
    if arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).is_ok() {
        with(|d| {
            d.copied = true;
            d.plan = plan(&d.notice, (&d.fonts.0, &d.fonts.1), d.s, d.reveal.is_some(), true, d.max_h);
        });
        redraw();
    }
}

fn activate(hit: Hit) {
    match hit {
        Hit::Close => close(),
        Hit::Button(i) => match with(|d| d.plan.buttons.get(i).map(|b| b.act)).flatten() {
            Some(Act::Ok) => close(),
            Some(Act::Copy) => copy_text(),
            Some(Act::Reveal) => {
                if let Some(path) = with(|d| {
                    d.last_reveal.is_none_or(|t| t.elapsed().as_millis() >= 1_000).then(|| {
                        d.last_reveal = Some(Instant::now());
                        d.reveal.clone()
                    })
                })
                .flatten()
                .flatten()
                {
                    reveal_in_explorer(Path::new(&path));
                }
            }
            None => {}
        },
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    menu::catch_wndproc(hwnd, msg, wp, lp, || handle(hwnd, msg, wp, lp))
}

fn hit_at_lp(d: &Dlg, lp: LPARAM) -> Option<Hit> {
    let (x, y) = menu::signed(lp);
    let m = (SHADOW * d.s).round();
    hit_at(&d.plan, x as f32 - m, y as f32 - m)
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_NCHITTEST => {
            let mut r = RECT::default();
            let (sx, sy) = menu::signed(lp);
            let on = unsafe { GetWindowRect(hwnd, &mut r) }.is_ok()
                && with(|d| {
                    let m = (SHADOW * d.s).round();
                    let (x, y) = ((sx - r.left) as f32 - m, (sy - r.top) as f32 - m);
                    x >= 0.0 && x < d.plan.w && y >= 0.0 && y < d.plan.title_h && hit_at(&d.plan, x, y) != Some(Hit::Close)
                })
                .unwrap_or(false);
            return LRESULT(if on { HTCAPTION } else { HTCLIENT } as isize);
        }
        WM_MOUSEMOVE => {
            let mut track = false;
            let changed = with(|d| {
                let hit = hit_at_lp(d, lp);
                track = !replace(&mut d.tracking, true);
                replace(&mut d.view.hover, hit) != hit
            }) == Some(true);
            if track {
                menu::track_leave(hwnd);
            }
            if changed {
                redraw();
            }
        }
        WM_MOUSELEAVE => {
            if with(|d| {
                d.tracking = false;
                d.view.hover.take().is_some()
            }) == Some(true)
            {
                redraw();
            }
        }
        WM_LBUTTONDOWN => {
            if with(|d| {
                d.view.press = hit_at_lp(d, lp);
                d.view.press
            })
            .flatten()
            .is_some()
            {
                unsafe {
                    SetCapture(hwnd);
                }
                redraw();
            }
        }
        WM_LBUTTONUP => {
            unsafe {
                let _ = ReleaseCapture();
            }
            if let Some(hit) = with(|d| {
                let up = hit_at_lp(d, lp);
                let down = d.view.press.take();
                d.view.hover = up;
                up.filter(|_| up == down)
            })
            .flatten()
            {
                activate(hit);
            } else {
                redraw();
            }
        }
        WM_KEYDOWN => {
            let key = wp.0 as u16;
            let (ctrl, shift) = unsafe { (GetKeyState(VK_CONTROL.0 as i32) < 0, GetKeyState(VK_SHIFT.0 as i32) < 0) };
            let fresh = (lp.0 >> 30) & 1 == 0 && with(|d| d.born.elapsed().as_millis() >= KEY_GRACE_MS) == Some(true);
            match key {
                k if k == VK_ESCAPE.0 => close(),
                k if k == VK_RETURN.0 && fresh => {
                    if let Some(i) = with(|d| d.view.focus) {
                        activate(Hit::Button(i));
                    }
                }
                k if k == VK_SPACE.0 && fresh => {
                    with(|d| d.space_down = true);
                }
                k if k == VK_TAB.0 || k == VK_LEFT.0 || k == VK_RIGHT.0 => {
                    let back = key == VK_LEFT.0 || (key == VK_TAB.0 && shift);
                    with(|d| {
                        let n = d.plan.buttons.len().max(1);
                        d.view.focus = if back { (d.view.focus + n - 1) % n } else { (d.view.focus + 1) % n };
                        d.view.kbd = true;
                    });
                    redraw();
                }
                k if ctrl && k == b'C' as u16 => copy_text(),
                _ => {}
            }
        }
        WM_KEYUP if wp.0 as u16 == VK_SPACE.0 => {
            if let Some(i) = with(|d| take(&mut d.space_down).then_some(d.view.focus)).flatten() {
                activate(Hit::Button(i));
            }
        }
        WM_FRAME | WM_TIMER if msg == WM_FRAME || wp.0 == ANIM_TIMER => {
            present();
        }
        WM_ENTERSIZEMOVE => {
            if with(|d| d.backdrop.take().is_some()) == Some(true) {
                redraw();
            }
        }
        WM_ACTIVATE if wp.0 & 0xFFFF == 0 => unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        },
        WM_DPICHANGED => {
            let to = unsafe { (lp.0 as *const RECT).as_ref() }.copied();
            rescale((wp.0 & 0xFFFF) as u32, to);
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
            let named = msg == WM_SETTINGCHANGE && lp.0 != 0 && unsafe { PCWSTR(lp.0 as *const u16).to_string() }.is_ok_and(|n| n == "ImmersiveColorSet");
            let dark = named.then(|| config::saved_theme().is_dark());
            let contrast = system_contrast();
            if with(|d| {
                let was = (d.dark, d.contrast);
                (d.dark, d.contrast) = (dark.unwrap_or(d.dark), contrast);
                if was.0 != d.dark {
                    d.logo = app_logo(d.s, d.dark);
                }
                was != (d.dark, d.contrast)
            }) == Some(true)
            {
                redraw();
            }
        }
        WM_CLOSE => close(),
        WM_DESTROY => {
            with(|d| (d.done, d.hwnd) = (true, HWND::default()));
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}
