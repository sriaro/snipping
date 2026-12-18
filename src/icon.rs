use tiny_skia::*;

const CANVAS: f32 = 1280.0;

fn fold(pix: &mut Pixmap, mut outline: PathBuilder, top: f32, step: f32, colors: &[[u32; 6]]) {
    outline.close();
    let path = outline.finish().expect("ribbon outline");
    let mut stops = Pixmap::new(6, colors.len() as u32).expect("gradient stops");
    for (pixel, &rgb) in stops.pixels_mut().iter_mut().zip(colors.iter().flatten()) {
        let [_, r, g, b] = rgb.to_be_bytes();
        *pixel = ColorU8::from_rgba(r, g, b, 255).premultiply();
    }
    let grid = Transform::from_row(200.0, 0.0, 0.0, step, -20.0, top - step / 2.0);
    let shader = Pattern::new(stops.as_ref(), SpreadMode::Pad, FilterQuality::Bicubic, 1.0, grid);
    let paint = Paint { shader, anti_alias: false, ..Default::default() };
    let scale = pix.width() as f32 / CANVAS;
    let transform = Transform::from_scale(scale, scale).pre_translate(20.0, -5.0);
    pix.fill_path(&path, &paint, FillRule::Winding, transform, None);
}

fn ribbon(pix: &mut Pixmap) {
    let mut back = PathBuilder::new();
    back.move_to(76.0, 590.0);
    back.cubic_to(76.0, 673.0, 113.0, 697.0, 128.0, 707.0);
    back.cubic_to(188.0, 748.0, 337.0, 777.0, 503.0, 789.0);
    back.line_to(930.0, 900.0);
    back.line_to(1159.0, 744.0);
    back.cubic_to(1159.0, 684.0, 1140.0, 618.0, 1084.0, 590.0);
    back.cubic_to(1010.0, 552.0, 824.0, 529.0, 661.0, 500.0);
    back.line_to(310.0, 385.0);
    fold(pix, back, 500.0, 75.0, &[
        [0x0078cb, 0x003fa8, 0x0048b2, 0x0065da, 0x009bff, 0x00a7ff],
        [0x009cde, 0x0055bb, 0x0056cd, 0x0076f8, 0x0087fc, 0x0095fc],
        [0x009edf, 0x006ed7, 0x006fee, 0x0072f0, 0x0064e3, 0x007cf9],
        [0x00c0ff, 0x0196fb, 0x0076f7, 0x0155d3, 0x004fc9, 0x0061de],
        [0x00c0ff, 0x019bff, 0x0066da, 0x0047bd, 0x0042b5, 0x0050cb],
    ]);

    let mut upper = PathBuilder::new();
    upper.move_to(76.0, 590.0);
    upper.cubic_to(76.0, 467.0, 170.0, 297.0, 580.0, 244.0);
    upper.cubic_to(824.0, 212.0, 970.0, 222.0, 1179.0, 109.0);
    upper.cubic_to(1134.0, 217.0, 1073.0, 434.0, 661.0, 500.0);
    upper.cubic_to(340.0, 551.0, 114.0, 600.0, 114.0, 681.0);
    upper.cubic_to(114.0, 694.0, 119.0, 701.0, 128.0, 707.0);
    upper.cubic_to(113.0, 697.0, 76.0, 673.0, 76.0, 590.0);
    fold(pix, upper, 140.0, 120.0, &[
        [0xf4ffff, 0xe6ffff, 0xc6fffc, 0x9ffaf5, 0x86f4ed, 0x84eeec],
        [0xe1ffff, 0xd4fffd, 0xa0f3f4, 0x79efe9, 0x79ece8, 0x8cd5fa],
        [0xe1ffff, 0xa9f1f6, 0x63e6ed, 0x72eeea, 0xa6eafa, 0x81caff],
        [0xcaf3ff, 0x93e9f9, 0xa3f5f3, 0xd5f9fe, 0xbeecff, 0x96d8fe],
        [0xc7f5ff, 0xc5f6ff, 0xd2fdff, 0xdbffff, 0xc6f2ff, 0xa5dbff],
    ]);

    let mut lower = PathBuilder::new();
    lower.move_to(1084.0, 590.0);
    lower.cubic_to(1140.0, 618.0, 1159.0, 684.0, 1159.0, 744.0);
    lower.cubic_to(1159.0, 975.0, 898.0, 1022.0, 580.0, 1060.0);
    lower.cubic_to(231.0, 1102.0, 190.0, 1122.0, 61.0, 1181.0);
    lower.cubic_to(79.0, 1086.0, 108.0, 871.0, 503.0, 789.0);
    lower.cubic_to(749.0, 738.0, 1105.5, 699.0, 1105.5, 615.0);
    lower.cubic_to(1105.5, 604.0, 1096.0, 596.0, 1084.0, 590.0);
    fold(pix, lower, 620.0, 100.0, &[
        [0xedffff, 0xe3ffff, 0xd1ffff, 0xa0faff, 0x8edfff, 0x76baff],
        [0xebffff, 0xd8ffff, 0xc2fffb, 0x81f2ff, 0x54c8fd, 0x3f9ffa],
        [0xeaffff, 0xc8fcfa, 0x8deff7, 0x3dd0fb, 0x26b4fc, 0x2995fc],
        [0xdcffff, 0xb0f8f5, 0x53def6, 0x21c2fb, 0x23b5fc, 0x38a2fc],
        [0xccfafb, 0x92f1f0, 0x64e3f7, 0x43d5fb, 0x3bc5fc, 0x41acff],
        [0xbaf6f7, 0xa0f7ef, 0x8af1f4, 0x5bdefa, 0x44c7fb, 0x46aaff],
    ]);
}

pub fn render(size: u32) -> Pixmap {
    let samples = if size <= 64 { 8 } else { 4 };
    let side = size.checked_mul(samples).expect("icon dimensions");
    let mut source = Pixmap::new(side, side).expect("icon canvas");
    ribbon(&mut source);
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

pub fn render_rgba(size: u32) -> Vec<u8> {
    let mut data = render(size).take();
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
