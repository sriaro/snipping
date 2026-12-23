use crate::{app_convert::windows_dir, par::lock};
use std::borrow::Cow;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use swash::scale::{Render, ScaleContext, Source};
use swash::{CacheKey, FontRef, GlyphId, GlyphMetrics, tag_from_bytes, zeno::Format};
use tiny_skia::Pixmap;
use windows::{Win32::{Foundation::*, Globalization::*, Graphics::Gdi::*, System::Memory::*}, core::w};

pub struct Bitmap {
    pub w: u32,
    pub h: u32,
    pub alpha: Vec<u8>,
}

struct Mask<C = Vec<u8>> {
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    cov: C,
}

#[derive(Clone, Copy, Default)]
struct Metrics {
    xmin: i32,
    ymin: i32,
    width: usize,
    height: usize,
    advance_width: f32,
}

struct Kept {
    m: Metrics,
    cov: Vec<u8>,
}

trait Cov {
    fn bytes(&self) -> &[u8];
}

impl Cov for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

impl Cov for Arc<Kept> {
    fn bytes(&self) -> &[u8] {
        &self.cov
    }
}

type Glyph = Mask<Arc<Kept>>;

struct Fallback {
    paths: Vec<PathBuf>,
    font: Mutex<Option<Option<Arc<FontFile>>>>,
}

impl Fallback {
    fn get(&self) -> Option<Arc<FontFile>> {
        lock(&self.font).get_or_insert_with(|| self.paths.iter().find_map(|p| FontFile::load(p)).map(Arc::new)).clone()
    }
}

static FALLBACKS: OnceLock<Vec<Fallback>> = OnceLock::new();

pub fn release_fallbacks() {
    for f in FALLBACKS.get().map_or(&[][..], |v| &v[..]) {
        *lock(&f.font) = None;
    }
    for t in [&REGULAR, &SEMIBOLD].into_iter().filter_map(|ui| ui.get()?.as_ref()) {
        let mut drawn = lock(&t.primary.drawn);
        drawn.glyphs.clear();
        drawn.bytes = 0;
    }
    system::release();
}

struct FontFile {
    bytes: FontBytes,
    offset: u32,
    key: CacheKey,
    glyphs: u16,
    scaler: Mutex<ScaleContext>,
    drawn: Mutex<Drawn>,
}

#[derive(Default)]
struct Drawn {
    glyphs: Vec<((GlyphId, u32), Arc<Kept>)>,
    bytes: usize,
}

const KEPT_GLYPHS: usize = 1024;
const KEPT_BYTES: usize = 1 << 20;

impl FontFile {
    fn load(path: &Path) -> Option<Self> {
        let bytes = read_font_file(path)?;
        let face = FontRef::from_index(&bytes, 0)?;
        face.table(tag_from_bytes(b"head"))?;
        let (offset, key, glyphs) = (face.offset, face.key, face.metrics(&[]).glyph_count);
        let scaler = Mutex::new(ScaleContext::with_max_entries(1));
        Some(Self { bytes, offset, key, glyphs, scaler, drawn: Mutex::default() })
    }

