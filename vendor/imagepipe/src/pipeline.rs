use crate::ops::*;
use crate::opbasics::*;

#[derive(Debug, Clone, PartialEq)]
pub struct SRGBImage {
  pub width: usize,
  pub height: usize,
  pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PipelineOps {
  pub gofloat: gofloat::OpGoFloat,
  pub demosaic: demosaic::OpDemosaic,
  pub tolab: colorspaces::OpToLab,
  pub basecurve: curves::OpBaseCurve,
  pub fromlab: colorspaces::OpFromLab,
  pub gamma: gamma::OpGamma,
  pub transform: transform::OpTransform,
}

impl PipelineOps {
  fn new(img: &RawImage) -> Self {
    Self {
      gofloat: gofloat::OpGoFloat::new(&img),
      demosaic: demosaic::OpDemosaic::new(&img),
      tolab: colorspaces::OpToLab::new(&img),
      basecurve: curves::OpBaseCurve::new(&img),
      fromlab: colorspaces::OpFromLab::new(&img),
      gamma: gamma::OpGamma::new(&img),
      transform: transform::OpTransform::new(&img),
    }
  }
}

#[derive(Debug)]
pub struct Pipeline {
  pub image: RawImage,
  pub ops: PipelineOps,
}

impl Pipeline {
  pub fn new(image: RawImage) -> Pipeline {
    let ops = PipelineOps::new(&image);
    Pipeline { image, ops }
  }

  pub fn output_8bit(self) -> SRGBImage {
    let Pipeline { image, ops } = self;
    let buffer = ops.gofloat.run(&image);
    drop(image);
    let buffer = ops.demosaic.run(buffer);
    let buffer = ops.tolab.run(buffer);
    let buffer = ops.basecurve.run(buffer);
    let buffer = ops.fromlab.run(buffer);
    let buffer = ops.gamma.run(buffer);
    let buffer = ops.transform.run(buffer);

    let mut image = vec![0 as u8; buffer.width*buffer.height*3];
    for (o, i) in image.chunks_exact_mut(1).zip(buffer.data.iter()) {
      o[0] = output8bit(*i);
    }

    SRGBImage{
      width: buffer.width,
      height: buffer.height,
      data: image,
    }
  }
}
