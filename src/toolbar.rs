use crate::annot::{PALETTE, Style, Tool};
use crate::menu::{gradient, polyline};
use crate::settings::{PixExt, cap_stroke, gradient_paint, mix, paint, rect_contains};
use crate::settings::round_stroke;
use crate::theme::{accent, success};
use tiny_skia::*;

#[derive(Clone, Copy, PartialEq)]
pub enum Item {
    Tool(Tool),
    Undo,
    Redo,
    Pin,
    Save,
    Close,
    Confirm,
    Slider,
    Strength,
    Swatch(usize),
    Fill(u8),
    ArrowStyle(u8),
    Dash,
    MosaicKind(u8),
    MosaicShape(u8),
    Bold,
    CustomColor,
    Reset,
}

pub struct UiState {
    pub tool: Option<Tool>,
    pub style: Style,
    pub can_undo: bool,
    pub can_redo: bool,
    pub knob: Option<f32>,
    pub knob2: Option<f32>,
    pub dark: bool,
    pub glide: Vec<(u8, [f32; 4])>,
    pub fx: Vec<[f32; 2]>,
}

pub fn group(item: Item) -> Option<u8> {
    match item {
        Item::Tool(_) => Some(0),
        Item::Fill(_) | Item::MosaicShape(_) => Some(1),
        Item::ArrowStyle(_) => Some(2),
        Item::MosaicKind(_) => Some(3),
        _ => None,
    }
}

pub fn is_active(item: Item, tool: Option<Tool>, style: &Style) -> bool {
    match item {
        Item::Tool(t) => tool == Some(t),
        Item::Fill(v) | Item::MosaicShape(v) => style.fill == v,
        Item::ArrowStyle(v) => style.arrow == v,
        Item::MosaicKind(v) => style.mosaic == v,
        _ => false,
    }
}

pub struct Toolbar {
    pub items: Vec<(Item, [f32; 4])>,
    seps: Vec<(f32, [f32; 4])>,
    pub w: u32,
    pub h: u32,
    pub margin: f32,
    pub pill: [f32; 4],
    pub opt_pill: Option<[f32; 4]>,
    scale: f32,
    backdrop: std::cell::RefCell<Option<(bool, Pixmap)>>,
}

const TEXT: [u8; 3] = [239, 243, 250];
const TEXT_DIM: [u8; 3] = [151, 165, 186];

const CORNER_SCALE: f32 = 1.3;

const FRAME_SEGMENTS: usize = 14;
type CornerCurve = [(f32, f32); FRAME_SEGMENTS + 1];