    fn face(&self) -> FontRef<'_> {
        FontRef { data: &self.bytes, offset: self.offset, key: self.key }
    }

    fn glyph(&self, c: char) -> Option<GlyphId> {
        Some(self.face().charmap().map(c)).filter(|g| *g != 0 && *g < self.glyphs)
    }

    fn units<'a>(face: &FontRef<'a>, px: f32) -> (f32, GlyphMetrics<'a>) {
        let metrics = face.glyph_metrics(&[]);
        (px / metrics.units_per_em().max(1) as f32, metrics)
    }

    fn vmetrics(&self, px: f32) -> (f32, f32) {
        let m = self.face().metrics(&[]);
        if px.is_nan() || px <= 0.0 || m.units_per_em == 0 {
            return (px * 0.9, -px * 0.25);
        }
        let scale = px / m.units_per_em as f32;
        (m.ascent * scale, -m.descent * scale)
    }

    fn advance(&self, g: GlyphId, px: f32) -> f32 {
        let (scale, metrics) = Self::units(&self.face(), px);
        metrics.advance_width(g) * scale
    }

    fn rasterize(&self, g: GlyphId, px: f32) -> (Metrics, Vec<u8>) {
        if px.is_nan() || px <= 0.0 {
            return (Metrics::default(), Vec::new());
        }
        let face = self.face();
        let (scale, metrics) = Self::units(&face, px);
        let advance_width = metrics.advance_width(g) * scale;
        let mut context = lock(&self.scaler);
        let mut scaler = context.builder(face).size(px).build();
        let img = Render::new(&[Source::Outline]).format(Format::Alpha).render(&mut scaler, g);
        drop(context);
        if let Some(img) = img {
            let (w, h) = (img.placement.width as usize, img.placement.height as usize);
            if w > 0 && h > 0 && w <= 4096 && h <= 4096 {
                return (
                    Metrics {
                        xmin: img.placement.left,
                        ymin: img.placement.top - img.placement.height as i32,
                        width: w,
                        height: h,
                        advance_width,
                    },
                    img.data,
                );
            }
        }
        (Metrics { advance_width, ..Default::default() }, Vec::new())
    }

    fn drawn(&self, g: GlyphId, px: f32) -> Arc<Kept> {
        let key = (g, px.to_bits());
        let at = |d: &Drawn| d.glyphs.binary_search_by_key(&key, |e| e.0);
        let drawn = lock(&self.drawn);
        if let Ok(i) = at(&drawn) {
            return drawn.glyphs[i].1.clone();
        }
        drop(drawn);
        let (m, cov) = self.rasterize(g, px);
        let kept = Arc::new(Kept { m, cov });
        let mut drawn = lock(&self.drawn);
        if drawn.glyphs.len() >= KEPT_GLYPHS || drawn.bytes + kept.cov.len() > KEPT_BYTES {
            drawn.glyphs.clear();
            drawn.bytes = 0;
        }
        if let Err(i) = at(&drawn) {
            drawn.bytes += kept.cov.len();
            drawn.glyphs.insert(i, (key, kept.clone()));
        }
        kept
    }
}

pub struct Text {
    primary: Arc<FontFile>,
    weight: u16,
}

static REGULAR: OnceLock<Option<Arc<Text>>> = OnceLock::new();
static SEMIBOLD: OnceLock<Option<Arc<Text>>> = OnceLock::new();

impl Text {
    pub fn load() -> Option<Arc<Self>> {
        REGULAR.get_or_init(|| Self::load_from(&["segoeui.ttf", "arial.ttf"], 400).map(Arc::new)).clone()
    }

    pub fn load_semibold() -> Option<Arc<Self>> {
        let names = &["seguisb.ttf", "segoeuib.ttf", "segoeui.ttf", "arial.ttf"];
        SEMIBOLD.get_or_init(|| Self::load_from(names, 600).map(Arc::new)).clone()
    }

    pub fn preload() {
        std::thread::spawn(|| drop(Self::load()));
        std::thread::spawn(|| drop(Self::load_semibold()));
    }

    fn load_from(primary_names: &[&str], weight: u16) -> Option<Self> {
        let dir = windows_dir().join("Fonts");
        let primary = primary_names.iter().find_map(|n| FontFile::load(&dir.join(n))).map(Arc::new)?;
        Some(Self { primary, weight })
    }

    fn shown(&self, c: char) -> Option<char> {
        match c {
            '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' => None,
            _ if c.is_control() && self.primary.glyph(c).is_none() => matches!(c, '\t' | '\n').then_some(' '),
            _ => Some(c),
        }
    }

    fn font_for(&self, c: char) -> (Arc<FontFile>, GlyphId) {
        if let Some(glyph) = self.primary.glyph(c) {
            return (self.primary.clone(), glyph);
        }
        let tried = if ('\u{1F000}'..='\u{1FFFF}').contains(&c) { 1 } else { usize::MAX };
        let fallbacks = FALLBACKS.get_or_init(|| {
            let dir = windows_dir().join("Fonts");
            let list = [&["seguisym.ttf"][..], &["Nirmala.ttc", "nirmala.ttf"], &["msyh.ttc"], &["YuGothR.ttc"], &["malgun.ttf"], &["simsun.ttc"]];
            list.iter().map(|names| Fallback { paths: names.iter().map(|n| dir.join(n)).collect(), font: Mutex::new(None) }).collect()
        });
        fallbacks
            .iter()
            .take(tried)
            .filter_map(Fallback::get)
            .find_map(|f| f.glyph(c).map(|g| (f, g)))
            .unwrap_or_else(|| (self.primary.clone(), 0))
    }

