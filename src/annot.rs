use crate::capture::Frame;
use crate::menu::polyline as line_path;
use crate::par;
use crate::settings::{PixExt, cover, paint, panel_rows, restore, round_stroke};
use crate::shaped::{self, Shaper};
use crate::text::Text;
use std::cell::RefCell;
use std::f32::consts::FRAC_PI_4;
use std::mem::replace;
use std::ops::Range;
use tiny_skia::*;

pub type Pt = (f32, f32);
pub type Color = [u8; 3];

#[derive(Clone, Copy, PartialEq)]
pub enum Tool {
    Rect,
    Ellipse,
    Arrow,
    Pen,
    Marker,
    Mosaic,
    Text,
    Number,
    Eraser,
}

pub const PALETTE: [Color; 16] = [
    [0, 0, 0],
    [127, 127, 127],
    [237, 28, 36],
    [255, 127, 39],
    [255, 242, 0],
    [34, 177, 76],
    [0, 162, 232],
    [63, 72, 204],
    [255, 255, 255],
    [195, 195, 195],
    [136, 0, 21],
    [255, 174, 201],
    [163, 73, 164],
    [185, 122, 87],
    [153, 217, 234],
    [181, 230, 29],
];

#[derive(Clone, Copy)]
pub struct Style {
    pub width: u32,
    pub color: usize,
    pub fill: u8,
    pub arrow: u8,
    pub dash: u8,
    pub mosaic: u8,
    pub custom: Option<Color>,
    pub strength: u8,
    pub bold: u8,
}

impl Style {
    pub fn rgb(&self) -> Color {
        self.custom.unwrap_or(PALETTE[self.color.min(PALETTE.len() - 1)])
    }

    pub fn uses_size(&self, tool: Tool) -> bool {
        match tool {
            Tool::Mosaic => self.fill == 0,
            Tool::Rect | Tool::Ellipse => self.fill != 2,
            _ => true,
        }
    }

    pub fn uses_dash(&self, tool: Tool) -> bool {
        match tool {
            Tool::Rect | Tool::Ellipse => self.fill != 2,
            Tool::Arrow => self.arrow != 4,
            _ => true,
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Self { width: 3, color: 2, fill: 0, arrow: 2, dash: 0, custom: None, mosaic: 0, strength: 5, bold: 0 }
    }
}

impl Tool {
    pub const ALL: [Tool; 9] = [Tool::Rect, Tool::Ellipse, Tool::Arrow, Tool::Pen, Tool::Marker, Tool::Mosaic, Tool::Text, Tool::Number, Tool::Eraser];

    pub fn index(self) -> usize {
        self as usize
    }
}

const MARKER_WIDTH: f32 = 3.4;
const MARKER_ALPHA: u8 = 105;

#[derive(Clone, PartialEq)]
pub enum Annot {
    Rect { a: Pt, b: Pt, color: Color, width: f32, fill: u8, dash: bool },
    Ellipse { a: Pt, b: Pt, color: Color, width: f32, fill: u8, dash: bool },
    Arrow { a: Pt, b: Pt, color: Color, width: f32, style: u8, dash: bool },
    Pen { pts: Vec<Pt>, color: Color, width: f32, dash: bool },
    Marker { pts: Vec<Pt>, color: Color, width: f32 },
    Text { pos: Pt, text: String, preedit: String, color: Color, size: f32, bold: bool, caret: bool },
    Mosaic { a: Pt, b: Pt, pts: Vec<Pt>, brush: f32, blur: bool, block: f32 },
    Number { pos: Pt, n: u32, color: Color, radius: f32 },
}

fn dist_to_segment(p: Pt, a: Pt, b: Pt) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= f32::EPSILON { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0) };
    (p.0 - (a.0 + t * dx)).hypot(p.1 - (a.1 + t * dy))
}

fn snap_angle(a: Pt, p: Pt) -> Pt {
    let (dx, dy) = (p.0 - a.0, p.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return p;
    }
    let ang = (dy.atan2(dx) / FRAC_PI_4).round() * FRAC_PI_4;
    (a.0 + len * ang.cos(), a.1 + len * ang.sin())
}

fn square_end(a: Pt, p: Pt) -> Pt {
    let (dx, dy) = (p.0 - a.0, p.1 - a.1);
    let s = dx.abs().max(dy.abs());
    (a.0 + s * dx.signum(), a.1 + s * dy.signum())
}

fn stroke_end(pts: &mut Vec<Pt>, p: Pt, straight: bool) {
    if straight {
        if let Some(&first) = pts.first() {
            let q = snap_angle(first, p);
            pts.truncate(1);
            pts.push(q);
        }
    } else if let Some(last) = pts.last()
        && (last.0 - p.0).hypot(last.1 - p.1) >= 1.0
    {
        pts.push(p);
    }
}

fn text_w(cx: &Ctx, text: &str, preedit: &str, size: f32, bold: bool) -> Option<f32> {
    cx.shaper.map(|sh| {
        let mut sh = sh.borrow_mut();
        sh.width(text, size, bold) + sh.width(preedit, size, bold)
    })
}

fn text_box_w(cx: &Ctx, text: &str, preedit: &str, size: f32, bold: bool) -> f32 {
    text_w(cx, text, preedit, size, bold).unwrap_or(size * 0.6 * text.chars().count() as f32)
}

fn polyline_hit(pts: &[Pt], p: Pt, reach: f32) -> bool {
    match pts {
        [] => false,
        [one] => (one.0 - p.0).hypot(one.1 - p.1) <= reach,
        _ => pts.windows(2).any(|w| dist_to_segment(p, w[0], w[1]) <= reach),
    }
}

impl Annot {
    pub fn set_end(&mut self, p: Pt, straight: bool) {
        match self {
            Annot::Arrow { a, b, .. } => *b = if straight { snap_angle(*a, p) } else { p },
            Annot::Mosaic { pts, brush, .. } if *brush > 0.0 => stroke_end(pts, p, straight),
            Annot::Rect { a, b, .. } | Annot::Ellipse { a, b, .. } | Annot::Mosaic { a, b, .. } => {
                *b = if straight { square_end(*a, p) } else { p };
            }
            Annot::Pen { pts, .. } | Annot::Marker { pts, .. } => stroke_end(pts, p, straight),
            _ => {}
        }
    }

    pub fn is_tiny(&self) -> bool {
        match self {
            Annot::Mosaic { brush, .. } if *brush > 0.0 => false,
            Annot::Rect { a, b, .. } | Annot::Ellipse { a, b, .. } | Annot::Mosaic { a, b, .. } => (a.0 - b.0).abs().min((a.1 - b.1).abs()) < 3.0,
            Annot::Arrow { a, b, .. } => (a.0 - b.0).hypot(a.1 - b.1) < 4.0,
            _ => false,
        }
    }

