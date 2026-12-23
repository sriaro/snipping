use cosmic_text::{Attrs, Buffer, Color, Cursor, FontSystem, Metrics, Shaping, SwashCache, Weight};
use tiny_skia::Pixmap;

const CACHE_ENTRIES: usize = 64;

pub const MAX_CHARS: usize = 2000;

pub struct Layout {
    text: String,
    split: usize,
    size_bits: u32,
    bold: bool,
    buffer: Buffer,
    pub bounds: [f32; 4],
    pub underlines: Vec<[f32; 3]>,
    used: u64,
}

fn cursor_at(buffer: &Buffer, mut byte: usize) -> Cursor {
    for (i, line) in buffer.lines.iter().enumerate() {
        let len = line.text().len();
        if byte <= len || i + 1 == buffer.lines.len() {
            return Cursor::new(i, byte.min(len));
        }
        byte = byte.saturating_sub(len + line.ending().as_str().len());
    }
    Cursor::new(0, 0)
}

impl Layout {
    pub fn cursor(&self, offset: usize) -> (f32, f32) {
        let byte = self.text.floor_char_boundary(self.split.saturating_add(offset).min(self.text.len()));
        let cursor = cursor_at(&self.buffer, byte);
        self.buffer.cursor_position(&cursor).unwrap_or((0.0, 0.0))
    }
}

pub struct Shaper {
    fs: FontSystem,
    swash: SwashCache,
    entries: Vec<Layout>,
    tick: u64,
}

impl Shaper {
    pub fn new(fs: FontSystem) -> Self {
        Self { fs, swash: SwashCache::new(), entries: Vec::new(), tick: 0 }
    }

    fn entry(&mut self, text: &str, preedit: &str, size: f32, bold: bool) -> usize {
        fn limit(s: &str) -> &str {
            s.char_indices().nth(MAX_CHARS).map_or(s, |(i, _)| &s[..i])
        }
        let (text, preedit) = (limit(text), limit(preedit));
        let bits = size.to_bits();
        self.tick += 1;
        if let Some(i) = self.entries.iter().position(|e| {
            e.size_bits == bits && e.bold == bold && e.split == text.len() && e.text.split_at(e.split) == (text, preedit)
        }) {
            self.entries[i].used = self.tick;
            return i;
        }
        let mut b = Buffer::new(&mut self.fs, Metrics::new(size, (size * 1.3).ceil()));
        b.set_size(None, None);
        let attrs = if bold { Attrs::new().weight(Weight::BOLD) } else { Attrs::new() };
        let split = text.len();
        let text = [text, preedit].concat();
        b.set_text(&text, &attrs, Shaping::Advanced, None);
        b.shape_until_scroll(&mut self.fs, false);
        let mut bounds = [0.0f32, 0.0, 0.0, (size * 1.3).ceil()];
        let mut underlines = Vec::new();
        let start = cursor_at(&b, split);
        let end = cursor_at(&b, text.len());
        for run in b.layout_runs() {
            bounds[2] = bounds[2].max(run.line_w);
            bounds[3] = bounds[3].max(run.line_top + run.line_height);
            if !preedit.is_empty() && run.line_i >= start.line {
                for (x, w) in run.highlight(start, end) {
                    underlines.push([x, run.line_top, w]);
                }
            }
            for glyph in run.glyphs {
                let g = glyph.physical((0.0, run.line_y), 1.0);
                if let Some(image) = self.swash.get_image(&mut self.fs, g.cache_key) {
                    let p = image.placement;
                    let (x, y) = ((g.x + p.left) as f32, (g.y - p.top) as f32);
                    bounds[0] = bounds[0].min(x);
                    bounds[1] = bounds[1].min(y);
                    bounds[2] = bounds[2].max(x + p.width as f32);
                    bounds[3] = bounds[3].max(y + p.height as f32);
                }
            }
        }
        let e = Layout { text, split, size_bits: bits, bold, buffer: b, bounds, underlines, used: self.tick };
        if self.entries.len() < CACHE_ENTRIES {
            self.entries.push(e);
            self.entries.len() - 1
        } else {
            let i = self.entries.iter().enumerate().min_by_key(|(_, e)| e.used).map_or(0, |(i, _)| i);
            self.entries[i] = e;
            i
        }
    }

    pub fn layout(&mut self, text: &str, preedit: &str, size: f32, bold: bool) -> &Layout {
        let i = self.entry(text, preedit, size, bold);
        &self.entries[i]
    }

    pub fn draw(&mut self, pix: &mut Pixmap, (text, preedit): (&str, &str), (x, y): (f32, f32), size: f32, color: [u8; 3], bold: bool) -> &Layout {
        let i = self.entry(text, preedit, size, bold);
        let layout = &self.entries[i];
        let (pw, ph) = (pix.width() as i32, pix.height() as i32);
        let (ox, oy) = (x.round() as i32, y.round() as i32);
        let data = pix.data_mut();
        let ink = Color::rgb(color[0], color[1], color[2]);
        let start = cursor_at(&layout.buffer, layout.split);
        for run in layout.buffer.layout_runs() {
            for glyph in run.glyphs {
                let g = glyph.physical((0.0, run.line_y), 1.0);
                let composing = run.line_i > start.line || (run.line_i == start.line && glyph.end > start.index);
                self.swash.with_pixels(&mut self.fs, g.cache_key, ink, |dx, dy, c| {
                    let (xx, yy) = (ox + g.x + dx, oy + g.y + dy);
                    if xx < 0 || yy < 0 || xx >= pw || yy >= ph || c.a() == 0 { return; }
                    let ca = if composing { u32::from(c.a()) * 170 / 255 } else { u32::from(c.a()) };
                    let inv = 255 - ca;
                    let i = (yy as usize * pw as usize + xx as usize) * 4;
                    data[i] = ((c.r() as u32 * ca + data[i] as u32 * inv) / 255) as u8;
                    data[i + 1] = ((c.g() as u32 * ca + data[i + 1] as u32 * inv) / 255) as u8;
                    data[i + 2] = ((c.b() as u32 * ca + data[i + 2] as u32 * inv) / 255) as u8;
                    data[i + 3] = (ca + data[i + 3] as u32 * inv / 255) as u8;
                });
            }
        }
        layout
    }
}