    pub fn vmetrics(&self, px: f32) -> (f32, f32) {
        self.primary.vmetrics(px)
    }

    pub fn line_height(&self, px: f32) -> f32 {
        let (a, d) = self.vmetrics(px);
        (a - d).ceil().max(1.0)
    }

    fn run(&self, s: &str, px: f32) -> (Vec<Glyph>, u32, u32) {
        let (ascent, descent) = self.vmetrics(px);
        let h = (ascent - descent).ceil().max(1.0) as u32;
        let mut pen = 0.0f32;
        let mut glyphs = Vec::new();
        for c in s.chars().filter_map(|c| self.shown(c)) {
            let (font, g) = self.font_for(c);
            let cov = font.drawn(g, px);
            let m = cov.m;
            let y = (ascent - (m.ymin + m.height as i32) as f32).round() as i32;
            glyphs.push(Glyph { x: pen.round() as i32 + m.xmin, y, w: m.width, h: m.height, cov });
            pen += m.advance_width;
        }
        (glyphs, pen.ceil().max(1.0) as u32, h)
    }

    pub fn measure(&self, s: &str, px: f32) -> f32 {
        self.advance(s, px).ceil().max(1.0)
    }

    pub fn advance(&self, s: &str, px: f32) -> f32 {
        s.chars().filter_map(|c| self.shown(c)).map(|c| {
            let (font, g) = self.font_for(c);
            font.advance(g, px)
        }).sum()
    }

    pub fn render(&self, s: &str, px: f32) -> Bitmap {
        let (glyphs, w, h) = self.run(s, px);
        let size = (w as usize, h as usize);
        let mut alpha = vec![0u8; size.0 * size.1];
        for glyph in glyphs {
            glyph.paint(&mut alpha, size, (0, 0), |pixel, coverage| *pixel = (*pixel).max(coverage));
        }
        Bitmap { w, h, alpha }
    }