    pub fn hit(&self, p: Pt, tol: f32, cx: &Ctx) -> bool {
        match self {
            Annot::Rect { a, b, width, fill, .. } => {
                let bounds @ (x0, y0, x1, y1) = norm(*a, *b);
                let reach = width / 2.0 + tol;
                let inside_inner = p.0 > x0 + reach && p.0 < x1 - reach && p.1 > y0 + reach && p.1 < y1 - reach;
                inside_box(bounds, p, reach) && (*fill != 0 || !inside_inner)
            }
            Annot::Ellipse { a, b, width, fill, .. } => {
                let (d, radius) = ellipse_distance(norm(*a, *b), p);
                (*fill != 0 && d <= 1.0) || (d - 1.0).abs() * radius <= width / 2.0 + tol
            }
            Annot::Arrow { a, b, width, .. } => {
                let tip = (p.0 - b.0).hypot(p.1 - b.1) <= width * 2.5 + tol;
                dist_to_segment(p, *a, *b) <= width / 2.0 + tol + 2.0 || tip
            }
            Annot::Pen { pts, width, .. } => polyline_hit(pts, p, width / 2.0 + tol),
            Annot::Marker { pts, width, .. } => polyline_hit(pts, p, width * MARKER_WIDTH / 2.0 + tol),
            Annot::Text { pos, text, preedit, size, bold, .. } => {
                let w = text_box_w(cx, text, preedit, *size, *bold);
                p.0 >= pos.0 - tol && p.0 <= pos.0 + w + tol && p.1 >= pos.1 - tol && p.1 <= pos.1 + size * 1.3 + tol
            }
            Annot::Mosaic { pts, brush, .. } if *brush > 0.0 => polyline_hit(pts, p, brush / 2.0 + tol),
            Annot::Mosaic { a, b, .. } => inside_box(norm(*a, *b), p, 0.0),
            Annot::Number { pos, radius, .. } => (p.0 - pos.0).hypot(p.1 - pos.1) <= radius + tol,
        }
    }
}

pub fn brush_diameter(level: f32, sc: f32) -> f32 {
    (6.0 + 4.5 * level) * sc
}

pub fn mosaic_block(strength: f32, sc: f32) -> f32 {
    (3.0 + 2.8 * strength) * sc
}

pub fn number_radius(level: f32, sc: f32) -> f32 {
    (8.0 + 1.5 * level) * sc
}

fn nearest_level(f: impl Fn(u32) -> f32, v: f32) -> u32 {
    (1..=12u32).min_by(|a, b| (f(*a) - v).abs().total_cmp(&(f(*b) - v).abs())).unwrap_or(1)
}

fn points_box(pts: &[Pt]) -> Option<[f32; 4]> {
    let first = *pts.first()?;
    Some(pts.iter().fold([first.0, first.1, first.0, first.1], |b, p| [b[0].min(p.0), b[1].min(p.1), b[2].max(p.0), b[3].max(p.1)]))
}

const BOX_HANDLES: [[usize; 2]; 8] = [[0, 0], [1, 0], [2, 0], [2, 1], [2, 2], [1, 2], [0, 2], [0, 1]];

fn box_dragged([left, top, right, bottom]: [f32; 4], handle: usize, p: Pt, square: bool) -> [f32; 4] {
    let [column, row] = BOX_HANDLES.get(handle).copied().unwrap_or([1, 1]);
    let mut corners = [(left, top), (right, bottom)];
    if square && column != 1 && row != 1 {
        let anchor = (corners[1 - column / 2].0, corners[1 - row / 2].1);
        corners = [anchor, square_end(anchor, p)];
    } else {
        if column != 1 {
            corners[column / 2].0 = p.0;
        }
        if row != 1 {
            corners[row / 2].1 = p.1;
        }
    }
    let (x0, y0, x1, y1) = norm(corners[0], corners[1]);
    [x0, y0, x1.max(x0 + 2.0), y1.max(y0 + 2.0)]
}

impl Annot {
    pub fn tool(&self) -> Tool {
        match self {
            Annot::Rect { .. } => Tool::Rect,
            Annot::Ellipse { .. } => Tool::Ellipse,
            Annot::Arrow { .. } => Tool::Arrow,
            Annot::Pen { .. } => Tool::Pen,
            Annot::Marker { .. } => Tool::Marker,
            Annot::Text { .. } => Tool::Text,
            Annot::Mosaic { .. } => Tool::Mosaic,
            Annot::Number { .. } => Tool::Number,
        }
    }

    pub fn editable(&self) -> bool {
        match self {
            Annot::Pen { .. } | Annot::Marker { .. } => false,
            Annot::Mosaic { brush, .. } => *brush <= 0.0,
            _ => true,
        }
    }

    fn contains(&self, p: Pt, tol: f32) -> bool {
        match self {
            Annot::Rect { a, b, width, .. } | Annot::Mosaic { a, b, brush: width, .. } => {
                let reach = if matches!(self, Annot::Rect { .. }) { width / 2.0 + tol } else { tol };
                inside_box(norm(*a, *b), p, reach)
            }
            Annot::Ellipse { a, b, width, .. } => {
                let (d, radius) = ellipse_distance(norm(*a, *b), p);
                (d - 1.0) * radius <= width / 2.0 + tol
            }
            _ => false,
        }
    }

    fn geom(&self, cx: &Ctx) -> Option<[f32; 4]> {
        match self {
            Annot::Mosaic { pts, brush, .. } if *brush > 0.0 => points_box(pts),
            Annot::Rect { a, b, .. } | Annot::Ellipse { a, b, .. } | Annot::Arrow { a, b, .. } | Annot::Mosaic { a, b, .. } => {
                let (x0, y0, x1, y1) = norm(*a, *b);
                Some([x0, y0, x1, y1])
            }
            Annot::Pen { pts, .. } | Annot::Marker { pts, .. } => points_box(pts),
            Annot::Text { pos, text, preedit, size, bold, .. } => {
                let w = text_box_w(cx, text, preedit, *size, *bold);
                Some([pos.0, pos.1, pos.0 + w.max(size * 0.5), pos.1 + size * 1.3])
            }
            Annot::Number { pos, radius, .. } => Some([pos.0 - radius, pos.1 - radius, pos.0 + radius, pos.1 + radius]),
        }
    }

    pub fn bounds(&self, cx: &Ctx) -> Option<[f32; 4]> {
        let g = self.geom(cx)?;
        let pad = match self {
            Annot::Rect { width, fill, .. } | Annot::Ellipse { width, fill, .. } if *fill != 2 => width / 2.0,
            Annot::Pen { width, .. } | Annot::Arrow { width, .. } => width / 2.0,
            Annot::Marker { width, .. } => width * MARKER_WIDTH / 2.0,
            Annot::Mosaic { brush, .. } => brush / 2.0,
            _ => 0.0,
        };
        Some([g[0] - pad, g[1] - pad, g[2] + pad, g[3] + pad])
    }

    pub fn handles(&self, cx: &Ctx) -> impl Iterator<Item = Pt> {
        let mut points = [(0.0, 0.0); BOX_HANDLES.len()];
        let count = match self {
            Annot::Arrow { a, b, .. } => {
                points[..2].copy_from_slice(&[*a, *b]);
                2
            }
            Annot::Text { .. } | Annot::Number { .. } => 0,
            _ => self.geom(cx).map_or(0, |[x0, y0, x1, y1]| {
                let columns = [x0, (x0 + x1) / 2.0, x1];
                let rows = [y0, (y0 + y1) / 2.0, y1];
                points = BOX_HANDLES.map(|[column, row]| (columns[column], rows[row]));
                points.len()
            }),
        };
        points.into_iter().take(count)
    }

    pub fn translate(&mut self, dx: f32, dy: f32) {
        let mv = |p: &mut Pt| *p = (p.0 + dx, p.1 + dy);
        match self {
            Annot::Rect { a, b, .. } | Annot::Ellipse { a, b, .. } | Annot::Arrow { a, b, .. } => {
                mv(a);
                mv(b);
            }
            Annot::Mosaic { a, b, pts, .. } => {
                mv(a);
                mv(b);
                pts.iter_mut().for_each(mv);
            }
            Annot::Pen { pts, .. } | Annot::Marker { pts, .. } => pts.iter_mut().for_each(mv),
            Annot::Text { pos, .. } | Annot::Number { pos, .. } => mv(pos),
        }
    }

