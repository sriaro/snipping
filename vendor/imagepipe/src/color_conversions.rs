lazy_static! {
  pub static ref SRGB_D65_33: [[f32;3];3] = [
    [0.4124564, 0.3575761, 0.1804375],
    [0.2126729, 0.7151522, 0.0721750],
    [0.0193339, 0.1191920, 0.9503041],
  ];
  pub static ref SRGB_D65_XYZ_WHITE: (f32,f32,f32) = (0.95047, 1.000, 1.08883);
  pub static ref XYZ_D65_33: [[f32;3];3] = inverse(*SRGB_D65_33);
  pub static ref SRGB_D65_43: [[f32;4];3] = [
    [SRGB_D65_33[0][0], SRGB_D65_33[0][1], SRGB_D65_33[0][2], 0.0],
    [SRGB_D65_33[1][0], SRGB_D65_33[1][1], SRGB_D65_33[1][2], 0.0],
    [SRGB_D65_33[2][0], SRGB_D65_33[2][1], SRGB_D65_33[2][2], 0.0],
  ];
}

fn inverse(inm: [[f32;3];3]) -> [[f32;3];3] {
  let invdet = 1.0 / (
    inm[0][0] * (inm[1][1] * inm[2][2] - inm[2][1] * inm[1][2]) -
    inm[0][1] * (inm[1][0] * inm[2][2] - inm[1][2] * inm[2][0]) +
    inm[0][2] * (inm[1][0] * inm[2][1] - inm[1][1] * inm[2][0])
  );

  let mut out = [[0.0; 3];3];
  out[0][0] =  (inm[1][1]*inm[2][2] - inm[2][1]*inm[1][2]) * invdet;
  out[0][1] = -(inm[0][1]*inm[2][2] - inm[0][2]*inm[2][1]) * invdet;
  out[0][2] =  (inm[0][1]*inm[1][2] - inm[0][2]*inm[1][1]) * invdet;
  out[1][0] = -(inm[1][0]*inm[2][2] - inm[1][2]*inm[2][0]) * invdet;
  out[1][1] =  (inm[0][0]*inm[2][2] - inm[0][2]*inm[2][0]) * invdet;
  out[1][2] = -(inm[0][0]*inm[1][2] - inm[1][0]*inm[0][2]) * invdet;
  out[2][0] =  (inm[1][0]*inm[2][1] - inm[2][0]*inm[1][1]) * invdet;
  out[2][1] = -(inm[0][0]*inm[2][1] - inm[2][0]*inm[0][1]) * invdet;
  out[2][2] =  (inm[0][0]*inm[1][1] - inm[1][0]*inm[0][1]) * invdet;

  out
}

#[inline(always)]
pub fn camera_to_lab(mul: [f32;4], cmatrix: [[f32;4];3], pixin: &[f32]) -> (f32, f32, f32) {
    let r = (pixin[0] * mul[0]).min(1.0);
    let g = (pixin[1] * mul[1]).min(1.0);
    let b = (pixin[2] * mul[2]).min(1.0);
    let e = (pixin[3] * mul[3]).min(1.0);

    let x = r * cmatrix[0][0] + g * cmatrix[0][1] + b * cmatrix[0][2] + e * cmatrix[0][3];
    let y = r * cmatrix[1][0] + g * cmatrix[1][1] + b * cmatrix[1][2] + e * cmatrix[1][3];
    let z = r * cmatrix[2][0] + g * cmatrix[2][1] + b * cmatrix[2][2] + e * cmatrix[2][3];

    xyz_to_lab(x,y,z)
}

#[inline(always)]
pub fn lab_to_rgb(rgbmatrix: [[f32;3];3], pixin: &[f32]) -> (f32, f32, f32) {
    let (x,y,z) = lab_to_xyz(pixin[0], pixin[1], pixin[2]);

    let r = x * rgbmatrix[0][0] + y * rgbmatrix[0][1] + z * rgbmatrix[0][2];
    let g = x * rgbmatrix[1][0] + y * rgbmatrix[1][1] + z * rgbmatrix[1][2];
    let b = x * rgbmatrix[2][0] + y * rgbmatrix[2][1] + z * rgbmatrix[2][2];
    (r, g, b)
}