    pub fn draw_centered(&self, pix: &mut Pixmap, s: &str, cx: f32, cy: f32, px: f32, color: [u8; 3]) {
        self.draw_centered_alpha(pix, s, cx, cy, px, color, 1.0);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_centered_alpha(&self, pix: &mut Pixmap, s: &str, cx: f32, cy: f32, px: f32, color: [u8; 3], alpha: f32) {
        let (glyphs, _, _) = self.run(s, px);
        let ink = glyphs.iter().filter(|g| g.w > 0 && g.h > 0).fold(None::<[i32; 4]>, |acc, g| {
            let b = [g.x, g.y, g.x + g.w as i32, g.y + g.h as i32];
            Some(acc.map_or(b, |a| crate::settings::cover(a, b)))
        });
        let Some(b) = ink else { return };
        let my = (b[1] + b[3]) as f32 / 2.0;
        let (mut sum, mut moment) = (0.0f32, 0.0f32);
        for g in &glyphs {
            for row in 0..g.h {
                for col in 0..g.w {
                    let c = g.cov.cov[row * g.w + col] as f32;
                    sum += c;
                    moment += c * (g.x as f32 + col as f32 + 0.5);
                }
            }
        }
        let mx = if sum > 0.0 { moment / sum } else { (b[0] + b[2]) as f32 / 2.0 };
        Self::blit(pix, &glyphs, (cx - mx).round() as i32, (cy - my).round() as i32, color, alpha);
    }

    pub fn draw(&self, pix: &mut Pixmap, s: &str, x: f32, y: f32, px: f32, color: [u8; 3]) {
        let (glyphs, _, _) = self.run(s, px);
        Self::blit(pix, &glyphs, x.round() as i32, y.round() as i32, color, 1.0);
    }

    fn blit(pix: &mut Pixmap, glyphs: &[Glyph], ox: i32, oy: i32, color: [u8; 3], alpha: f32) {
        let size = (pix.width() as usize, pix.height() as usize);
        let pixels = pix.data_mut().as_chunks_mut::<4>().0;
        let ink = ink_color(color, alpha);
        for glyph in glyphs {
            glyph.paint(pixels, size, (i64::from(ox), i64::from(oy)), ink);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_system(&self, pix: &mut Pixmap, s: &str, x: f32, y: f32, px: f32, max_w: f32, color: [u8; 3]) -> Option<f32> {
        if !needs_shaping(s) {
            return None;
        }
        let m = system::line(s, px, self.weight, max_w)?;
        let reach = (m.x + m.w as i32) as f32;
        let (ascent, _) = self.vmetrics(px);
        let offset = (i64::from(x.round() as i32), i64::from(y.round() as i32) + i64::from(ascent.round() as i32));
        let size = (pix.width() as usize, pix.height() as usize);
        m.paint(pix.data_mut().as_chunks_mut::<4>().0, size, offset, ink_color(color, 1.0));
        Some(reach)
    }

    pub fn measure_system(&self, s: &str, px: f32) -> Option<f32> {
        system::measure(s, px, self.weight).map(|w| w as f32)
    }
}

impl<C: Cov> Mask<C> {
    fn paint<T>(&self, pixels: &mut [T], (width, height): (usize, usize), (x, y): (i64, i64), mut ink: impl FnMut(&mut T, u8)) {
        let clip = |offset: i64, origin: i32, source: usize, canvas: usize| {
            let at = offset.saturating_add(i64::from(origin));
            let skip = usize::try_from(at.saturating_neg().max(0)).unwrap_or(usize::MAX);
            let start = usize::try_from(at.max(0)).unwrap_or(usize::MAX);
            (skip, start, source.saturating_sub(skip).min(canvas.saturating_sub(start)))
        };
        let (sx, dx, columns) = clip(x, self.x, self.w, width);
        let (sy, dy, rows) = clip(y, self.y, self.h, height);
        if columns == 0 {
            return;
        }
        let cov = self.cov.bytes();
        for row in 0..rows {
            let src = (sy + row) * self.w + sx;
            let dst = (dy + row) * width + dx;
            for (pixel, &coverage) in pixels[dst..dst + columns].iter_mut().zip(&cov[src..src + columns]) {
                ink(pixel, coverage);
            }
        }
    }
}

fn ink_color(color: [u8; 3], alpha: f32) -> impl Fn(&mut [u8; 4], u8) + Copy {
    let fade = (alpha.clamp(0.0, 1.0) * 256.0) as u32;
    move |d, coverage| {
        let cov = (u32::from(coverage) * fade) >> 8;
        if cov == 0 {
            return;
        }
        let inv = 255 - cov;
        for k in 0..3 {
            d[k] = ((color[k] as u32 * cov + d[k] as u32 * inv) / 255) as u8;
        }
        d[3] = (cov + d[3] as u32 * inv / 255) as u8;
    }
}

pub fn needs_shaping(s: &str) -> bool {
    if s.is_ascii() {
        return false;
    }
    const SHAPED: [(u32, u32); 25] = [
        (0x0300, 0x036F),
        (0x0483, 0x0489),
        (0x0590, 0x109F),
        (0x1100, 0x11FF),
        (0x1780, 0x18AF),
        (0x1900, 0x1C4F),
        (0x1CD0, 0x1CFF),
        (0x1DC0, 0x1DFF),
        (0x200C, 0x200F),
        (0x202A, 0x202E),
        (0x2066, 0x2069),
        (0x20D0, 0x20FF),
        (0x302A, 0x302F),
        (0x3099, 0x309A),
        (0xA800, 0xAAFF),
        (0xABC0, 0xABFF),
        (0xD7B0, 0xD7FF),
        (0xFB1D, 0xFDFF),
        (0xFE20, 0xFE2F),
        (0xFE70, 0xFEFF),
        (0x10800, 0x11FFF),
        (0x1E800, 0x1EFFF),
        (0x1F1E6, 0x1F1FF),
        (0x1F3FB, 0x1F3FF),
        (0xE0020, 0xE007F),
    ];
    let mut prev = None::<char>;
    for c in s.chars() {
        let u = c as u32;
        let complex = u >= 0x300
            && SHAPED.get(SHAPED.partition_point(|&(_, hi)| hi < u)).is_some_and(|&(lo, _)| lo <= u);
        let picto = prev.is_some_and(|p| matches!(p as u32, 0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139 | 0x2190..=0x21FF | 0x2300..=0x23FF | 0x24C2 | 0x25A0..=0x27BF | 0x2900..=0x297F | 0x2B00..=0x2BFF | 0x3030 | 0x303D | 0x3297 | 0x3299 | 0x1F000..=0x1FAFF));
        if complex || c == '\u{FE0F}' && !picto {
            return true;
        }
        prev = Some(c);
    }
    false
}

pub fn normalize_display(s: &str) -> Cow<'_, str> {
    const FIRST_COMBINING_MARK_UTF8_LEAD: u8 = 0xCC;
    if s.is_ascii() || s.bytes().all(|byte| byte < FIRST_COMBINING_MARK_UTF8_LEAD) {
        return Cow::Borrowed(s);
    }
    let src: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        if IsNormalizedString(NormalizationC, &src).is_ok() {
            return Cow::Borrowed(s);
        }
        let mut want = NormalizeString(NormalizationC, &src, None);
        for _ in 0..4 {
            if want <= 0 {
                break;
            }
            let mut out = vec![0u16; want as usize];
            let got = NormalizeString(NormalizationC, &src, Some(&mut out));
            if got > 0 {
                out.truncate(got as usize);
                return match String::from_utf16(&out) {
                    Ok(n) if n != s => Cow::Owned(n),
                    _ => Cow::Borrowed(s),
                };
            }
            if GetLastError() != ERROR_INSUFFICIENT_BUFFER {
                break;
            }
            want = -got;
        }
    }
    Cow::Borrowed(s)
}

mod system {
    use super::{Arc, COLORREF, Mask, Mutex, RECT, w, *};