pub fn frame(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let half = w.min(h) / 2.0;
    let re = (r * CORNER_SCALE).min(half);
    if re < 0.5 {
        return tiny_skia::Rect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    static CURVES: std::sync::OnceLock<[[CornerCurve; 2]; 2]> = std::sync::OnceLock::new();
    let curves = CURVES.get_or_init(|| {
        let quarter = std::f32::consts::FRAC_PI_2;
        [4.0, 2.6].map(|n| {
            let e = 2.0 / n;
            [(0.0, quarter), (quarter, 0.0)].map(|(from, to)| {
                std::array::from_fn(|i| {
                    let a = from + (to - from) * i as f32 / FRAME_SEGMENTS as f32;
                    (a.cos().max(0.0).powf(e), a.sin().max(0.0).powf(e))
                })
            })
        })
    });
    let [forward, reverse] = &curves[usize::from(re >= half - 0.01)];
    let corners = [
        (x + re, y + re, -1.0, -1.0, forward),
        (x + w - re, y + re, 1.0, -1.0, reverse),
        (x + w - re, y + h - re, 1.0, 1.0, forward),
        (x + re, y + h - re, -1.0, 1.0, reverse),
    ];
    let mut points = corners.into_iter().flat_map(|(cx, cy, sx, sy, curve)| {
        curve.iter().map(move |&(c, s)| (cx + sx * re * c, cy + sy * re * s))
    });
    let (px, py) = points.next()?;
    let count = corners.len() * (FRAME_SEGMENTS + 1);
    let mut pb = PathBuilder::with_capacity(count + 1, count);
    pb.move_to(px, py);
    for (px, py) in points {
        pb.line_to(px, py);
    }
    pb.close();
    pb.finish()
}

pub fn rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = r * 0.5523;
    let mut pb = PathBuilder::with_capacity(10, 17);
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

pub fn rrect4(r: [f32; 4], rad: f32) -> Option<Path> {
    rrect(r[0], r[1], r[2], r[3], rad)
}

fn poly(pts: &[(f32, f32)]) -> Option<Path> {
    polyline(pts, false)
}

fn scaled_poly(cx: f32, cy: f32, k: f32, pts: &[(f32, f32)], closed: bool) -> Option<Path> {
    let (&(x, y), rest) = pts.split_first()?;
    let mut pb = PathBuilder::with_capacity(pts.len() + usize::from(closed), pts.len() + usize::from(closed));
    pb.move_to(cx + x * k, cy + y * k);
    for &(x, y) in rest {
        pb.line_to(cx + x * k, cy + y * k);
    }
    if closed {
        pb.close();
    }
    pb.finish()
}

impl Toolbar {
    pub fn new(scale: f32, tool: Option<Tool>, panel_above: bool) -> Self {
        let sc = scale;
        let (m, pad, btn, gap, sep) = (14.0 * sc, 6.0 * sc, 30.0 * sc, 1.0 * sc, 12.0 * sc);
        let end_pad = 11.0 * sc;
        let mut items = Vec::new();
        let mut seps: Vec<(f32, [f32; 4])> = Vec::new();

        let main_h = btn + 2.0 * pad;
        let panel_h = 46.0 * sc;
        let panel_gap = 6.0 * sc;
        let main_y = if tool.is_some() && panel_above { m + panel_h + panel_gap } else { m };
        let y = main_y + pad;
        let mut x = m + end_pad;
        let group = |items: &mut Vec<(Item, [f32; 4])>, x: &mut f32, list: &[Item]| {
            for it in list {
                items.push((*it, [*x, y, btn, btn]));
                *x += btn + gap;
            }
        };
        let separate = |seps: &mut Vec<(f32, [f32; 4])>, x: &mut f32, left, right| {
            *x += left;
            seps.push((*x, [0.0; 4]));
            *x += right;
        };
        group(&mut items, &mut x, &Tool::ALL.map(Item::Tool));
        for buttons in [[Item::Undo, Item::Redo], [Item::Pin, Item::Save], [Item::Close, Item::Confirm]] {
            separate(&mut seps, &mut x, sep / 2.0 - gap, sep / 2.0);
            group(&mut items, &mut x, &buttons);
        }
        let main_w = x - gap + end_pad - m;
        let pill = [m, main_y, main_w, main_h];
        for sp in &mut seps {
            sp.1 = pill;
        }

        let mut opt_pill = None;
        let mut total_w = main_w;
        if let Some(t) = tool {
            let panel_y = if panel_above { m } else { main_y + main_h + panel_gap };
            let cy = panel_y + panel_h / 2.0;
            let mut px = m + end_pad;
            let obtn = 26.0 * sc;
            items.push((Item::Slider, [px, cy - obtn / 2.0, 150.0 * sc, obtn]));
            px += 150.0 * sc;
            if t == Tool::Mosaic {
                items.push((Item::Strength, [px + 6.0 * sc, cy - obtn / 2.0, 130.0 * sc, obtn]));
                px += 136.0 * sc;
            }
            let opts: &[Item] = match t {
                Tool::Rect | Tool::Ellipse => &[Item::Fill(0), Item::Fill(1), Item::Fill(2), Item::Dash],
                Tool::Arrow => &[Item::ArrowStyle(0), Item::ArrowStyle(1), Item::ArrowStyle(2), Item::ArrowStyle(3), Item::ArrowStyle(4), Item::Dash],
                Tool::Pen => &[Item::Dash],
                Tool::Mosaic => &[Item::MosaicShape(0), Item::MosaicShape(1), Item::MosaicKind(0), Item::MosaicKind(1)],
                Tool::Text => &[Item::Bold],
                Tool::Marker | Tool::Number | Tool::Eraser => &[],
            };
            let opt_seps_from = seps.len();
            if !opts.is_empty() {
                separate(&mut seps, &mut px, sep / 2.0, sep / 2.0);
                for &it in opts {
                    items.push((it, [px, cy - obtn / 2.0, obtn, obtn]));
                    px += obtn + gap;
                }
                px -= gap;
            }
            if !matches!(t, Tool::Mosaic | Tool::Eraser) {
                separate(&mut seps, &mut px, sep / 2.0, sep / 2.0 + 4.0 * sc);
                let (sw, gx, gy) = (14.0 * sc, 5.0 * sc, 4.0 * sc);
                let top = cy - (2.0 * sw + gy) / 2.0;
                for (i, _) in PALETTE.iter().enumerate() {
                    let (col, row) = ((i % 8) as f32, (i / 8) as f32);
                    items.push((Item::Swatch(i), [px + col * (sw + gx), top + row * (sw + gy), sw, sw]));
                }
                let custom_x = px + 8.0 * (sw + gx) + 2.0 * sc;
                items.push((Item::CustomColor, [custom_x, top, sw, 2.0 * sw + gy]));
                px = custom_x + sw + 4.0 * sc;
            }
            separate(&mut seps, &mut px, sep / 2.0, sep / 2.0);
            items.push((Item::Reset, [px, cy - obtn / 2.0, obtn, obtn]));
            px += obtn;
            let panel_w = px + end_pad - m;
            let op = [m, panel_y, panel_w, panel_h];
            for sp in &mut seps[opt_seps_from..] {
                sp.1 = op;
            }
            opt_pill = Some(op);
            total_w = total_w.max(panel_w);
        }
        let total_h = main_h + if opt_pill.is_some() { panel_gap + panel_h } else { 0.0 };
        Self { items, seps, w: (total_w + 2.0 * m).ceil() as u32, h: (total_h + 2.0 * m).ceil() as u32, margin: m, pill, opt_pill, scale, backdrop: std::cell::RefCell::new(None) }
    }

    pub fn slider_level(&self, index: usize, x: f32) -> u32 {
        1 + (self.slider_pos(index, x) * 11.0).round() as u32
    }

    pub fn slider_pos(&self, index: usize, x: f32) -> f32 {
        let r = self.items[index].1;
        let (t0, t1) = (r[0] + 34.0 * self.scale, r[0] + r[2] - 10.0 * self.scale);
        ((x - t0) / (t1 - t0)).clamp(0.0, 1.0)
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.items.iter().position(|(_, r)| rect_contains(*r, x, y))
    }

    pub fn in_pill(&self, x: f32, y: f32) -> bool {
        rect_contains(self.pill, x, y) || self.opt_pill.is_some_and(|p| rect_contains(p, x, y))
    }

    fn draw_pill(&self, pix: &mut Pixmap, pill: [f32; 4], dark: bool) -> Option<()> {
        let sc = self.scale;
        let [px, py, pw, ph] = pill;
        let radius = ph / 2.0;
        for i in 1..=12 {
            let g = i as f32 * 0.9 * sc;
            pix.fill_opt(frame(px - g, py - g + 3.0 * sc, pw + 2.0 * g, ph + 2.0 * g, radius + g), &paint([0, 5, 20], 3));
        }
        let body = frame(px, py, pw, ph, radius)?;
        let clear = Paint { blend_mode: BlendMode::Clear, ..Default::default() };
        pix.fill_p(&body, &clear);
        let sheen = gradient(py, py + ph * 0.55, &[(0.0, [255, 255, 255, if dark { 46 } else { 110 }]), (1.0, [255, 255, 255, 0])]);
        pix.fill_p(&body, &sheen);
        let (a0, c1, c2) = if dark { (96, [255, 255, 255, 34], [255, 255, 255, 52]) } else { (220, [20, 32, 64, 26], [20, 32, 64, 46]) };
        let edge = gradient(py, py + ph, &[(0.0, [255, 255, 255, a0]), (0.5, c1), (1.0, c2)]);
        pix.stroke_p(&body, &edge, 1.0 * sc.clamp(1.0, 1.5));
        Some(())
    }

    pub fn draw(&self, pix: &mut Pixmap, hover: Option<usize>, st: &UiState) {
        let sc = self.scale;
        let (ink, ink_dim, line) = if st.dark { (TEXT, TEXT_DIM, [255; 3]) } else { ([20, 30, 52], [112, 124, 148], [20, 32, 64]) };
        let thin = if st.dark { 1.0 } else { 0.75 };
        let fresh = !matches!(&*self.backdrop.borrow(), Some((d, b)) if *d == st.dark && b.width() == pix.width() && b.height() == pix.height());
        if fresh {
            let Some(mut b) = Pixmap::new(pix.width(), pix.height()) else { return };
            if self.draw_pill(&mut b, self.pill, st.dark).is_none() {
                return;
            }
            if let Some(op) = self.opt_pill {
                let _ = self.draw_pill(&mut b, op, st.dark);
            }
            for (sx, pill) in &self.seps {
                b.stroke_w(poly(&[(*sx, pill[1] + 14.0 * sc), (*sx, pill[1] + pill[3] - 14.0 * sc)]), &paint(line, (36.0 * if st.dark { 1.0 } else { 1.3 }) as u8), 1.0);
            }
            *self.backdrop.borrow_mut() = Some((st.dark, b));
        }
        let Some((_, b)) = &*self.backdrop.borrow() else { return };
        pix.data_mut().copy_from_slice(b.data());

        let acc = accent(st.dark);
        let accent = |r: [f32; 4]| gradient_paint(Point::from_xy(r[0], r[1]), Point::from_xy(r[0] + r[2], r[1] + r[3]), &[(0.0, [acc.0[0], acc.0[1], acc.0[2], 255]), (1.0, [acc.1[0], acc.1[1], acc.1[2], 255])]);

        let mut glided = 0u8;
        for (i, (item, r)) in self.items.iter().enumerate() {
            let (cx, cy) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
            let hovered = hover == Some(i);
            let [hover_lv, press] = st.fx.get(i).copied().unwrap_or([if hovered { 1.0 } else { 0.0 }, 0.0]);
            let ignored = match (item, st.tool) {
                (Item::Slider, Some(t)) => !st.style.uses_size(t),
                (Item::Dash, Some(t)) => !st.style.uses_dash(t),
                _ => false,
            };
            let glide = group(*item).and_then(|g| st.glide.iter().find(|(h, _)| *h == g).map(|(_, r)| (g, *r)));
            let active = match item {
                Item::Dash => st.style.dash != 0 && !ignored,
                Item::Bold => st.style.bold != 0,
                _ => is_active(*item, st.tool, &st.style),
            };
            let disabled = (*item == Item::Undo && !st.can_undo) || (*item == Item::Redo && !st.can_redo) || ignored;

            match item {
                Item::Swatch(_) | Item::CustomColor => {
                    let (color, chosen) = match *item {
                        Item::Swatch(ci) => (Some(PALETTE[ci]), st.style.color == ci && st.style.custom.is_none()),
                        _ => (st.style.custom, st.style.custom.is_some()),
                    };
                    let k = 0.12 * press;
                    let r = [r[0] + r[2] * k / 2.0, r[1] + r[3] * k / 2.0, r[2] * (1.0 - k), r[3] * (1.0 - k)];
                    if let Some(p) = rrect4(r, 4.0 * sc) {
                        if let Some(c) = color {
                            pix.fill_p(&p, &paint(c, 255));
                        } else {
                            let stops = [(0.0, [235, 64, 52, 255]), (0.2, [250, 176, 5, 255]), (0.4, [60, 190, 90, 255]), (0.6, [20, 190, 230, 255]), (0.8, [70, 90, 230, 255]), (1.0, [180, 70, 200, 255])];
                            pix.fill_p(&p, &gradient_paint(Point::from_xy(r[0], r[1]), Point::from_xy(r[0], r[1] + r[3]), &stops));
                            let (cx, cy, k) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0, 3.2 * sc);
                            let st = cap_stroke(1.6 * sc);
                            for seg in [[(cx - k, cy), (cx + k, cy)], [(cx, cy - k), (cx, cy + k)]] {
                                pix.stroke_opt(poly(&seg), &paint([255, 255, 255], 240), &st);
                            }
                        }
                        pix.stroke_p(&p, &paint(line, (70.0 * thin) as u8), 1.0);
                        let ring = if chosen {
                            Some((2.0, 6.0, if st.dark { [255; 3] } else { [20, 32, 64] }, 240, 1.6))
                        } else {
                            (hover_lv > 0.01).then_some((1.5, 5.5, line, (110.0 * hover_lv) as u8, 1.2))
                        };
                        if let Some((d, rad, c, a, w)) = ring {
                            pix.stroke_w(rrect(r[0] - d * sc, r[1] - d * sc, r[2] + 2.0 * d * sc, r[3] + 2.0 * d * sc, rad * sc), &paint(c, a), w * sc);
                        }
                    }
                    continue;
                }
                Item::Slider | Item::Strength => {
                    let fade = |a: u8| if ignored { a / 2 } else { a };
                    let strength = *item == Item::Strength;
                    let level = if strength { st.style.strength as u32 } else { st.style.width }.clamp(1, 12) as f32;
                    if strength {
                        let n = 6 - ((level - 1.0) * 4.0 / 11.0).round() as usize;
                        let side = 12.0 * sc;
                        let cell = side / n as f32;
                        let (gx, gy) = (r[0] + 14.0 * sc - side / 2.0, cy - side / 2.0);
                        for j in 0..n {
                            for i in 0..n {
                                pix.fill_box([gx + i as f32 * cell, gy + j as f32 * cell, cell, cell], &paint(ink, if (i + j) % 2 == 0 { 230 } else { 80 }));
                            }
                        }
                    } else {
                        let dot_r = (1.5 + level * 0.55) * sc;
                        if let Some(p) = PathBuilder::from_circle(r[0] + 14.0 * sc, cy, dot_r) {
                            let c = if matches!(st.tool, Some(Tool::Mosaic | Tool::Eraser)) { ink } else { st.style.rgb() };
                            pix.fill_p(&p, &paint(c, fade(255)));
                            pix.stroke_p(&p, &paint(line, fade((70.0 * thin) as u8)), 1.0);
                        }
                    }
                    let (t0, t1) = (r[0] + 34.0 * sc, r[0] + r[2] - 10.0 * sc);
                    if let Some(track) = poly(&[(t0, cy), (t1, cy)]) {
                        let round = round_stroke(3.0 * sc);
                        pix.stroke_opt(Some(track), &paint(line, fade(if st.dark { 60 } else { 50 })), &round);
                        let exact = if strength { st.knob2 } else { st.knob };
                        let kx = t0 + (t1 - t0) * exact.unwrap_or((level - 1.0) / 11.0);
                        pix.stroke_opt(poly(&[(t0, cy), (kx, cy)]).filter(|_| !ignored), &accent([t0, cy, kx - t0 + 1.0, 1.0]), &round);
                        if let Some(knob) = PathBuilder::from_circle(kx, cy, 6.0 * sc) {
                            pix.fill_p(&knob, &paint([0, 6, 20], fade(70)));
                            pix.fill_p(&knob, &paint([255, 255, 255], fade(255)));
                        }
                    }
                    continue;
                }
                _ => {}
            }

            let lit = match glide {
                Some((g, gr)) => {
                    if glided & (1 << g) == 0 {
                        glided |= 1 << g;
                        pix.fill_opt(rrect4(gr, 11.0 * sc), &accent(gr));
                    }
                    let w = ((gr[0] + gr[2]).min(r[0] + r[2]) - gr[0].max(r[0])).max(0.0);
                    let h = ((gr[1] + gr[3]).min(r[1] + r[3]) - gr[1].max(r[1])).max(0.0);
                    (w * h / (r[2] * r[3]).max(1.0)).clamp(0.0, 1.0)
                }
                None if active => {
                    pix.fill_opt(rrect4(*r, 11.0 * sc), &accent(*r));
                    1.0
                }
                None => 0.0,
            };
            let shade = if disabled { 0.0 } else { (hover_lv * (if st.dark { 30.0 } else { 24.0 }) + press * 22.0) * (1.0 - lit) + press * lit * 18.0 };
            if shade >= 1.0 {
                let tint = if lit > 0.5 { [0, 0, 0] } else { line };
                pix.fill_opt(rrect4(*r, 11.0 * sc), &paint(tint, shade.min(255.0) as u8));
            }
            let (col, alpha) = if disabled { (ink_dim, 110) } else if *item == Item::Confirm { (success(st.dark), 255) } else { (ink, 240) };
            let (col, alpha) = if lit > 0.0 { (mix(col, [255; 3], lit), (alpha as f32 + (255.0 - alpha as f32) * lit).round() as u8) } else { (col, alpha) };
            icon(pix, *item, cx, cy, sc * (1.0 - 0.12 * press), col, alpha);
        }
    }
}

