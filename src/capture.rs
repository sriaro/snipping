use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Frame {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    bitmap: HBITMAP,
    bits: *const u8,
}

impl Frame {
    pub fn bgra(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.w as usize * self.h as usize * 4) }
    }

    pub fn crop_rgba(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> (u32, u32, Vec<u8>) {
        let (x1, y1) = (x1.min(self.w), y1.min(self.h));
        let (x0, y0) = (x0.min(x1), y0.min(y1));
        let (cw, ch) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let src = self.bgra();
        let mut out = vec![255u8; cw * ch * 4];
        for row in 0..ch {
            let s = ((y0 as usize + row) * self.w as usize + x0 as usize) * 4;
            let line = &src[s..s + cw * 4];
            let dst = &mut out[row * cw * 4..(row + 1) * cw * 4];
            for (d, p) in dst.as_chunks_mut::<4>().0.iter_mut().zip(line.as_chunks::<4>().0) {
                d[0] = p[2];
                d[1] = p[1];
                d[2] = p[0];
            }
        }
        (cw as u32, ch as u32, out)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
        }
    }
}

pub(crate) fn virtual_screen() -> (i32, i32, i32, i32) {
    let m = |k| unsafe { GetSystemMetrics(k) };
    (m(SM_XVIRTUALSCREEN), m(SM_YVIRTUALSCREEN), m(SM_CXVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN))
}

pub fn capture_virtual_screen(privacy: &crate::privacy::Settings, skip: Option<HWND>) -> Result<Frame> {
    unsafe {
        let (x, y, w, h) = virtual_screen();
        if w <= 0 || h <= 0 {
            bail!("virtual screen has no area");
        }

        let dc = crate::menu::ScreenDc::new().map_err(anyhow::Error::msg)?;
        let (bitmap, bits) = crate::menu::make_dib(dc.mem, w, h).context("CreateDIBSection failed")?;
        let old = SelectObject(dc.mem, HGDIOBJ(bitmap.0));
        let mut blt = Ok(());
        let mut blit = || {
            blt = BitBlt(dc.mem, 0, 0, w, h, Some(dc.screen), x, y, SRCCOPY | CAPTUREBLT);
            blt.is_ok()
        };
        match crate::privacy::Scanner::new(privacy) {
            Some(mut scan) => {
                scan.run(dc.mem, [x, y, w, h], skip, blit);
            }
            None => {
                blit();
            }
        }
        let _ = GdiFlush();
        SelectObject(dc.mem, old);
        if let Err(e) = blt {
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            bail!("BitBlt: {e}");
        }
        Ok(Frame { x, y, w: w as u32, h: h as u32, bitmap, bits: bits as *const u8 })
    }
}