    struct Key {
        text: Box<str>,
        px: u32,
        weight: u16,
        room: i32,
    }

    struct Kept {
        masks: Vec<(Key, Arc<Mask>)>,
        bytes: usize,
    }

    static KEPT: Mutex<Kept> = Mutex::new(Kept { masks: Vec::new(), bytes: 0 });

    pub(super) const KEPT_MASKS: usize = 64;
    pub(super) const KEPT_BYTES: usize = 1 << 20;

    const MAX_UNITS: usize = 1024;

    pub(super) fn release() {
        let mut kept = lock(&KEPT);
        kept.masks = Vec::new();
        kept.bytes = 0;
    }

    pub(super) fn line(s: &str, px: f32, weight: u16, max_w: f32) -> Option<Arc<Mask>> {
        let (bits, room) = (px.to_bits(), if max_w.is_nan() { 0 } else { max_w.clamp(0.0, 8192.0).floor() as i32 });
        let mut kept = lock(&KEPT);
        let same = |(k, _): &(Key, Arc<Mask>)| k.px == bits && k.weight == weight && k.room == room && *k.text == *s;
        let e = match kept.masks.iter().position(same) {
            Some(i) => kept.masks.remove(i),
            None => {
                let m = Arc::new(render(s, px, weight, room)?);
                let size = m.cov.len();
                if size > KEPT_BYTES {
                    return Some(m);
                }
                while !kept.masks.is_empty() && (kept.masks.len() >= KEPT_MASKS || kept.bytes + size > KEPT_BYTES) {
                    let (_, old) = kept.masks.remove(0);
                    kept.bytes -= old.cov.len();
                }
                kept.bytes += size;
                (Key { text: s.into(), px: bits, weight, room }, m)
            }
        };
        let m = e.1.clone();
        kept.masks.push(e);
        Some(m)
    }

