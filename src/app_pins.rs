use crate::convert::{self, Kind};
use crate::menu::{self, Entry};
use crate::pin::{Pin, PinCmd, size_ok, valid_image};
use crate::{App, DropEvent, MenuAction, UserEvent, beep, config, dialogs, hwnd_of};
use std::ffi::c_void;
use tray_icon::menu::MenuId;
use windows::Win32::Foundation::*;
use windows::Win32::System::{DataExchange::*, Memory::*};
use windows::core::w;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, NamedKey};
use winit::platform::windows::WindowExtWindows;
use winit::raw_window_handle::RawWindowHandle;
use winit::window::{Window, WindowId};

const CF_DIBV5: u32 = 17;
const MAX_CLIPBOARD_BYTES: usize = 4 * 64 * 1024 * 1024 + 4096;

fn open_clipboard(owner: Option<HWND>, tries: u32, wait_ms: u64) -> bool {
    (0..tries).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(wait_ms));
        }
        unsafe { OpenClipboard(owner) }.is_ok()
    })
}

struct Global(HGLOBAL);

impl Global {
    fn holding(bytes: &[u8]) -> Option<Self> {
        unsafe {
            let mem = Self(GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?);
            let at = GlobalLock(mem.0) as *mut u8;
            if at.is_null() {
                return None;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len());
            let _ = GlobalUnlock(mem.0);
            Some(mem)
        }
    }

