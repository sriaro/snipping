use tiny_skia::Pixmap;

type Rgb = [f32; 3];

type Pieces = [[Rgb; 2]; 4];

const ON_LIGHT: Pieces = [
    [[72.0, 224.0, 200.0], [60.0, 208.0, 234.0]],
    [[76.0, 198.0, 255.0], [60.0, 164.0, 255.0]],
    [[60.0, 148.0, 255.0], [104.0, 144.0, 255.0]],
    [[144.0, 148.0, 255.0], [116.0, 182.0, 255.0]],
];
const ON_DARK: Pieces = [
    [[56.0, 216.0, 192.0], [46.0, 198.0, 222.0]],
    [[52.0, 186.0, 249.0], [36.0, 153.0, 249.0]],
    [[38.0, 132.0, 252.0], [80.0, 128.0, 253.0]],
    [[126.0, 132.0, 253.0], [94.0, 166.0, 247.0]],
];
const WHITE: Rgb = [255.0; 3];

fn mix(from: Rgb, to: Rgb, amount: f32) -> Rgb {
    std::array::from_fn(|i| from[i] + (to[i] - from[i]) * amount.clamp(0.0, 1.0))
}

fn deepen(color: Rgb, amount: f32) -> Rgb {
    let peak = color[0].max(color[1]).max(color[2]);
    color.map(|c| (peak - (peak - c) * (1.0 + amount)).max(0.0) * (1.0 - amount * 0.3))
}

fn rounded_box([x, y]: [f32; 2], [left, top, right, bottom]: [f32; 4], radius: f32) -> f32 {
    let x = (x - (left + right) / 2.0).abs() - (right - left) / 2.0 + radius;
    let y = (y - (top + bottom) / 2.0).abs() - (bottom - top) / 2.0 + radius;
    x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - radius
}

struct Shape {
    outer: f32,
    hole: f32,
    lap: f32,
    radius: f32,
    line: f32,
    shade: f32,
    pieces: &'static Pieces,
}

impl Shape {
    fn new(size: f32, dark: bool) -> Self {
        let outer = size / 2.0 - (size * 0.03).round().max(1.0);
        let hole = (outer * 0.31).round();
        let lap = if size < 24.0 { 0.0 } else { (outer * 0.28).round() };
        let (line, shade) = if size <= 32.0 { (0.0, 0.1) } else { ((outer * 0.018).max(0.8), 0.3) };
        Self { outer, hole, lap, radius: outer * 0.27, line, shade, pieces: if dark { &ON_DARK } else { &ON_LIGHT } }
    }

    fn cap(&self, x: f32, y: f32) -> f32 {
        let far = self.outer * 2.0;
        let radius = if self.lap > 0.0 { self.radius } else { 0.0 };
        rounded_box([x, y], [-self.hole - self.lap, -self.outer, far, -self.hole], radius)
    }

    fn color(&self, x: f32, y: f32) -> Option<Rgb> {
        let edge = rounded_box([x, y], [-self.outer, -self.outer, self.outer, self.outer], self.radius);
        if edge >= 0.0 || x.abs().max(y.abs()) < self.hole {
            return None;
        }
        let turn = if y < -self.hole && x < self.hole {
            0
        } else if x > self.hole && y < self.hole {
            1
        } else if y > self.hole && x > -self.hole {
            2
        } else {
            3
        };
        let (u, v) = [(x, y), (y, -x), (-x, -y), (-y, x)][turn];
        let start = -self.hole - self.lap;
        let paint = |piece: usize, along: f32| mix(self.pieces[piece][0], self.pieces[piece][1], (along - start) / (self.outer - start));
        let shaded = |color: Rgb, distance: f32| deepen(color, self.shade * (-distance.max(0.0) / (self.outer * 0.08)).exp());
        let distance = self.cap(u, v);
        let under = paint((turn + 3) % 4, -v);
        if distance >= 0.0 {
            return Some(shaded(under, distance));
        }
        let mut color = paint(turn, u);
        if self.lap > 0.0 {
            let seen = (0.5 - (u + self.hole) / (self.lap * 1.7)).clamp(0.0, 1.0);
            color = mix(color, deepen(mix(color, under, 0.5), 0.16), seen * seen * (3.0 - 2.0 * seen));
            let depth = (1.0 + distance / (self.outer * 0.13)).clamp(0.0, 1.0);
            color = mix(color, WHITE, 0.2 * seen * depth * depth);
        }
        let color = shaded(color, self.cap(v, -u));
        let fade = 1.0 - (u + self.hole) / (self.hole * 1.6);
        Some(if -distance < self.line { mix(color, WHITE, 0.62 * fade.clamp(0.0, 1.0)) } else { color })
    }
}

fn frame(pix: &mut Pixmap, size: f32, dark: bool) {
    let side = pix.width() as usize;
    let shape = Shape::new(size, dark);
    let unit = |i: usize| ((i as f32 + 0.5) / side as f32 - 0.5) * size;
    for (i, pixel) in pix.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
        if let Some([r, g, b]) = shape.color(unit(i % side), unit(i / side)) {
            *pixel = [r, g, b, 255.0].map(|v| v.round() as u8);
        }
    }
}

pub fn render(size: u32, dark: bool) -> Pixmap {
    let samples = if size <= 64 { 8 } else { 4 };
    let side = size.checked_mul(samples).expect("icon dimensions");
    let mut source = Pixmap::new(side, side).expect("icon canvas");
    frame(&mut source, size as f32, dark);
    let mut out = Pixmap::new(size, size).expect("non-zero icon size");
    let n = samples as usize;
    let width = side as usize;
    let rows = source.data().as_chunks::<4>().0.chunks_exact(width * n);
    let output = out.data_mut().as_chunks_mut::<4>().0.chunks_exact_mut(size as usize);
    let count = samples * samples;
    for (strip, dst) in rows.zip(output) {
        for (x, pixel) in dst.iter_mut().enumerate() {
            let mut sum = [0u32; 4];
            for row in strip.chunks_exact(width) {
                for rgba in &row[x * n..(x + 1) * n] {
                    for (total, &channel) in sum.iter_mut().zip(rgba) {
                        *total += u32::from(channel);
                    }
                }
            }
            *pixel = sum.map(|v| ((v + count / 2) / count) as u8);
        }
    }
    out
}

pub fn render_rgba(size: u32, dark: bool) -> Vec<u8> {
    let mut data = render(size, dark).take();
    for px in data.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    data
}
