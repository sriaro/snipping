use crate::opbasics::*;

#[derive(Copy, Clone, Debug)]
pub struct OpGamma {
}

impl OpGamma {
  pub fn new(_img: &RawImage) -> OpGamma {
    OpGamma{}
  }

  pub fn run(&self, mut buf: OpBuffer) -> OpBuffer {
    buf.mutate_lines(&(|line: &mut [f32], _| {
      for pix in line.chunks_exact_mut(1) {
        pix[0] = apply_srgb_gamma(pix[0].max(0.0).min(1.0));
      }
    }));
    buf
  }
}