struct TransformLookup {
  max: f32,
  table: Vec<f32>,
  transform: Box<dyn Fn(f32) -> f32+Sync>,
}

impl TransformLookup {
  fn new<F>(maxbits: usize, transform: F) -> Self
    where F : Fn(f32) -> f32+Sync+'static {
    let max = (1 << maxbits) - 1;
    let mut table: Vec<f32> = Vec::with_capacity(max+2);
    for i in 0..=(max+1) {
      let v = (i as f32) / (max as f32);
      table.push(transform(v));
    }
    Self {
      max: max as f32,
      table,
      transform: Box::new(transform),
    }
  }

  fn lookup(&self, val: f32) -> f32 {
    if val < 0.0 || val > 1.0 {
      (self.transform)(val)
    } else {
      let pos = val * self.max as f32;
      let key = pos as usize;
      let base = pos.trunc();
      let a = pos - base;
      let v1 = self.table[key];
      let v2 = self.table[key+1];
      v1 + a * (v2 - v1)
    }
  }
}

lazy_static! {
  static ref XYZ_LAB_TRANSFORM: TransformLookup = TransformLookup::new(13, |v: f32| {
    let e = 216.0 / 24389.0;
    let k = 24389.0 / 27.0;
    if v > e {v.cbrt()} else {(k*v + 16.0) / 116.0}
  });

  static ref SRGB_GAMMA_TRANSFORM: TransformLookup = TransformLookup::new(13, |v: f32| {
    if v < 0.0031308 {
      v * 12.92
    } else {
      1.055 * v.powf(1.0 / 2.4) - 0.055
    }
  });
}

#[inline(always)]
pub fn apply_srgb_gamma(v: f32) -> f32 {
  SRGB_GAMMA_TRANSFORM.lookup(v)
}

#[inline(always)]
pub fn xyz_to_lab(x: f32, y: f32, z: f32) -> (f32,f32,f32) {
  let (xw, yw, zw) = *SRGB_D65_XYZ_WHITE;
  let (xr, yr, zr) = (x/xw, y/yw, z/zw);

  let fx = XYZ_LAB_TRANSFORM.lookup(xr);
  let fy = XYZ_LAB_TRANSFORM.lookup(yr);
  let fz = XYZ_LAB_TRANSFORM.lookup(zr);

  let l = 116.0 * fy - 16.0;
  let a = 500.0 * (fx - fy);
  let b = 200.0 * (fy - fz);

  (l/100.0,(a+127.0)/255.0,(b+127.0)/255.0)
}

#[inline(always)]
pub fn lab_to_xyz(l: f32, a: f32, b: f32) -> (f32,f32,f32) {
  let cl = l * 100.0;
  let ca = (a * 255.0) - 127.0;
  let cb = (b * 255.0) - 127.0;

  let fy = (cl + 16.0) / 116.0;
  let fx = ca / 500.0 + fy;
  let fz = fy - (cb / 200.0);

  let e = 216.0 / 24389.0;
  let k = 24389.0 / 27.0;
  let fx3 = fx * fx * fx;
  let xr = if fx3 > e {fx3} else {(116.0 * fx - 16.0)/k};
  let yr = if cl > k*e {fy*fy*fy} else {cl / k};
  let fz3 = fz * fz * fz;
  let zr = if fz3 > e {fz3} else {(116.0 * fz - 16.0)/k};

  let (xw, yw, zw) = *SRGB_D65_XYZ_WHITE;
  (xr*xw, yr*yw, zr*zw)
}

#[inline(always)]
pub fn output8bit(v: f32) -> u8 {
  (v * 256.0).max(0.0).min(255.0) as u8
}