fn icon(pix: &mut Pixmap, item: Item, cx: f32, cy: f32, k: f32, col: [u8; 3], alpha: u8) {
    let p = paint(col, alpha);
    let st = round_stroke(1.7 * k);
    let outline = |pix: &mut Pixmap, path: Option<Path>| pix.stroke_opt(path, &p, &st);
    let scaled = |pts: &[(f32, f32)]| scaled_poly(cx, cy, k, pts, false);
    let segs = |pix: &mut Pixmap, stroke: &Stroke, list: &[&[(f32, f32)]]| {
        for pts in list {
            pix.stroke_opt(scaled(pts), &p, stroke);
        }
    };
    let seg = |pix: &mut Pixmap, pts: &[(f32, f32)]| outline(pix, scaled(pts));
    match item {
        Item::Tool(Tool::Rect) => outline(pix, rrect(cx - 8.5 * k, cy - 7.0 * k, 17.0 * k, 14.0 * k, 3.0 * k)),
        Item::Tool(Tool::Arrow) => {
            let a = [(-6.6, 6.6), (6.6, -6.6)];
            let b = [(0.6, -6.6), (6.6, -6.6), (6.6, -0.6)];
            segs(pix, &st, &[&a, &b]);
        }
        Item::Tool(Tool::Pen) => {
            let g = |x: f32, y: f32| ((x - 12.0) * 0.72, (y - 12.0) * 0.72);
            let mut pts: Vec<_> = (0..=12).map(|i| (45.0 - i as f32 * 15.0_f32).to_radians()).map(|a| g(19.18 + 2.82 * a.cos(), 4.82 + 2.82 * a.sin())).collect();
            pts.extend([g(3.7, 16.3), g(2.3, 21.7), g(7.7, 20.3), pts[0]]);
            segs(pix, &st, &[&pts, &[g(15.0, 5.0), g(19.0, 9.0)]]);
        }
        Item::Tool(Tool::Ellipse) => outline(pix, tiny_skia::Rect::from_xywh(cx - 8.5 * k, cy - 6.8 * k, 17.0 * k, 13.6 * k).and_then(PathBuilder::from_oval)),
        Item::Tool(Tool::Marker) => {
            let g = |x: f32, y: f32| (cx + (x - 12.0) * k * 0.82, cy + (y - 12.0) * k * 0.82);
            outline(pix, poly(&[g(9.0, 11.0), g(3.0, 17.0), g(3.0, 20.0), g(12.0, 20.0), g(15.0, 17.0)]));
            let mut pb = PathBuilder::new();
            let (m, q1, c1, e1) = (g(22.0, 12.0), g(17.4, 16.6), g(16.0, 18.0), g(14.6, 16.6));
            let (q2, c2, e2, q3) = (g(9.4, 11.4), g(8.0, 10.0), g(9.4, 8.6), g(14.0, 4.0));
            pb.move_to(m.0, m.1);
            pb.line_to(q1.0, q1.1);
            pb.quad_to(c1.0, c1.1, e1.0, e1.1);
            pb.line_to(q2.0, q2.1);
            pb.quad_to(c2.0, c2.1, e2.0, e2.1);
            pb.line_to(q3.0, q3.1);
            outline(pix, pb.finish());
        }
        Item::Tool(Tool::Eraser) => {
            let rot = Transform::from_rotate_at(-45.0, cx, cy);
            let (w, h) = (15.4 * k, 8.2 * k);
            if let Some(body) = rrect(cx - w / 2.0, cy - h / 2.0, w, h, 2.2 * k) {
                pix.stroke_path(&body, &p, &st, rot, None);
            }
            let dx = cx - w / 2.0 + w * 0.36;
            if let Some(div) = poly(&[(dx, cy - h / 2.0), (dx, cy + h / 2.0)]) {
                pix.stroke_path(&div, &p, &st, rot, None);
            }
            if let Some(band) = rrect(cx - w / 2.0 + 1.0 * k, cy - h / 2.0 + 1.0 * k, w * 0.36 - 1.0 * k, h - 2.0 * k, 1.2 * k) {
                pix.fill_path(&band, &paint(col, alpha / 3), FillRule::Winding, rot, None);
            }
        }
        Item::Undo | Item::Redo => {
            let s = if item == Item::Undo { -1.0 } else { 1.0 };
            let cx = cx + 0.75 * s * k;
            let dx = s * k;
            outline(pix, scaled_poly(cx, cy, k, &[(3.5 * s, -6.0), (7.5 * s, -2.0), (3.5 * s, 2.0)], false));
            let mut pb = PathBuilder::new();
            pb.move_to(cx + 7.0 * dx, cy - 2.0 * k);
            pb.line_to(cx - 2.0 * dx, cy - 2.0 * k);
            pb.cubic_to(cx - 9.0 * dx, cy - 2.0 * k, cx - 9.0 * dx, cy + 7.0 * k, cx - 2.0 * dx, cy + 7.0 * k);
            pb.line_to(cx + 3.0 * dx, cy + 7.0 * k);
            outline(pix, pb.finish());
        }
        Item::Pin => {
            let rot = Transform::from_rotate_at(35.0, cx, cy);
            let k = k * 1.22;
            let body = [(-2.6, -6.6), (2.6, -6.6), (2.6, -1.0), (5.2, 2.2), (-5.2, 2.2), (-2.6, -1.0), (-2.6, -6.6)];
            if let Some(path) = scaled_poly(cx, cy, k, &body, false) {
                pix.fill_path(&path, &paint(col, alpha / 4), FillRule::Winding, rot, None);
                pix.stroke_path(&path, &p, &st, rot, None);
            }
            if let Some(path) = scaled_poly(cx, cy, k, &[(0.0, 2.2), (0.0, 6.6)], false) {
                pix.stroke_path(&path, &p, &st, rot, None);
            }
        }
        Item::Tool(Tool::Text) => segs(pix, &st, &[&[(-6.0, -6.6), (6.0, -6.6)], &[(0.0, -6.6), (0.0, 7.0)]]),
        Item::Tool(Tool::Mosaic) | Item::MosaicKind(0) => {
            let s = if item == Item::MosaicKind(0) { 5.6 * k } else { 6.6 * k };
            for (dx, dy, a) in [(0.0, 0.0, alpha), (1.0, 1.0, alpha), (1.0, 0.0, alpha / 3), (0.0, 1.0, alpha / 3)] {
                pix.fill_box([cx - s - k / 2.0 + dx * (s + k), cy - s - k / 2.0 + dy * (s + k), s, s], &paint(col, a));
            }
        }
        Item::Tool(Tool::Number) => {
            outline(pix, PathBuilder::from_circle(cx, cy, 7.6 * k));
            pix.stroke_opt(scaled(&[(-1.6, -1.9), (0.7, -3.3), (0.7, 3.3)]), &p, &Stroke { width: 1.5 * k, ..st.clone() });
        }
        Item::Save => {
            let a = [(-7.0, 1.0), (-7.0, 7.0), (7.0, 7.0), (7.0, 1.0)];
            let b = [(0.0, -7.0), (0.0, 3.0)];
            let c = [(-4.0, -1.0), (0.0, 3.0), (4.0, -1.0)];
            segs(pix, &st, &[&a, &b, &c]);
        }
        Item::Close => segs(pix, &st, &[&[(-7.0, -7.0), (7.0, 7.0)], &[(7.0, -7.0), (-7.0, 7.0)]]),
        Item::Slider | Item::Strength | Item::Swatch(_) | Item::CustomColor => {}
        Item::Fill(v) => {
            if let Some(path) = rrect(cx - 6.0 * k, cy - 5.0 * k, 12.0 * k, 10.0 * k, 2.0 * k) {
                match v {
                    1 => pix.fill_p(&path, &paint(col, alpha / 3)),
                    2 => pix.fill_p(&path, &p),
                    _ => {}
                }
                pix.stroke_opt(Some(path), &p, &st);
            }
        }
        Item::Dash => {
            let dashed = Stroke { width: 1.9 * k, line_cap: LineCap::Butt, dash: StrokeDash::new(vec![3.2 * k, 2.6 * k], 0.0), ..Default::default() };
            pix.stroke_opt(scaled(&[(-8.0, 0.0), (8.0, 0.0)]), &p, &dashed);
        }
        Item::ArrowStyle(v) => {
            let head = &[(1.0, -4.5), (7.0, 0.0), (1.0, 4.5)];
            if v < 4 {
                seg(pix, &[(-7.0, 0.0), (if v < 2 { 7.0 } else { 1.0 }, 0.0)]);
            }
            match v {
                0 => {}
                1 => seg(pix, head),
                2 => pix.fill_opt(scaled_poly(cx, cy, k, head, true), &p),
                3 => outline(pix, scaled_poly(cx, cy, k, head, true)),
                _ => pix.fill_opt(scaled(&[(-7.0, -0.5), (0.5, -2.6), (0.5, -4.6), (7.0, 0.0), (0.5, 4.6), (0.5, 2.6), (-7.0, 0.5), (-7.0, -0.5)]), &p),
            }
        }
        Item::MosaicShape(v) => {
            if v == 0 {
                pix.stroke_opt(scaled(&[(-4.4, 4.4), (4.4, -4.4)]), &p, &cap_stroke(4.6 * k));
            } else {
                let (hw, hh, c, m, v) = (6.5, 5.5, 3.0, 1.5, 0.75);
                let flat = Stroke { width: 1.7 * k, line_cap: LineCap::Butt, line_join: LineJoin::Miter, ..Default::default() };
                for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                    pix.stroke_opt(scaled(&[(sx * hw, sy * (hh - c)), (sx * hw, sy * hh), (sx * (hw - c), sy * hh)]), &p, &flat);
                }
                let h = [(-m, -hh), (m, -hh)];
                let b = [(-m, hh), (m, hh)];
                let l = [(-hw, -v), (-hw, v)];
                let r = [(hw, -v), (hw, v)];
                segs(pix, &flat, &[&h, &b, &l, &r]);
            }
        }
        Item::MosaicKind(_) => {
            for (r, a) in [(7.0, alpha / 6), (5.6, alpha / 5), (4.2, alpha / 4), (2.8, alpha / 3)] {
                pix.fill_circle(cx, cy, r * k, &paint(col, a));
            }
        }
        Item::Bold => {
            let thick = Stroke { width: 2.8 * k, line_cap: LineCap::Butt, ..Default::default() };
            segs(pix, &thick, &[&[(-6.0, -5.5), (6.0, -5.5)], &[(0.0, -5.5), (0.0, 7.0)]]);
        }
        Item::Confirm => seg(pix, &[(-8.0, 0.5), (-3.0, 5.5), (8.0, -5.5)]),
        Item::Reset => {
            let g = |x: f32, y: f32| ((x - 12.0) * 0.7, (y - 12.0) * 0.7);
            let mut arc: Vec<_> = (0..=42).map(|i| (180.0 - i as f32 * 7.5_f32).to_radians()).map(|a| g(12.0 + 9.0 * a.cos(), 12.0 + 9.0 * a.sin())).collect();
            arc.push(g(3.0, 8.0));
            segs(pix, &st, &[&arc, &[g(3.0, 3.0), g(3.0, 8.0), g(8.0, 8.0)]]);
        }
    }
}