    pub(super) fn measure(s: &str, px: f32, weight: u16) -> Option<i32> {
        let mut text = utf16(s);
        let gdi = Gdi::new(px, weight)?;
        gdi.width(&mut text)
    }

    fn utf16(s: &str) -> Vec<u16> {
        let mut out = Vec::with_capacity(s.len().min(MAX_UNITS));
        const BIDI_CONTROL_UTF8_LEAD: u8 = 0xE2;
        if s.len() <= MAX_UNITS - 2 && memchr::memchr(BIDI_CONTROL_UTF8_LEAD, s.as_bytes()).is_none() {
            out.extend(s.encode_utf16());
            return out;
        }
        let mut next_direction = (0, '\u{202A}');
        for (i, c) in s.char_indices() {
            if out.len() + 3 > MAX_UNITS {
                out.push(0x2026);
                break;
            }
            let c = match c {
                '\u{202D}' | '\u{2066}' => '\u{202A}',
                '\u{202E}' | '\u{2067}' => '\u{202B}',
                '\u{2068}' => {
                    if i >= next_direction.0 {
                        let start = i + c.len_utf8();
                        let (mut offset, mut direction) = (s.len() - start, '\u{202A}');
                        for (at, ch) in s[start..].char_indices() {
                            if matches!(ch as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF) {
                                (offset, direction) = (at, '\u{202B}');
                                break;
                            }
                            if ch == '\u{2069}' || ch.is_alphabetic() {
                                (offset, direction) = (at, '\u{202A}');
                                break;
                            }
                        }
                        next_direction = (start + offset, direction);
                    }
                    next_direction.1
                }
                '\u{2069}' => '\u{202C}',
                '\u{2060}' => '\u{FEFF}',
                c => c,
            };
            out.extend_from_slice(c.encode_utf16(&mut [0; 2]));
        }
        out
    }

    #[derive(Default)]
    struct Gdi {
        dc: HDC,
        font: HFONT,
        old_font: HGDIOBJ,
        bmp: HBITMAP,
        old_bmp: HGDIOBJ,
        tm: TEXTMETRICW,
    }

    impl Gdi {
        fn new(px: f32, weight: u16) -> Option<Self> {
            let size = px.round();
            if !(1.0..=1024.0).contains(&size) {
                return None;
            }
            unsafe {
                let dc = CreateCompatibleDC(None);
                if dc.is_invalid() {
                    return None;
                }
                let mut g = Gdi { dc, ..Default::default() };
                let face = if weight >= 600 { w!("Segoe UI Semibold") } else { w!("Segoe UI") };
                let (prec, clip, qual) = (OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY);
                g.font = CreateFontW(-(size as i32), 0, 0, 0, weight as i32, 0, 0, 0, DEFAULT_CHARSET, prec, clip, qual, 0, face);
                if g.font.is_invalid() {
                    return None;
                }
                g.old_font = SelectObject(dc, g.font.into());
                if g.old_font.is_invalid() || !GetTextMetricsW(dc, &mut g.tm).as_bool() {
                    return None;
                }
                Some(g)
            }
        }

        fn width(&self, text: &mut [u16]) -> Option<i32> {
            if text.is_empty() {
                return Some(0);
            }
            let mut r = RECT::default();
            let ok = unsafe { DrawTextW(self.dc, text, &mut r, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX) } != 0;
            ok.then_some(r.right - r.left)
        }
    }

    impl Drop for Gdi {
        fn drop(&mut self) {
            unsafe {
                if !self.old_bmp.is_invalid() {
                    SelectObject(self.dc, self.old_bmp);
                }
                if !self.old_font.is_invalid() {
                    SelectObject(self.dc, self.old_font);
                }
                if !self.bmp.is_invalid() {
                    let _ = DeleteObject(self.bmp.into());
                }
                if !self.font.is_invalid() {
                    let _ = DeleteObject(self.font.into());
                }
                let _ = DeleteDC(self.dc);
            }
        }
    }

