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
        let src = self.bgra().as_chunks::<4>().0;
        let mut out = Vec::with_capacity(cw * ch);
        for y in y0..y1 {
            let start = y as usize * self.w as usize + x0 as usize;
            out.extend(src[start..start + cw].iter().map(|&[b, g, r, _]| [r, g, b, 255]));
        }
        (cw as u32, ch as u32, out.into_flattened())
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
        }
    }
}

const SHOT_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

pub(crate) fn virtual_screen() -> (i32, i32, i32, i32) {
    let m = |k| unsafe { GetSystemMetrics(k) };
    (m(SM_XVIRTUALSCREEN), m(SM_YVIRTUALSCREEN), m(SM_CXVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN))
}

pub(crate) fn copy_bitmap(dst: HDC, src: HDC, [x, y, w, h]: [i32; 4]) -> Result<()> {
    unsafe {
        BitBlt(dst, 0, 0, w, h, Some(src), x, y, SRCCOPY | CAPTUREBLT).context("BitBlt failed")?;
        if !GdiFlush().as_bool() {
            bail!("couldn't finish copying the bitmap");
        }
    }
    Ok(())
}

pub fn capture_virtual_screen(privacy: &crate::privacy::Settings, overlay: Option<HWND>, nested: bool) -> Result<Frame> {
    unsafe {
        let (x, y, w, h) = virtual_screen();
        if w <= 0 || h <= 0 {
            bail!("virtual screen has no area");
        }

        let dc = crate::menu::ScreenDc::new().map_err(anyhow::Error::msg)?;
        let (bitmap, bits) = crate::menu::make_dib(dc.mem, w, h).context("CreateDIBSection failed")?;
        let frame = Frame { x, y, w: w as u32, h: h as u32, bitmap, bits: bits as *const u8 };
        let old = SelectObject(dc.mem, HGDIOBJ(bitmap.0));
        if old.is_invalid() {
            bail!("couldn't select the capture bitmap");
        }
        let area = [x, y, w, h];
        let mut copy = Ok(());
        let mut blit = || {
            copy = copy_bitmap(dc.mem, dc.screen, area);
            copy.is_ok()
        };
        let copied = match crate::privacy::Scanner::new(privacy) {
            Some(mut scan) => match crate::wgc::shot(privacy, area, overlay.filter(|_| !nested), SHOT_WAIT) {
                Some(img) => {
                    std::slice::from_raw_parts_mut(bits as *mut u8, img.len()).copy_from_slice(&img);
                    true
                }
                None => scan.run(dc.mem, area, overlay, blit).is_some(),
            },
            None => blit(),
        };
        SelectObject(dc.mem, old);
        copy?;
        if !copied {
            bail!("couldn't finish drawing the captured frame");
        }
        Ok(frame)
    }
}
