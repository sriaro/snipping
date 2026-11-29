use crate::opbasics::*;

#[derive(Copy, Clone, Debug)]
pub struct OpToLab {
  pub cam_to_xyz_normalized: [[f32;4];3],
  pub xyz_to_cam: [[f32;3];4],
  pub wb_coeffs: [f32;4],
}

fn normalize_wbs(vals: [f32;4]) -> [f32;4] {
  let unity: f32 = vals[1];

  macro_rules! norm {
    ($val:expr) => {
      if !$val.is_normal() {
        1.0
      } else {
        $val / unity
      }
    };
  }

  [norm!(vals[0]), norm!(vals[1]), norm!(vals[2]), norm!(vals[3])]
}

impl OpToLab {
  pub fn new(img: &RawImage) -> OpToLab {
    let coeffs = if !img.wb_coeffs[0].is_normal() ||
                    !img.wb_coeffs[1].is_normal() ||
                    !img.wb_coeffs[2].is_normal() {
      normalize_wbs(img.neutralwb())
    } else {
      normalize_wbs(img.wb_coeffs)
    };

    OpToLab{
      cam_to_xyz_normalized: img.cam_to_xyz_normalized(),
      xyz_to_cam: img.xyz_to_cam,
      wb_coeffs: coeffs,
    }
  }

  pub fn run(&self, buf: OpBuffer) -> OpBuffer {
    let cmatrix = if buf.monochrome {
      *SRGB_D65_43
    } else {
      self.cam_to_xyz_normalized
    };

    let mul = if buf.monochrome {
      [1.0, 1.0, 1.0, 1.0]
    } else {
      normalize_wbs(self.wb_coeffs)
    };

    buf.process_into_new(3, &(|outb: &mut [f32], inb: &[f32]| {
      for (pixin, pixout) in inb.chunks_exact(4).zip(outb.chunks_exact_mut(3)) {
        let (l,a,b) = camera_to_lab(mul, cmatrix, pixin);

        pixout[0] = l;
        pixout[1] = a;
        pixout[2] = b;
      }
    }))
  }
}

#[derive(Copy, Clone, Debug)]
pub struct OpFromLab {
}

impl OpFromLab {
  pub fn new(_img: &RawImage) -> OpFromLab {
    OpFromLab{}
  }

  pub fn run(&self, mut buf: OpBuffer) -> OpBuffer {
    buf.mutate_lines(&(|line: &mut [f32], _| {
      for pix in line.chunks_exact_mut(3) {
        let (r,g,b) = lab_to_rgb(*XYZ_D65_33, pix);

        pix[0] = r;
        pix[1] = g;
        pix[2] = b;
      }
    }));
    buf
  }
}