    pub(super) fn render(s: &str, px: f32, weight: u16, room: i32) -> Option<Mask> {
        let mut text = utf16(s);
        if text.is_empty() || room <= 0 {
            return None;
        }
        let room = room.min(8192);
        let mut gdi = Gdi::new(px, weight)?;
        let whole = gdi.width(&mut text)?;
        let (cut, line_w) = (whole > room, whole.clamp(0, room));
        let (ascent, height) = (gdi.tm.tmAscent, gdi.tm.tmHeight);
        let pad = px.round() as i32;
        let (w, h) = (line_w + 2 * pad, height + 2 * pad);
        if w <= 0 || h <= 0 || w > 16384 || h > 4096 {
            return None;
        }
        let bits = unsafe {
            let (bmp, bits) = crate::menu::make_dib(gdi.dc, w, h)?;
            gdi.bmp = bmp;
            gdi.old_bmp = SelectObject(gdi.dc, bmp.into());
            if gdi.old_bmp.is_invalid() {
                return None;
            }
            SetBkMode(gdi.dc, TRANSPARENT);
            SetTextColor(gdi.dc, COLORREF(0x00FF_FFFF));
            bits as *mut u32
        };
        let (wu, hu) = (w as usize, h as usize);
        let lit = |p: &u32| *p & 0xFF_FFFF != 0;
        let (mut right, mut bounds) = (pad + line_w, (wu, hu, 0, 0));
        for _ in 0..3 {
            unsafe { std::ptr::write_bytes(bits, 0, wu * hu) };
            let mut r = RECT { left: pad, top: pad, right, bottom: pad + height };
            if unsafe { DrawTextW(gdi.dc, &mut text, &mut r, DT_NOCLIP | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS) } == 0 {
                return None;
            }
            let _ = unsafe { GdiFlush() };
            let pixels = unsafe { std::slice::from_raw_parts(bits, wu * hu) };
            let (mut x0, mut y0, mut x1, mut y1) = (wu, hu, 0, 0);
            for (y, row) in pixels.chunks_exact(wu).enumerate() {
                let Some(a) = row.iter().position(lit) else { continue };
                let b = row.iter().rposition(lit).unwrap_or(a);
                (x0, y0, x1, y1) = (x0.min(a), y0.min(y), x1.max(b + 1), y + 1);
            }
            bounds = (x0, y0, x1, y1);
            let over = x1 as i32 - (pad + room + 1);
            if !cut || over <= 0 || right - over <= pad {
                break;
            }
            right -= over;
        }
        let (x0, y0, mut x1, y1) = bounds;
        if cut {
            x1 = x1.min((pad + room + 1) as usize);
        }
        if x0 >= x1 {
            return Some(Mask { x: 0, y: 0, w: 0, h: 0, cov: Vec::new() });
        }
        let mut cov = Vec::with_capacity((x1 - x0) * (y1 - y0));
        let pixels = unsafe { std::slice::from_raw_parts(bits, wu * hu) };
        for row in pixels.chunks_exact(wu).take(y1).skip(y0) {
            cov.extend(row[x0..x1].iter().map(|p| {
                let [b, g, r, _] = p.to_le_bytes();
                b.max(g).max(r)
            }));
        }
        Some(Mask { x: x0 as i32 - pad, y: y0 as i32 - (pad + ascent), w: x1 - x0, h: y1 - y0, cov })
    }
}

const MAX_FONT_BYTES: u64 = 128 << 20;

struct FontBytes {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

unsafe impl Send for FontBytes {}
unsafe impl Sync for FontBytes {}

impl std::ops::Deref for FontBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.view.Value.cast(), self.len) }
    }
}

impl Drop for FontBytes {
    fn drop(&mut self) {
        let _ = unsafe { UnmapViewOfFile(self.view) };
    }
}

fn read_font_file(path: &Path) -> Option<FontBytes> {
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || !(1..=MAX_FONT_BYTES).contains(&meta.len()) {
        return None;
    }
    let len = usize::try_from(meta.len()).ok()?;
    unsafe {
        let mapping = CreateFileMappingW(HANDLE(file.as_raw_handle()), None, PAGE_READONLY, 0, 0, None).ok()?;
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len);
        let _ = CloseHandle(mapping);
        (!view.Value.is_null()).then_some(FontBytes { view, len })
    }
}