    pub fn dragged(&self, h: usize, p: Pt, shift: bool, cx: &Ctx) -> Annot {
        let mut out = self.clone();
        match &mut out {
            Annot::Arrow { a, b, .. } => match h {
                0 => *a = if shift { snap_angle(*b, p) } else { p },
                _ => *b = if shift { snap_angle(*a, p) } else { p },
            },
            Annot::Text { .. } | Annot::Number { .. } => {}
            _ => {
                let Some(g) = self.geom(cx) else { return out };
                let square = shift && (matches!(self, Annot::Rect { .. } | Annot::Ellipse { .. }) || matches!(self, Annot::Mosaic { brush, .. } if *brush <= 0.0));
                let n = box_dragged(g, h, p, square);
                match &mut out {
                    Annot::Mosaic { pts, brush, .. } if *brush > 0.0 => scale_points(pts, g, n),
                    Annot::Pen { pts, .. } | Annot::Marker { pts, .. } => scale_points(pts, g, n),
                    Annot::Rect { a, b, .. } | Annot::Ellipse { a, b, .. } | Annot::Mosaic { a, b, .. } => (*a, *b) = ((n[0], n[1]), (n[2], n[3])),
                    _ => {}
                }
            }
        }
        out
    }

    pub fn set_look(&mut self, st: &Style, sc: f32) {
        let (level, w, dashed) = (st.width as f32, st.width as f32 * sc, st.dash != 0);
        let color = match self {
            Annot::Rect { color, width, fill, dash, .. } | Annot::Ellipse { color, width, fill, dash, .. } => {
                (*width, *fill, *dash) = (w, st.fill, dashed);
                color
            }
            Annot::Arrow { color, width, style, dash, .. } => {
                (*width, *style, *dash) = (w, st.arrow, dashed);
                color
            }
            Annot::Pen { color, width, dash, .. } => {
                (*width, *dash) = (w, dashed);
                color
            }
            Annot::Marker { color, width, .. } => {
                *width = w;
                color
            }
            Annot::Text { pos, color, size, bold, .. } => {
                let new = crate::text_size(st.width, sc);
                pos.1 += (*size - new) * 0.7;
                (*size, *bold) = (new, st.bold != 0);
                color
            }
            Annot::Number { color, radius, .. } => {
                *radius = number_radius(level, sc);
                color
            }
            Annot::Mosaic { brush, blur, block, .. } => {
                (*blur, *block) = (st.mosaic == 1, mosaic_block(st.strength as f32, sc));
                if *brush > 0.0 {
                    *brush = brush_diameter(level, sc);
                }
                return;
            }
        };
        *color = st.rgb();
    }

    pub fn look(&self, base: &Style, sc: f32) -> Style {
        let mut st = *base;
        let sw = |width| nearest_level(|l| l as f32 * sc, width);
        let (color, level) = match self {
            Annot::Rect { color, width, fill, dash, .. } | Annot::Ellipse { color, width, fill, dash, .. } => {
                (st.fill, st.dash) = (*fill, *dash as u8);
                (color, sw(*width))
            }
            Annot::Arrow { color, width, style, dash, .. } => {
                (st.arrow, st.dash) = (*style, *dash as u8);
                (color, sw(*width))
            }
            Annot::Pen { color, width, dash, .. } => {
                st.dash = *dash as u8;
                (color, sw(*width))
            }
            Annot::Marker { color, width, .. } => (color, sw(*width)),
            Annot::Text { color, size, bold, .. } => {
                st.bold = *bold as u8;
                (color, nearest_level(|l| crate::text_size(l, sc), *size))
            }
            Annot::Number { color, radius, .. } => (color, nearest_level(|l| number_radius(l as f32, sc), *radius)),
            Annot::Mosaic { brush, blur, block, .. } => {
                let s_lv = nearest_level(|l| mosaic_block(l as f32, sc), *block) as u8;
                (st.mosaic, st.strength, st.fill) = (*blur as u8, s_lv, u8::from(*brush <= 0.0));
                if *brush > 0.0 {
                    st.width = nearest_level(|l| brush_diameter(l as f32, sc), *brush);
                }
                return st;
            }
        };
        match PALETTE.iter().position(|p| p == color) {
            Some(i) => (st.color, st.custom) = (i, None),
            None => st.custom = Some(*color),
        }
        st.width = level;
        st
    }
}

fn scale_points(pts: &mut [Pt], from: [f32; 4], to: [f32; 4]) {
    let (fw, fh) = (from[2] - from[0], from[3] - from[1]);
    let (sx, sy) = (if fw > 0.5 { (to[2] - to[0]) / fw } else { 1.0 }, if fh > 0.5 { (to[3] - to[1]) / fh } else { 1.0 });
    for p in pts {
        *p = (to[0] + (p.0 - from[0]) * sx, to[1] + (p.1 - from[1]) * sy);
    }
}

pub struct Ctx<'a> {
    pub frame: &'a Frame,
    pub origin: (i32, i32),
    pub text: Option<&'a Text>,
    pub shaper: Option<&'a RefCell<Shaper>>,
    pub scale: f32,
}

fn stroke_dashed(width: f32, dashed: bool) -> Stroke {
    let mut st = round_stroke(width);
    if dashed {
        st.dash = StrokeDash::new(vec![width * 2.6, width * 2.0], 0.0);
    }
    st
}

fn norm(a: Pt, b: Pt) -> (f32, f32, f32, f32) {
    (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
}

fn inside_box((x0, y0, x1, y1): (f32, f32, f32, f32), p: Pt, pad: f32) -> bool {
    p.0 >= x0 - pad && p.0 <= x1 + pad && p.1 >= y0 - pad && p.1 <= y1 + pad
}

fn ellipse_distance((x0, y0, x1, y1): (f32, f32, f32, f32), p: Pt) -> (f32, f32) {
    let (rx, ry) = (((x1 - x0) / 2.0).max(1.0), ((y1 - y0) / 2.0).max(1.0));
    let d = ((p.0 - (x0 + x1) / 2.0) / rx).hypot((p.1 - (y0 + y1) / 2.0) / ry);
    (d, rx.min(ry))
}

fn pixel_bounds([x0, y0, x1, y1]: [f32; 4], pad: f32) -> [i32; 4] {
    [(x0 - pad).floor() as i32, (y0 - pad).floor() as i32, (x1 + pad).ceil() as i32, (y1 + pad).ceil() as i32]
}

fn stroke_curves(pts: &[Pt]) -> impl Iterator<Item = (Pt, Pt)> + '_ {
    pts.iter().skip(1).zip(pts.iter().skip(2)).map(|(&a, &b)| (a, ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)))
}

fn smooth_path(pts: &[Pt]) -> Option<Path> {
    let first = *pts.first()?;
    let mut pb = PathBuilder::new();
    pb.move_to(first.0, first.1);
    for (control, end) in stroke_curves(pts) {
        pb.quad_to(control.0, control.1, end.0, end.1);
    }
    let last = pts[pts.len() - 1];
    pb.line_to(last.0, last.1);
    pb.finish()
}

pub fn draw(pix: &mut Pixmap, a: &Annot, cx: &Ctx) {
    draw_part(pix, a, cx, None);
}

fn fill_tf(pix: &mut Pixmap, path: &Path, p: &Paint<'_>, tf: Transform) {
    pix.fill_path(path, p, FillRule::Winding, tf, None);
}

fn stroke_tf(pix: &mut Pixmap, path: &Path, p: &Paint<'_>, st: &Stroke, tf: Transform) {
    pix.stroke_path(path, p, st, tf, None);
}