    fn hand_over(self, format: u32) -> bool {
        let mem = std::mem::ManuallyDrop::new(self);
        if unsafe { SetClipboardData(format, Some(HANDLE(mem.0.0))) }.is_ok() {
            return true;
        }
        drop(std::mem::ManuallyDrop::into_inner(mem));
        false
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}

fn flip_bgra_rgba(src: &[u8], dst: &mut [u8], w: usize, h: usize, bottom_up: bool) {
    let row = w * 4;
    for (y, line) in src.chunks_exact(row).take(h).enumerate() {
        let dy = if bottom_up { h - 1 - y } else { y };
        for (to, from) in dst[dy * row..][..row].as_chunks_mut::<4>().0.iter_mut().zip(line.as_chunks::<4>().0) {
            *to = [from[2], from[1], from[0], from[3]];
        }
    }
}

pub(crate) fn put_picture_on_clipboard(window: Option<&Window>, w: u32, h: u32, rgba: &[u8]) -> Result<(), &'static str> {
    use image::{ExtendedColorType, ImageEncoder, codecs::png::{CompressionType, FilterType, PngEncoder}};
    if !valid_image(rgba, w, h) {
        return Err("the picture is not usable");
    }
    let raw = window.and_then(|w| unsafe { w.window_handle_any_thread() }.ok());
    let Some(RawWindowHandle::Win32(owner)) = raw.map(|h| h.as_raw()) else {
        return Err("the clipboard owner window is unavailable");
    };
    let owner = HWND(owner.hwnd.get() as *mut c_void);
    const HEADER: usize = 124;
    let row = w as usize * 4;
    let dib = convert::pixel_buffer(HEADER + row * h as usize, 0u8)
        .ok()
        .and_then(|mut dib| {
            for (at, value) in [(0, HEADER as u32), (4, w), (8, h), (20, (row * h as usize) as u32), (40, 0x00ff_0000), (44, 0x0000_ff00), (48, 0x0000_00ff), (52, 0xff00_0000), (56, 0x7352_4742), (108, 4)] {
                dib[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
            }
            dib[12..16].copy_from_slice(&[1, 0, 32, 0]);
            flip_bgra_rgba(rgba, &mut dib[HEADER..], w as usize, h as usize, true);
            Global::holding(&dib)
        })
        .ok_or("not enough memory for the picture")?;
    let mut png_bytes = Vec::new();
    let png = PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Fast, FilterType::Sub)
        .write_image(rgba, w, h, ExtendedColorType::Rgba8)
        .ok()
        .and_then(|()| Global::holding(&png_bytes));
    let png_format = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    if !open_clipboard(Some(owner), 10, 20) {
        return Err("the clipboard is in use by another program");
    }
    let placed = unsafe { EmptyClipboard() }.is_ok() && dib.hand_over(CF_DIBV5);
    if placed && png_format != 0 && let Some(png) = png {
        png.hand_over(png_format);
    }
    if placed {
        let format = unsafe { RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")) };
        if format != 0 && let Some(flag) = Global::holding(&0u32.to_le_bytes()) {
            flag.hand_over(format);
        }
    }
    unsafe {
        let _ = CloseClipboard();
    }
    if placed { Ok(()) } else { Err("the clipboard did not take the picture") }
}

pub(crate) fn clipboard_image() -> Option<(Vec<u8>, u32, u32)> {
    let (is_png, data) = unsafe {
        if !open_clipboard(None, 6, 5) {
            return None;
        }
        let png = RegisterClipboardFormatW(w!("PNG"));
        let found = if png != 0 && IsClipboardFormatAvailable(png).is_ok() { Some((true, png)) } else { IsClipboardFormatAvailable(CF_DIBV5).is_ok().then_some((false, CF_DIBV5)) };
        let bytes = found.and_then(|(is_png, format)| {
            let mem = HGLOBAL(GetClipboardData(format).ok()?.0);
            let len = GlobalSize(mem);
            let data = GlobalLock(mem) as *const u8;
            if data.is_null() {
                return None;
            }
            let bytes = (len > 0 && len <= MAX_CLIPBOARD_BYTES)
                .then(|| convert::pixel_capacity(len).ok())
                .flatten()
                .map(|mut bytes| {
                    bytes.extend_from_slice(std::slice::from_raw_parts(data, len));
                    bytes
                });
            let _ = GlobalUnlock(mem);
            bytes.map(|b| (is_png, b))
        });
        let _ = CloseClipboard();
        bytes
    }?;
    let (rgba, w, h) = (|| {
        if !is_png {
            const HEADER: usize = 124;
            if data.len() >= HEADER {
                let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
                let standard = matches!([word(40), word(44), word(48)], [0, 0, 0] | [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]);
                if word(0) == HEADER as u32 && data[14..16] == [32, 0] && matches!(word(16), 0 | 3) && word(32) == 0 && word(52) == 0xff00_0000 && standard {
                    let (w, height) = (word(4) as i32, word(8) as i32);
                    let (w, h) = (u32::try_from(w).ok()?, height.unsigned_abs());
                    if size_ok(w, h)
                        && let Some(byte_len) = (w as usize).checked_mul(4).and_then(|r| r.checked_mul(h as usize))
                        && let Some(pixels) = data[HEADER..].get(..byte_len)
                        && let Ok(mut rgba) = convert::pixel_buffer(pixels.len(), 0u8)
                    {
                        flip_bgra_rgba(pixels, &mut rgba, w as usize, h as usize, height >= 0);
                        return Some((rgba, w, h));
                    }
                }
            }
        }
        let (rgba, w, h) = convert::decode_clipboard(is_png, &data).ok()?;
        size_ok(w, h).then_some((rgba, w, h))
    })()?;
    valid_image(&rgba, w, h).then_some((rgba, w, h))
}

impl App {
    pub(crate) fn flush_pins(&mut self, el: &ActiveEventLoop) {
        for p in std::mem::take(&mut self.pending_pins) {
            match Pin::new(el, p) {
                Ok(mut pin) => {
                    if self.pins_click_through {
                        pin.set_click_through(true);
                    }
                    self.pins.push(pin);
                }
                Err(_) => beep(),
            }
        }
    }

    pub(crate) fn toggle_pins_visible(&mut self) {
        let any_visible = self.pins.iter().any(|p| !p.hidden);
        for p in &mut self.pins {
            p.set_hidden(any_visible);
        }
    }

    fn end_pin(&mut self, index: usize, destroy: bool) {
        if destroy {
            self.pins.remove(index);
        } else {
            self.pins[index].set_hidden(true);
        }
        crate::mem::trim();
    }

    fn pin_context_menu(&mut self, index: usize) {
        let pin = &self.pins[index];
        let (win, (iw, ih, _), shadow, on_top) = (pin.id(), pin.image(), pin.shadow, pin.on_top);
        let Some(text) = self.text.clone() else {
            return;
        };
        let scale = pin.window.scale_factor() as f32;
        let at = menu::cursor();
        self.menu_actions.retain(|_, a| !matches!(a, MenuAction::Pin(..)));
        let actions = &mut self.menu_actions;
        let mut e = |label: &str, cmd: PinCmd| {
            let id = format!("pin{}", actions.len());
            actions.insert(MenuId::new(&id), MenuAction::Pin(win, cmd));
            Entry::item(id, label)
        };

        let zoom = [25, 50, 75, 100, 150, 200, 300].map(|p| e(&format!("{p}%"), PinCmd::Zoom(p))).to_vec();
        let opacity = [100, 80, 60, 40].map(|p| e(&format!("{p}%"), PinCmd::Opacity(p))).to_vec();
        let processing = [("Grayscale", PinCmd::Gray), ("Invert colors", PinCmd::Invert), ("Flip horizontally", PinCmd::FlipH), ("Flip vertically", PinCmd::FlipV), ("Rotate clockwise", PinCmd::RotateCw), ("Rotate counter-clockwise", PinCmd::RotateCcw)]
            .map(|(l, c)| e(l, c))
            .to_vec();
        let entries = vec![
            e("Copy image", PinCmd::Copy),
            e("Save image as\u{2026}", PinCmd::SaveAs),
            Entry::Sep,
            e("Shadow", PinCmd::Shadow).checked(shadow),
            e("Always on top", PinCmd::OnTop).checked(on_top),
            Entry::Sep,
            Entry::sub("Zoom", zoom),
            Entry::sub("Opacity", opacity),
            Entry::sub("Image processing", processing),
            e("Convert\u{2026}", PinCmd::Convert),
            Entry::Sep,
            e("Paste", PinCmd::Paste),
            e("Replace by file\u{2026}", PinCmd::ReplaceFile),
            Entry::Sep,
            e("Close", PinCmd::Close),
            e("Destroy", PinCmd::Destroy),
            Entry::Sep,
            Entry::sub(format!("{iw} × {ih}"), vec![e("Reset to 100%", PinCmd::Zoom(100))]),
        ];
        let proxy = self.proxy.clone();
        menu::show((at.x, at.y), entries, scale, self.config.theme.is_dark(), text, move |id| {
            let _ = proxy.send_event(crate::UserEvent::Menu(MenuId::new(id)));
        });
    }

    pub(crate) fn pin_command(&mut self, window: WindowId, cmd: PinCmd) {
        let Some(i) = self.pins.iter().position(|p| p.id() == window) else {
            return;
        };
        match cmd {
            PinCmd::Copy => self.copy_pin(i),
            PinCmd::SaveAs => {
                let stem = config::expand_name(&self.config.file_name, &config::now_stamp());
                let owner = hwnd_of(&self.pins[i].window).map(|h| h.0 as isize);
                let (w, h, px) = self.pins[i].image();
                let Ok(px) = convert::copied_pixels(px) else {
                    return beep();
                };
                let dialog = dialogs::new_token();
                let proxy = self.proxy.clone();
                let started = std::thread::Builder::new().name("save-pin".into()).spawn(move || {
                    let _done = DropEvent(proxy, move || UserEvent::PinSaveFinished(dialog));
                    const TYPES: [(Kind, &str); 4] = [(Kind::Png, "PNG (lossless)"), (Kind::Jpeg, "JPEG (high quality)"), (Kind::Webp, "WebP (lossless)"), (Kind::Ico, "Icon (up to 256 px)")];
                    let owner = owner.map(|v| HWND(v as *mut c_void));
                    let listed = TYPES.map(|(k, label)| (label, k.ext()));
                    let (mut path, picked, overwrite) = match dialogs::save_formats_token(dialog, owner, &stem, &listed) {
                        Ok(Some(choice)) => choice,
                        Ok(None) => return,
                        Err(e) => {
                            drop(px);
                            beep();
                            return convert::message_box(&format!("Snipping couldn't open the Save dialog.\n\n{e}\n\nThe image was not saved."));
                        }
                    };
                    let kind = path.extension().and_then(|e| e.to_str()).and_then(Kind::from_extension).unwrap_or(TYPES[picked].0);
                    let changed = crate::append_missing_extension(&mut path, kind.ext());
                    let wanted = crate::short_path(&path.display().to_string(), 64);
                    let target = crate::SaveTarget::File { path, overwrite: overwrite && !changed };
                    let mut params = convert::Params { lossless: kind == Kind::Webp, animation: kind == Kind::Gif, png_level: convert::PngLevel::Default, ..convert::Params::new(kind) };
                    if kind == Kind::Jpeg {
                        params.quality = 92;
                    }
                    crate::par::lower_priority();
                    let saved = convert::encode(&params, w, h, &px).and_then(|bytes| target.write(kind.ext(), &bytes).map_err(Into::into));
                    drop(px);
                    if let Err(e) = saved {
                        beep();
                        convert::message_box(&format!("Snipping couldn't save the image to {wanted}.\n\n{e:#}\n\nThe image was not saved."));
                    }
                });
                if started.is_ok() {
                    self.pin_saves.push(dialog);
                } else {
                    beep();
                }
            }
            PinCmd::Convert => {}
            PinCmd::Shadow => { let v = !self.pins[i].shadow; self.pins[i].set_shadow(v); }
            PinCmd::OnTop => { let v = !self.pins[i].on_top; self.pins[i].set_on_top(v); }
            PinCmd::Zoom(p) => self.pins[i].set_zoom_percent(p),
            PinCmd::Opacity(p) => self.pins[i].set_opacity(p),
            PinCmd::Gray => self.pins[i].gray(),
            PinCmd::Invert => self.pins[i].invert(),
            PinCmd::FlipH => self.pins[i].flip_h(),
            PinCmd::FlipV => self.pins[i].flip_v(),
            PinCmd::RotateCw => self.pins[i].rotate(true),
            PinCmd::RotateCcw => self.pins[i].rotate(false),
            PinCmd::Paste => self.replace_pin_in_background(i, |_| clipboard_image().map(Some).ok_or_else(|| "paste into pin: no usable image on the clipboard".to_string())),
            PinCmd::ReplaceFile => self.replace_pin_in_background(i, |owner| match dialogs::open_image(owner) {
                Ok(Some(path)) => convert::decode_srgb(&path).map(Some).map_err(|e| format!("open {}: {e:#}", path.display())),
                Ok(None) => Ok(None),
                Err(e) => Err(format!("open image dialog: {e:#}")),
            }),
            PinCmd::Close => self.end_pin(i, false),
            PinCmd::Destroy => self.end_pin(i, true),
        }
    }