fn draw_part(pix: &mut Pixmap, a: &Annot, cx: &Ctx, only: Option<[i32; 4]>) {
    let (ox, oy) = (cx.origin.0 as f32, cx.origin.1 as f32);
    let tf = Transform::from_translate(-ox, -oy);
    match a {
        Annot::Rect { a: p0, b, color, width, fill, dash } | Annot::Ellipse { a: p0, b, color, width, fill, dash } => {
            let (x0, y0, x1, y1) = norm(*p0, *b);
            let rect = Rect::from_ltrb(x0, y0, x1, y1);
            let path = if matches!(a, Annot::Rect { .. }) { rect.map(PathBuilder::from_rect) } else { rect.and_then(PathBuilder::from_oval) };
            if let Some(path) = path {
                if *fill != 0 {
                    fill_tf(pix, &path, &paint(*color, if *fill == 1 { 90 } else { 255 }), tf);
                }
                if *fill != 2 {
                    stroke_tf(pix, &path, &paint(*color, 255), &stroke_dashed(*width, *dash), tf);
                }
            }
        }
        Annot::Arrow { a, b, color, width, style, dash } => {
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = dx.hypot(dy);
            if len < 2.0 {
                return;
            }
            let (ux, uy) = (dx / len, dy / len);
            let hl = (*width * 4.0 + 6.0 * cx.scale).min(len * 0.7);
            let hw = hl * 0.45;
            let base = (b.0 - ux * hl, b.1 - uy * hl);
            let lp = paint(*color, 255);
            if *style == 4 {
                let (nx, ny) = (-uy, ux);
                let (tail, body) = (width * 0.12, width * 0.75);
                let pts = [(a.0 + nx * tail, a.1 + ny * tail), (base.0 + nx * body, base.1 + ny * body), (base.0 + nx * hw, base.1 + ny * hw), *b, (base.0 - nx * hw, base.1 - ny * hw), (base.0 - nx * body, base.1 - ny * body), (a.0 - nx * tail, a.1 - ny * tail)];
                if let Some(p) = line_path(&pts, true) {
                    fill_tf(pix, &p, &lp, tf);
                    stroke_tf(pix, &p, &lp, &round_stroke((width * 0.25).max(0.8)), tf);
                }
                return;
            }
            let k = match style { 0 => 0.0, 1 => 0.2, 3 => 1.0, _ => 0.8 };
            let end = (b.0 - ux * hl * k, b.1 - uy * hl * k);
            if let Some(p) = line_path(&[*a, end], false) {
                stroke_tf(pix, &p, &lp, &stroke_dashed(*width, *dash), tf);
            }
            if *style != 0 {
                let (left, right, open) = ((base.0 - uy * hw, base.1 + ux * hw), (base.0 + uy * hw, base.1 - ux * hw), *style == 1);
                let head = if open { [left, *b, right] } else { [*b, left, right] };
                if let Some(p) = line_path(&head, !open) {
                    if open || *style == 3 {
                        stroke_tf(pix, &p, &lp, &round_stroke(*width), tf);
                    } else {
                        fill_tf(pix, &p, &lp, tf);
                    }
                }
            }
        }
        brush @ (Annot::Pen { pts, color, width, .. } | Annot::Marker { pts, color, width }) => {
            let (w, alpha) = if matches!(brush, Annot::Marker { .. }) { (width * MARKER_WIDTH, MARKER_ALPHA) } else { (*width, 255) };
            let ink = paint(*color, alpha);
            if let [p] = pts.as_slice() {
                if let Some(dot) = PathBuilder::from_circle(p.0, p.1, w / 2.0) {
                    fill_tf(pix, &dot, &ink, tf);
                }
            } else if let Some(path) = smooth_path(pts) {
                let st = if let Annot::Pen { dash, .. } = brush { stroke_dashed(w, *dash) } else { Stroke { line_cap: LineCap::Butt, ..round_stroke(w) } };
                stroke_tf(pix, &path, &ink, &st, tf);
            }
        }
        Annot::Text { pos, text, preedit, color, size, bold, caret } => {
            let Some(sh) = cx.shaper else { return };
            let mut sh = sh.borrow_mut();
            let (x, y) = (pos.0 - ox, pos.1 - oy);
            sh.draw(pix, text, (x, y), *size, (*color, 255), *bold);
            let mut end = x + sh.width(text, *size, *bold);
            let lh = (size * 1.3).ceil();
            if !preedit.is_empty() {
                sh.draw(pix, preedit, (end, y), *size, (*color, 170), *bold);
                let w = sh.width(preedit, *size, *bold);
                pix.fill_box([end, y + lh * 0.9, w.max(1.0), (size / 14.0).max(1.0)], &paint(*color, 170));
                end += w;
            }
            if *caret {
                pix.fill_box([end + 1.0, y + lh * 0.08, (size / 12.0).max(1.5), lh * 0.84], &paint(*color, 255));
            }
        }
        Annot::Mosaic { a, b, pts, brush, blur, block } if *brush > 0.0 => mosaic_brush(pix, pts, *brush, *blur, *block, cx, only),
        Annot::Mosaic { a, b, blur, block, .. } => {
            let (x0, y0, x1, y1) = norm(*a, *b);
            let (ox, oy) = cx.origin;
            let bounds = [(x0.floor() as i32).max(ox), (y0.floor() as i32).max(oy), (x1.ceil() as i32).min(ox + pix.width() as i32), (y1.ceil() as i32).min(oy + pix.height() as i32)];
            paint_mosaic::<false>(pix, cx, bounds, (bounds, &[]), (block.round() as i32).max(3), *blur);
        }
        Annot::Number { pos, n, color, radius } => {
            if let Some(p) = PathBuilder::from_circle(pos.0, pos.1, *radius) {
                fill_tf(pix, &p, &paint(*color, 255), tf);
            }
            if let Some(t) = cx.text {
                let lum = 0.299 * color[0] as f32 + 0.587 * color[1] as f32 + 0.114 * color[2] as f32;
                t.draw_centered(pix, &n.to_string(), pos.0 - ox, pos.1 - oy, radius * 1.25, if lum > 170.0 { [24, 24, 28] } else { [255; 3] });
            }
        }
    }
}

fn mosaic_brush(pix: &mut Pixmap, pts: &[Pt], d: f32, blur: bool, block: f32, cx: &Ctx, only: Option<[i32; 4]>) {
    let Some(bounds) = points_box(pts) else { return };
    let [x0, y0, x1, y1] = pixel_bounds(bounds, d / 2.0 + 1.0);
    let (ox, oy) = cx.origin;
    let (pw, ph) = (pix.width() as i32, pix.height() as i32);
    let cell = (block.round() as i32).max(3);
    let (mut fx0, mut fy0, mut fx1, mut fy1) = (x0.max(ox), y0.max(oy), x1.min(ox + pw), y1.min(oy + ph));
    if let Some(o) = only {
        (fx0, fy0, fx1, fy1) = (fx0.max(o[0]), fy0.max(o[1]), fx1.min(o[2]), fy1.min(o[3]));
    }
    if fx1 <= fx0 || fy1 <= fy0 {
        return;
    }
    let near = |v: i32| v - v.rem_euclid(cell);
    let far = |v: i32| v + (cell - v.rem_euclid(cell)) % cell;
    let more = if blur { cell } else { 0 };
    let (gx0, gy0) = (near(fx0 - more).max(near(ox)), near(fy0 - more).max(near(oy)));
    let (gx1, gy1) = (far(fx1 + more).min(ox + pw), far(fy1 + more).min(oy + ph));
    let area = [fx0, fy0, fx1, fy1];
    let cover = brush_coverage(pts, d, area);
    paint_mosaic::<true>(pix, cx, [gx0, gy0, gx1, gy1], (area, &cover), cell, blur);
}

fn brush_coverage(pts: &[Pt], d: f32, win: [i32; 4]) -> Vec<u8> {
    let (w, h) = ((win[2] - win[0]).max(0) as usize, (win[3] - win[1]).max(0) as usize);
    let mut cover = vec![0u8; w * h];
    let Some(&first) = pts.first() else {
        return cover;
    };
    let r = d / 2.0;
    let reach = r + 1.0;
    let (inner, outer) = (((r - 0.5).max(0.0)).powi(2), (r + 0.5).powi(2));
    let mut piece = |a: Pt, b: Pt| {
        let x0 = ((a.0.min(b.0) - reach).floor() as i32).max(win[0]);
        let x1 = ((a.0.max(b.0) + reach).ceil() as i32).min(win[2]);
        let y0 = ((a.1.min(b.1) - reach).floor() as i32).max(win[1]);
        let y1 = ((a.1.max(b.1) + reach).ceil() as i32).min(win[3]);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        let narrow = dx.abs().min(dy.abs()) > reach * 2.0
            && (1.0..=1024.0).contains(&reach)
            && [a.0, a.1, b.0, b.1].into_iter().all(|v| v.abs() <= 65_536.0);
        let pad = f64::from(reach) + 1.0;
        let x_at = |y: f64| {
            let t = ((y - f64::from(a.1)) / f64::from(dy)).clamp(0.0, 1.0);
            f64::from(a.0) + t * f64::from(dx)
        };
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let (start, end) = if narrow {
                let (u, v) = (x_at(f64::from(py) - pad), x_at(f64::from(py) + pad));
                (x0.max((u.min(v) - pad).floor() as i32), x1.min((u.max(v) + pad).ceil() as i32))
            } else {
                (x0, x1)
            };
            let row = &mut cover[(y - win[1]) as usize * w..][..w];
            for x in start..end {
                let at = &mut row[(x - win[0]) as usize];
                if *at == 255 {
                    continue;
                }
                let px = x as f32 + 0.5;
                let t = if len2 > 0.0 { (((px - a.0) * dx + (py - a.1) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
                let (qx, qy) = (a.0 + t * dx - px, a.1 + t * dy - py);
                let d2 = qx * qx + qy * qy;
                if d2 >= outer {
                    continue;
                }
                let c = if d2 <= inner { 255 } else { ((r + 0.5 - d2.sqrt()) * 255.0 + 0.5) as u8 };
                *at = (*at).max(c);
            }
        }
    };
    let near_window = |pp: [Pt; 3]| {
        let lo = (pp[0].0.min(pp[1].0).min(pp[2].0), pp[0].1.min(pp[1].1).min(pp[2].1));
        let hi = (pp[0].0.max(pp[1].0).max(pp[2].0), pp[0].1.max(pp[1].1).max(pp[2].1));
        hi.0 + reach > win[0] as f32 && lo.0 - reach < win[2] as f32 && hi.1 + reach > win[1] as f32 && lo.1 - reach < win[3] as f32
    };
    let mut at = first;
    for (control, end) in stroke_curves(pts) {
        if near_window([at, control, end]) {
            flatten_quad(at, control, end, &mut piece);
        }
        at = end;
    }
    piece(at, pts[pts.len() - 1]);
    cover
}

fn flatten_quad(p0: Pt, c: Pt, p1: Pt, piece: &mut impl FnMut(Pt, Pt)) {
    let bend = (p0.0 - 2.0 * c.0 + p1.0).hypot(p0.1 - 2.0 * c.1 + p1.1) / 4.0;
    let n = ((bend / 0.05).sqrt().ceil() as usize).clamp(1, 32);
    let mut from = p0;
    for j in 1..=n {
        let (t, u) = (j as f32 / n as f32, 1.0 - j as f32 / n as f32);
        let to = if j == n { p1 } else { (u * u * p0.0 + 2.0 * u * t * c.0 + t * t * p1.0, u * u * p0.1 + 2.0 * u * t * c.1 + t * t * p1.1) };
        piece(from, to);
        from = to;
    }
}

fn paint_mosaic_row(pixels: &mut [[u8; 4]], cover: Option<&[u8]>, sample: impl Fn(usize) -> [f32; 3]) {
    let rgba = |x| {
        let [r, g, b] = sample(x);
        [r.round() as u8, g.round() as u8, b.round() as u8, 255]
    };
    if let Some(cover) = cover {
        for (x, (pixel, &a)) in pixels.iter_mut().zip(cover).enumerate() {
            if a == 0 {
                continue;
            }
            let color = rgba(x);
            if a == 255 {
                *pixel = color;
            } else {
                let a = a as u32;
                for (dst, value) in pixel.iter_mut().zip(color) {
                    *dst = ((value as u32 * a + *dst as u32 * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    } else {
        for (x, pixel) in pixels.iter_mut().enumerate() {
            *pixel = rgba(x);
        }
    }
}

fn paint_mosaic<const BRUSH: bool>(pix: &mut Pixmap, cx: &Ctx, bounds: [i32; 4], (area, cover): ([i32; 4], &[u8]), block: i32, blur: bool) {
    let [x0, y0, x1, y1] = bounds;
    let (rw, rh) = (x1 - x0, y1 - y0);
    if rw <= 0 || rh <= 0 {
        return;
    }
    let (fw, fh) = (cx.frame.w as i32, cx.frame.h as i32);
    let src = cx.frame.bgra();
    let (cols, rows) = ((rw + block - 1) / block, (rh + block - 1) / block);
    let band = |range: Range<usize>| -> Vec<[f32; 3]> {
        let mut out = Vec::with_capacity(range.len() * cols as usize);
        for cy in range {
            let by0 = y0 + cy as i32 * block;
            let by1 = (by0 + block).min(y1);
            for col in 0..cols {
                let bx0 = x0 + col * block;
                let bx1 = (bx0 + block).min(x1);
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for y in by0..by1 {
                    let offset = y.clamp(0, fh - 1) as usize * fw as usize;
                    for x in bx0..bx1 {
                        let at = (offset + x.clamp(0, fw - 1) as usize) * 4;
                        b += src[at] as u32;
                        g += src[at + 1] as u32;
                        r += src[at + 2] as u32;
                    }
                }
                let n = ((bx1 - bx0) as u32 * (by1 - by0) as u32).max(1) as f32;
                out.push([r as f32 / n, g as f32 / n, b as f32 / n]);
            }
        }
        out
    };
    let cells: Vec<[f32; 3]> = if (rw as i64 * rh as i64) < 64 * 1024 { band(0..rows as usize) } else { par::ranges(rows as usize, 2, band).into_iter().flatten().collect() };
    let between = |v: i32, n: i32| {
        let (c, u) = (v / block, v % block);
        let t = (u as f32 + 0.5) / block as f32 - 0.5;
        let c0 = if t < 0.0 { (c - 1).max(0) } else { c };
        (c0, (c0 + 1).min(n - 1), (t + (c - c0) as f32).clamp(0.0, 1.0))
    };
    let [dx0, dy0, dx1, dy1] = if BRUSH { area } else { bounds };
    let (ox, oy) = cx.origin;
    let stride = pix.width() as usize * 4;
    let width = (dx1 - dx0) as usize;
    let columns: Vec<_> = if blur && !BRUSH { (0..width).map(|x| between(x as i32, cols)).collect() } else { Vec::new() };
    let left = (dx0 - ox) as usize * 4;
    let region = &mut pix.data_mut()[(dy0 - oy) as usize * stride..(dy1 - oy) as usize * stride];
    par::rows(region, stride, |row, bytes| {
        let ly = dy0 - y0 + row as i32;
        let lx = dx0 - x0;
        let pixels = bytes[left..][..width * 4].as_chunks_mut::<4>().0;
        let cover = BRUSH.then(|| &cover[row * width..][..width]);
        if blur {
            let (r0, r1, fy) = between(ly, rows);
            let (r0, r1) = ((r0 * cols) as usize, (r1 * cols) as usize);
            paint_mosaic_row(pixels, cover, |x| {
                let (c0, c1, fx) = if BRUSH { between(lx + x as i32, cols) } else { columns[x] };
                let (c0, c1) = (c0 as usize, c1 as usize);
                let (p00, p10, p01, p11) = (cells[r0 + c0], cells[r0 + c1], cells[r1 + c0], cells[r1 + c1]);
                std::array::from_fn(|k| {
                    let top = p00[k] + (p10[k] - p00[k]) * fx;
                    let bottom = p01[k] + (p11[k] - p01[k]) * fx;
                    top + (bottom - top) * fy
                })
            });
        } else {
            let base = ((ly / block) * cols) as usize;
            paint_mosaic_row(pixels, cover, |x| cells[base + ((lx + x as i32) / block) as usize]);
        }
    });
}

fn bbox(a: &Annot, cx: &Ctx) -> [i32; 4] {
    if let Annot::Text { pos, text, preedit, size, bold, .. } = a {
        let w = text_w(cx, text, preedit, *size, *bold).unwrap_or(size * 8.0);
        return pixel_bounds([pos.0, pos.1, pos.0 + w + 6.0, pos.1 + (size * 1.3).ceil()], size * 0.55 + 6.0);
    }
    let pad = match a {
        Annot::Rect { width, .. } | Annot::Ellipse { width, .. } | Annot::Arrow { width, .. } => width * 3.0 + 14.0 * cx.scale,
        Annot::Mosaic { brush, .. } if *brush > 0.0 => brush / 2.0 + 3.0,
        Annot::Mosaic { .. } => 2.0,
        Annot::Pen { width, .. } => width * 2.0 + 2.0,
        Annot::Marker { width, .. } => width * MARKER_WIDTH * 2.0 + 2.0,
        _ => 3.0,
    };
    let empty = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    pixel_bounds(a.geom(cx).unwrap_or(empty), pad)
}

fn union(a: Option<[i32; 4]>, b: Option<[i32; 4]>) -> Option<[i32; 4]> {
    a.zip(b).map(|(a, b)| cover(a, b)).or(a).or(b)
}

fn clip_damage([x0, y0, x1, y1]: [i32; 4], w: u32, h: u32) -> Option<[i32; 4]> {
    let r = [x0.max(0), y0.max(0), x1.min(w as i32), y1.min(h as i32)];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}

fn overlaps(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn bounded_drawing(a: &Annot, cx: &Ctx) -> bool {
    match a {
        Annot::Text { .. } => cx.shaper.is_none(),
        Annot::Number { radius, .. } => cx.text.is_none() && radius.is_finite() && *radius >= 0.0,
        Annot::Rect { width, .. } | Annot::Ellipse { width, .. } | Annot::Arrow { width, .. }
        | Annot::Pen { width, .. } | Annot::Marker { width, .. } => width.is_finite() && *width >= 0.0,
        Annot::Mosaic { brush, .. } => brush.is_finite(),
    }
}

fn renumber(items: &mut [Annot]) -> bool {
    let mut next = 1;
    let mut changed = false;
    for a in items {
        if let Annot::Number { n, .. } = a {
            changed |= *n != next;
            *n = next;
            next += 1;
        }
    }
    changed
}

const ACCENT: Color = [92, 140, 255];

fn draw_chrome(pix: &mut Pixmap, a: &Annot, cx: &Ctx) {
    let sc = cx.scale;
    let tf = Transform::from_translate(-(cx.origin.0 as f32), -(cx.origin.1 as f32));
    let outline = match a {
        Annot::Text { .. } => a.bounds(cx).and_then(|[x0, y0, x1, y1]| {
            let pad = 2.0 * sc;
            Rect::from_ltrb(x0 - pad, y0 - pad, x1 + pad, y1 + pad).map(PathBuilder::from_rect)
        }),
        Annot::Number { pos, radius, .. } => PathBuilder::from_circle(pos.0, pos.1, radius + 2.5 * sc),
        _ => None,
    };
    if let Some(outline) = outline {
        stroke_tf(pix, &outline, &paint(ACCENT, 255), &round_stroke(1.2 * sc), tf);
    }
    for h in a.handles(cx) {
        if let Some(c) = PathBuilder::from_circle(h.0, h.1, 4.5 * sc) {
            fill_tf(pix, &c, &paint([255, 255, 255], 255), tf);
            stroke_tf(pix, &c, &paint(ACCENT, 255), &round_stroke(1.5 * sc), tf);
        }
    }
}

pub type Region = [u32; 4];

const SCRATCH_KEEP: usize = 1 << 20;

fn clip_text(a: &mut Annot) {
    if let Annot::Text { text, preedit, .. } = a {
        for s in [text, preedit] {
            if let Some((i, _)) = s.char_indices().nth(shaped::MAX_CHARS) {
                s.truncate(i);
            }
        }
    }
}

enum Edit {
    Insert(usize, Annot),
    Remove(usize),
    Replace(usize, Annot, bool),
}

struct Shown {
    pts: Vec<Pt>,
    brush: f32,
    blur: bool,
    block: f32,
    area: Option<[i32; 4]>,
}

pub struct Layer {
    pub w: u32,
    pub h: u32,
    pub origin: (i32, i32),
    committed: Pixmap,
    ink: Option<[i32; 4]>,
    work: Pixmap,
    items: Vec<Annot>,
    pub live: Option<Annot>,
    selected: Option<usize>,
    lifted: bool,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    prev: Option<[i32; 4]>,
    full: bool,
    scratch: Vec<u8>,
    shown: Option<Shown>,
    redraw_context: Option<(usize, u32)>,
}

impl Layer {
    pub fn new(w: u32, h: u32, origin: (i32, i32)) -> Option<Self> {
        Some(Self {
            w,
            h,
            origin,
            committed: Pixmap::new(w, h)?,
            ink: None,
            work: Pixmap::new(w, h)?,
            items: Vec::new(),
            live: None,
            selected: None,
            lifted: false,
            undo: Vec::new(),
            redo: Vec::new(),
            prev: None,
            full: false,
            scratch: Vec::new(),
            shown: None,
            redraw_context: None,
        })
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn next_number(&self) -> u32 {
        self.items.iter().filter(|a| matches!(a, Annot::Number { .. })).count() as u32 + 1
    }

    fn local(&self, [x0, y0, x1, y1]: [i32; 4]) -> [i32; 4] {
        let (x, y) = self.origin;
        [x0.saturating_sub(x), y0.saturating_sub(y), x1.saturating_sub(x), y1.saturating_sub(y)]
    }

    fn redraw_context(&self, cx: &Ctx) -> Option<(usize, u32)> {
        (cx.origin == self.origin && cx.scale.is_finite() && cx.scale > 0.0)
            .then_some((cx.frame as *const Frame as usize, cx.scale.to_bits()))
    }

    fn redraw_area(&mut self, dirty: [i32; 4], lifted: Option<usize>, cx: &Ctx) -> bool {
        let Some(mut area) = clip_damage(self.local(dirty), self.w, self.h) else { return true };
        let too_large = |r: [i32; 4]| (r[2] - r[0]) as u64 * (r[3] - r[1]) as u64 > u64::from(self.w) * u64::from(self.h) / 2;
        if too_large(area) {
            return false;
        }
        let visible: Vec<_> = self.items.iter().enumerate().filter(|(i, _)| Some(*i) != lifted).filter_map(|(i, a)| {
            clip_damage(self.local(bbox(a, cx)), self.w, self.h).map(|r| (i, r))
        }).collect();
        for _ in 0..4 {
            let expanded = visible.iter().filter(|(_, r)| overlaps(area, *r)).fold(area, |a, (_, b)| cover(a, *b));
            if expanded == area {
                self.ink = visible.iter().map(|&(_, bounds)| bounds).reduce(cover);
                let pixels = self.committed.data_mut().as_chunks_mut::<4>().0;
                for row in panel_rows((self.w, self.h), area) {
                    pixels[row].fill([0; 4]);
                }
                for (i, r) in visible {
                    if overlaps(area, r) {
                        draw(&mut self.committed, &self.items[i], cx);
                    }
                }
                return true;
            }
            if too_large(expanded) {
                break;
            }
            area = expanded;
        }
        false
    }

    fn rerender(&mut self, dirty: Option<[i32; 4]>, cx: &Ctx) -> Region {
        self.redraw(dirty, 0, cx);
        self.refresh(cx)
    }

    fn redraw(&mut self, dirty: Option<[i32; 4]>, first_changed: usize, cx: &Ctx) {
        self.shown = None;
        let renumbered = renumber(&mut self.items);
        let start = if renumbered { 0 } else { first_changed };
        let lifted = if self.lifted { self.selected } else { None };
        let context = self.redraw_context(cx).filter(|_| self.items.iter().all(|a| bounded_drawing(a, cx)));
        let restored = start == 0 && !renumbered && context.is_some() && context == self.redraw_context
            && dirty.is_some_and(|area| self.redraw_area(area, lifted, cx));
        if !restored {
            if start == 0 {
                self.committed.fill(tiny_skia::Color::TRANSPARENT);
                self.ink = None;
            }
            for (i, a) in self.items.iter().enumerate().skip(start) {
                if Some(i) != lifted {
                    draw(&mut self.committed, a, cx);
                    if context.is_some() {
                        self.ink = union(self.ink, Some(self.local(bbox(a, cx))));
                    }
                }
            }
        }
        self.redraw_context = context.filter(|key| start == 0 || self.redraw_context == Some(*key));
        match dirty {
            Some(d) if !renumbered => self.prev = union(self.prev, Some(self.local(d))),
            _ => self.full = true,
        }
    }

    pub fn set_live(&mut self, live: Option<Annot>, cx: &Ctx) -> Region {
        self.live = live;
        self.refresh(cx)
    }

    pub fn finish_stroke(&mut self, cx: &Ctx) -> Region {
        match self.live.take() {
            Some(a) if !a.is_tiny() => self.commit(a, cx),
            _ => self.refresh(cx),
        }
    }

    pub fn commit(&mut self, mut a: Annot, cx: &Ctx) -> Region {
        if let Some(back) = self.drop_edit(cx) {
            self.redraw(Some(back), 0, cx);
        }
        clip_text(&mut a);
        self.shown = None;
        draw(&mut self.committed, &a, cx);
        let bounds = self.local(bbox(&a, cx));
        self.prev = union(self.prev, Some(bounds));
        self.ink = union(self.ink, Some(bounds));
        self.redraw_context = self.redraw_context(cx).filter(|key| {
            bounded_drawing(&a, cx) && (self.items.is_empty() || self.redraw_context == Some(*key))
        });
        self.items.push(a);
        self.undo.push(Edit::Remove(self.items.len() - 1));
        self.redo.clear();
        self.live = None;
        self.selected = Some(self.items.len() - 1).filter(|&i| self.items[i].editable());
        self.refresh(cx)
    }

    pub fn undo(&mut self, cx: &Ctx) -> Region {
        self.apply_history(true, cx)
    }

    pub fn redo(&mut self, cx: &Ctx) -> Region {
        self.apply_history(false, cx)
    }

    fn apply_history(&mut self, undo: bool, cx: &Ctx) -> Region {
        let back = self.drop_edit(cx);
        let (past, future) = if undo { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        let mut first_changed = 0;
        let dirty = match past.pop() {
            Some(Edit::Insert(i, a)) => {
                let i = i.min(self.items.len());
                if i == self.items.len() && back.is_none() {
                    first_changed = i;
                }
                let bounds = bbox(&a, cx);
                self.items.insert(i, a);
                future.push(Edit::Remove(i));
                self.selected = None;
                Some(bounds)
            }
            Some(Edit::Remove(i)) if i < self.items.len() => {
                let a = self.items.remove(i);
                let bounds = bbox(&a, cx);
                future.push(Edit::Insert(i, a));
                self.selected = None;
                Some(bounds)
            }
            Some(Edit::Replace(i, a, _)) if i < self.items.len() => {
                let old = replace(&mut self.items[i], a);
                let bounds = union(Some(bbox(&old, cx)), Some(bbox(&self.items[i], cx)));
                future.push(Edit::Replace(i, old, false));
                self.selected = Some(i);
                bounds
            }
            _ => None,
        };
        let Some(dirty) = union(back, dirty) else { return [0; 4] };
        self.redraw(Some(dirty), first_changed, cx);
        self.refresh(cx)
    }

    pub fn erase_at(&mut self, p: Pt, tol: f32, cx: &Ctx) -> Option<Region> {
        let i = (0..self.items.len()).rev().find(|&i| self.items[i].hit(p, tol, cx))?;
        let back = self.drop_edit(cx);
        Some(self.remove_item(i, back, cx))
    }

    fn remove_item(&mut self, i: usize, back: Option<[i32; 4]>, cx: &Ctx) -> Region {
        let a = self.items.remove(i);
        let dirty = union(back, Some(bbox(&a, cx)));
        self.undo.push(Edit::Insert(i, a));
        self.redo.clear();
        self.selected = None;
        self.rerender(dirty, cx)
    }

    pub fn selected(&self) -> Option<&Annot> {
        self.items.get(self.selected?)
    }

    fn drop_edit(&mut self, cx: &Ctx) -> Option<[i32; 4]> {
        if !self.lifted {
            return None;
        }
        self.lifted = false;
        self.live = None;
        Some(self.selected.and_then(|i| self.items.get(i)).map_or([0; 4], |a| bbox(a, cx)))
    }

    pub fn hit_any(&self, p: Pt, tol: f32, cx: &Ctx) -> bool {
        self.items.iter().enumerate().any(|(i, a)| a.editable() && (a.hit(p, tol, cx) || self.selected == Some(i) && a.contains(p, tol)))
    }

    pub fn handle_at(&self, p: Pt, reach: f32, cx: &Ctx) -> Option<usize> {
        let dist = |(x, y): Pt| {
            let (dx, dy) = (x - p.0, y - p.1);
            (dx.abs() <= reach && dy.abs() <= reach).then(|| dx.hypot(dy)).filter(|&d| d <= reach)
        };
        self.selected()?.handles(cx).enumerate().filter_map(|(i, h)| Some((i, dist(h)?))).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i)
    }

    fn finish_select(&mut self, next: Option<usize>, cx: &Ctx) -> Region {
        let back = self.drop_edit(cx);
        self.selected = next;
        if back.is_some() { self.rerender(back, cx) } else { self.refresh(cx) }
    }

    pub fn select_at(&mut self, p: Pt, tol: f32, cx: &Ctx) -> Option<Region> {
        let sel = self.selected.filter(|&i| i < self.items.len());
        let keep = sel.filter(|&i| self.items[i].hit(p, tol, cx));
        let held = sel.filter(|&i| keep.is_none() && self.items[i].contains(p, tol));
        let ok = |a: &Annot| {
            let area = match a {
                Annot::Rect { fill, .. } | Annot::Ellipse { fill, .. } => *fill != 0,
                Annot::Mosaic { brush, .. } => *brush <= 0.0,
                _ => false,
            };
            a.editable() && a.hit(p, tol, cx) && (held.is_none() || !area)
        };
        let i = keep.or_else(|| (0..self.items.len()).rev().find(|&i| ok(&self.items[i]))).or(held)?;
        Some(self.finish_select(Some(i), cx))
    }

    pub fn deselect(&mut self, cx: &Ctx) -> Region {
        if self.selected.is_none() {
            return [0; 4];
        }
        self.finish_select(None, cx)
    }

    pub fn begin_edit(&mut self, cx: &Ctx) -> Option<(Annot, Region)> {
        let a = self.selected()?.clone();
        self.lifted = true;
        self.live = Some(a.clone());
        let region = self.rerender(Some(bbox(&a, cx)), cx);
        Some((a, region))
    }

    pub fn end_edit(&mut self, changed: bool, cx: &Ctx) -> Region {
        let live = self.live.take();
        let Some(i) = self.selected.filter(|i| self.lifted && *i < self.items.len()) else {
            self.lifted = false;
            return [0; 4];
        };
        self.lifted = false;
        if let (true, Some(new)) = (changed, live) {
            let old = replace(&mut self.items[i], new);
            self.undo.push(Edit::Replace(i, old, false));
            self.redo.clear();
        }
        self.rerender(Some(bbox(&self.items[i], cx)), cx)
    }

    pub fn restyle_selected(&mut self, st: &Style, sc: f32, cx: &Ctx) -> Option<Region> {
        let i = self.selected.filter(|_| !self.lifted)?;
        let mut new = self.items.get(i)?.clone();
        new.set_look(st, sc);
        if new == self.items[i] {
            return None;
        }
        let old = replace(&mut self.items[i], new);
        let dirty = union(Some(bbox(&old, cx)), Some(bbox(&self.items[i], cx)));
        match self.undo.last() {
            Some(Edit::Replace(j, first, true)) if *j == i && *first == self.items[i] => {
                self.undo.pop();
            }
            Some(Edit::Replace(j, _, true)) if *j == i => {}
            _ => self.undo.push(Edit::Replace(i, old, true)),
        }
        self.redo.clear();
        Some(self.rerender(dirty, cx))
    }

    pub fn delete_selected(&mut self, cx: &Ctx) -> Option<Region> {
        let back = self.drop_edit(cx);
        let Some(i) = self.selected.take().filter(|i| *i < self.items.len()) else {
            return back.map(|b| self.rerender(Some(b), cx));
        };
        Some(self.remove_item(i, back, cx))
    }

    pub fn live_text_mut(&mut self) -> Option<&mut String> {
        match &mut self.live {
            Some(Annot::Text { text, .. }) => Some(text),
            _ => None,
        }
    }

    pub fn set_live_preedit(&mut self, s: String) {
        if let Some(Annot::Text { preedit, .. }) = &mut self.live {
            *preedit = s;
        }
    }

    pub fn set_live_bold(&mut self, b: bool) {
        if let Some(Annot::Text { bold, .. }) = &mut self.live {
            *bold = b;
        }
    }

    pub fn set_live_color(&mut self, c: Color) {
        if let Some(Annot::Text { color, .. }) = &mut self.live {
            *color = c;
        }
    }

    pub fn set_live_size(&mut self, new: f32) -> bool {
        match &mut self.live {
            Some(Annot::Text { pos, size, .. }) if *size != new => {
                pos.1 += (*size - new) * 0.7;
                *size = new;
                true
            }
            _ => false,
        }
    }

    fn stroke_change(&self) -> Option<[i32; 4]> {
        let (Some(Annot::Mosaic { pts, brush, blur, block, .. }), Some(shown)) = (&self.live, &self.shown) else {
            return None;
        };
        if *brush <= 0.0 || *brush != shown.brush || *blur != shown.blur || *block != shown.block || self.prev != shown.area {
            return None;
        }
        let same = pts.iter().zip(&shown.pts).take_while(|(a, b)| a == b).count();
        let from = same.saturating_sub(3);
        let (now, was) = (points_box(&pts[from.min(pts.len())..]), points_box(&shown.pts[from.min(shown.pts.len())..]));
        let bounds = now.into_iter().chain(was).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
        Some(self.local(pixel_bounds(bounds, brush / 2.0 + 3.0)))
    }

    pub fn refresh(&mut self, cx: &Ctx) -> Region {
        if let Some(a) = &mut self.live {
            clip_text(a);
        }
        let chrome: Option<&Annot> = if self.lifted { self.live.as_ref() } else { self.selected.and_then(|i| self.items.get(i)) };
        let chrome_box = chrome.and_then(|a| a.bounds(cx)).map(|b| self.local(pixel_bounds(b, 12.0 * cx.scale)));
        let nb = union(self.live.as_ref().map(|a| self.local(bbox(a, cx))), chrome_box);
        let part = if chrome.is_none() && !self.full { self.stroke_change() } else { None };
        let mut region = part.or_else(|| union(self.prev, nb));
        if self.full {
            region = Some([0, 0, self.w as i32, self.h as i32]);
            self.full = false;
        }
        self.prev = nb;
        self.shown = match &self.live {
            Some(Annot::Mosaic { pts, brush, blur, block, .. }) if *brush > 0.0 && chrome.is_none() => Some(Shown { pts: pts.clone(), brush: *brush, blur: *blur, block: *block, area: nb }),
            _ => None,
        };
        let Some(r @ [x0, y0, x1, y1]) = region.and_then(|r| clip_damage(r, self.w, self.h)) else { return [0; 4] };
        restore(&mut self.work, &self.committed, r);
        if let Some(a) = &self.live {
            let (ox, oy) = self.origin;
            draw_part(&mut self.work, a, cx, part.map(|p| [p[0] + ox, p[1] + oy, p[2] + ox, p[3] + oy]));
        }
        if let Some(a) = chrome {
            draw_chrome(&mut self.work, a, cx);
        }
        [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]
    }

    pub fn region_bytes(&mut self, r: Region) -> &[u8] {
        let stride = self.w as usize * 4;
        if r[0] == 0 && r[2] == self.w {
            return &self.work.data()[r[1] as usize * stride..(r[1] + r[3]) as usize * stride];
        }
        let need = r[2] as usize * r[3] as usize * 4;
        if self.scratch.capacity() > need.max(SCRATCH_KEEP) * 4 {
            self.scratch = Vec::new();
        }
        self.scratch.clear();
        for y in r[1]..r[1] + r[3] {
            let o = y as usize * stride + r[0] as usize * 4;
            self.scratch.extend_from_slice(&self.work.data()[o..o + r[2] as usize * 4]);
        }
        &self.scratch
    }

    pub fn composite_over_at(&self, base: &mut [u8], bw: usize, bh: usize, off: (i32, i32)) {
        if self.items.is_empty() {
            return;
        }
        let full = [0, 0, self.w as i32, self.h as i32];
        let bounds = self.redraw_context.and(self.ink).unwrap_or(full);
        let Some([l, t, r, b]) = clip_damage(bounds, self.w, self.h) else { return };
        let (dx, dy) = (i64::from(off.0), i64::from(off.1));
        let (x0, y0) = ((i64::from(l) - dx).max(0), (i64::from(t) - dy).max(0));
        let (x1, y1) = ((i64::from(r) - dx).min(bw as i64), (i64::from(b) - dy).min(bh as i64));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let width = (x1 - x0) as usize;
        let layer = self.committed.data().as_chunks::<4>().0;
        let base = base.as_chunks_mut::<4>().0;
        for row in y0..y1 {
            let dest_at = row as usize * bw + x0 as usize;
            let src_at = (row + dy) as usize * self.w as usize + (x0 + dx) as usize;
            let out = &mut base[dest_at..dest_at + width];
            let src = &layer[src_at..src_at + width];
            for (base, coating) in out.iter_mut().zip(src) {
                match coating[3] {
                    0 => {}
                    255 => *base = [coating[0], coating[1], coating[2], base[3]],
                    alpha => {
                        let inverse = 255 - u32::from(alpha);
                        for k in 0..3 {
                            base[k] = (u32::from(coating[k]) + u32::from(base[k]) * inverse / 255).min(255) as u8;
                        }
                    }
                }
            }
        }
    }
}