    fn copy_pin(&self, index: usize) {
        let (w, h, px) = self.pins[index].image();
        let Ok(px) = convert::copied_pixels(px) else {
            return beep();
        };
        let owner = self.pins[index].window.clone();
        std::thread::spawn(move || {
            if put_picture_on_clipboard(Some(&owner), w, h, &px).is_err() {
                beep();
            }
        });
    }

    fn replace_pin_in_background(&mut self, index: usize, pick: impl FnOnce(Option<HWND>) -> Result<Option<(Vec<u8>, u32, u32)>, String> + Send + 'static) {
        let pin = &mut self.pins[index];
        if std::mem::replace(&mut pin.replacing, true) {
            return;
        }
        let (win, owner) = (pin.id(), hwnd_of(&pin.window).map(|h| h.0 as isize));
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let owner = owner.map(|v| HWND(v as *mut c_void));
            let _ = proxy.send_event(crate::UserEvent::PinFile(win, pick(owner)));
        });
    }

    pub(crate) fn pin_event(&mut self, index: usize, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => self.end_pin(index, false),
            WindowEvent::RedrawRequested => self.pins[index].draw(),
            WindowEvent::Resized(_) => self.pins[index].resized(),
            WindowEvent::ScaleFactorChanged { mut inner_size_writer, .. } => {
                let (w, h) = self.pins[index].zoomed_size();
                let _ = inner_size_writer.request_inner_size(PhysicalSize::new(w, h));
            }
            WindowEvent::CursorMoved { position, .. } => {
                let pin = &mut self.pins[index];
                pin.cursor = (position.x as f32, position.y as f32);
                if pin.grabbing() {
                    pin.drag_resize();
                } else {
                    pin.update_cursor();
                }
            }
            WindowEvent::CursorEntered { .. } => self.pins[index].hovered = true,
            WindowEvent::CursorLeft { .. } => self.pins[index].hovered = false,
            WindowEvent::MouseWheel { delta, .. } => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
                self.pins[index].zoom_by(steps);
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                let pin = &mut self.pins[index];
                match pin.edge_at(pin.cursor) {
                    Some(dir) => pin.begin_grab(dir),
                    None => {
                        let _ = pin.window.drag_window();
                        self.revive_frames();
                    }
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                self.pins[index].end_grab();
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Right, .. } => self.pin_context_menu(index),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => match &event.logical_key {
                Key::Named(NamedKey::Escape) if self.pins[index].hovered => self.end_pin(index, false),
                Key::Named(NamedKey::Delete) if self.pins[index].hovered => self.end_pin(index, true),
                Key::Character(c) if self.mods.control_key() && c.eq_ignore_ascii_case("c") => self.copy_pin(index),
                _ => {}
            },
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            _ => {}
        }
    }
}
