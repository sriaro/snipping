use crate::config::{self, Action, Config};
use crate::convert::Kind;
use crate::settings::{self, CommonEv, Hit, PanelBase, SettingsWindow, View};
use crate::theme::ThemeMode;
use crate::{App, UserEvent, beep, dialogs, hwnd_of, menu, recfmt, shell_menu, shell_pkg};
use anyhow::{Result, anyhow};
use global_hotkey::hotkey::HotKey;
use std::{array::from_fn, fmt::Write, mem::take, ops::DerefMut, path::PathBuf, str::FromStr};
use unicode_segmentation::UnicodeSegmentation;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
use winit::window::WindowId;

pub(crate) fn reveal_panel(p: &PanelBase) {
    settings::cloak(&p.window, true);
    p.show();
}

pub(crate) fn finish_close_panel<T: DerefMut<Target = PanelBase>>(slot: &mut Option<T>) {
    if let Some(p) = slot.as_mut() {
        p.close_animated();
    }
    *slot = None;
    crate::mem::trim();
}

fn hotkey_taken(spec: &str, action: Action) -> String {
    format!("{} ({}) is used by another program", config::pretty_hotkey(spec), action.title())
}

impl App {
    pub(crate) fn register_hotkeys(&mut self) -> Vec<String> {
        let mut failed = Vec::new();
        for action in Action::ALL {
            let spec = self.config.hotkeys[action.index()].clone();
            if spec.is_empty() {
                continue;
            }
            if self.register_one(action, &spec).is_err() {
                failed.push(hotkey_taken(&spec, action));
            }
        }
        failed
    }

    pub(crate) fn sync_nested_hotkey(&mut self) -> Result<()> {
        let action = Action::SnipNested;
        let spec = self.config.hotkeys[action.index()].clone();
        if self.config.nested_capture && !spec.is_empty() {
            if self.hotkeys[action.index()].is_none() && self.register_one(action, &spec).is_err() {
                return Err(anyhow!("{} is used by another program", config::pretty_hotkey(&spec)));
            }
        } else {
            self.unregister_one(action);
        }
        Ok(())
    }

    fn register_one(&mut self, action: Action, spec: &str) -> Result<()> {
        if action == Action::SnipNested && !self.config.nested_capture {
            return Ok(());
        }
        self.register_key(action, HotKey::from_str(spec).map_err(|_| anyhow!("That key can't be used"))?)
    }

    fn register_key(&mut self, action: Action, key: HotKey) -> Result<()> {
        let mgr = self.hotkey_mgr.as_ref().ok_or_else(|| anyhow!("Hotkeys are unavailable"))?;
        mgr.register(key).map_err(|_| anyhow!("Another program already uses that shortcut"))?;
        self.hotkeys[action.index()] = Some(key);
        Ok(())
    }

    pub(crate) fn unregister_one(&mut self, action: Action) -> Option<HotKey> {
        let hk = self.hotkeys[action.index()].take()?;
        if let Some(m) = &self.hotkey_mgr {
            let _ = m.unregister(hk);
        }
        Some(hk)
    }

    pub(crate) fn set_hotkey(&mut self, action: Action, spec: Option<&str>) -> Result<()> {
        let i = action.index();
        let Some(spec) = spec.filter(|s| !s.is_empty()) else {
            self.unregister_one(action);
            self.config.hotkeys[i].clear();
            return Ok(());
        };
        config::validate_hotkey(spec).map_err(|m| anyhow!(m))?;
        if let Some(other) = Action::ALL.iter().find(|a| **a != action && config::same_hotkey(&self.config.hotkeys[a.index()], spec)) {
            return Err(anyhow!("Already used by \"{}\"", other.title()));
        }
        let old = self.unregister_one(action);
        if let Err(e) = self.register_one(action, spec) {
            if let Some(key) = old && self.register_key(action, key).is_err() {
                return Err(anyhow!("{e}. {}", hotkey_taken(&self.config.hotkeys[i], action)));
            }
            return Err(e);
        }
        self.config.hotkeys[i] = spec.to_string();
        Ok(())
    }

    fn resume_hotkeys(&mut self, except: Option<Action>) -> Vec<String> {
        let mut failed = Vec::new();
        for (action, hk) in take(&mut self.suspended) {
            if self.register_key(action, hk).is_err() && except != Some(action) {
                failed.push(hotkey_taken(&self.config.hotkeys[action.index()], action));
            }
        }
        failed
    }

    pub(crate) fn warn_list(&mut self, lost: &[String]) {
        if !lost.is_empty() {
            self.settings_msg(Some(&lost.join(". ")), true);
        }
    }

    fn clear_tool_prefs(&mut self) {
        self.config.colors.iter_mut().chain(&mut self.config.options).for_each(String::clear);
    }

    pub(crate) fn open_panel<T: DerefMut<Target = PanelBase>>(&mut self, slot: fn(&mut Self) -> &mut Option<T>, panel: T, draw: fn(&mut Self)) {
        *slot(self) = Some(panel);
        draw(self);
        if let Some(p) = slot(self).as_ref() {
            reveal_panel(p);
        }
        draw(self);
        if let Some(p) = slot(self).as_mut() {
            p.begin_opening();
            p.window.focus_window();
        }
    }

    pub(crate) fn open_settings(&mut self, el: &ActiveEventLoop, tab: usize) {
        if self.session.is_some() {
            self.end_capture();
        }
        if let Some(s) = &self.settings {
            s.window.focus_window();
            return;
        }
        self.autostart = config::autostart_enabled();
        settings::refresh_motion();
        if let Ok(s) = SettingsWindow::new(el, self.config.theme.is_dark(), tab) {
            self.open_panel(|a| &mut a.settings, s, Self::draw_settings);
            if self.config.save_dir_reset {
                self.settings_msg(Some("The old temporary save folder was reset. Existing files stayed in place."), false);
                self.config.save_dir_reset = false;
            }
        }
    }

    pub(crate) fn revive_frames(&mut self) {
        if let Some(s) = self.settings.as_mut() {
            s.frame_revive();
        }
        if let Some(c) = self.convert.as_mut() {
            c.frame_revive();
        }
    }

    fn draw_settings(&mut self) {
        let cfg = &self.config;
        let template = self.settings.as_ref().filter(|s| s.editing_name).map_or_else(|| cfg.file_name.clone(), |s| s.draft.clone());
        let preview = format!("{}.{}", config::expand_name(&template, &config::now_stamp()), cfg.format.ext());
        let fmt_desc = match cfg.format {
            Kind::Png => "Lossless and universal",
            Kind::Jpeg => "Small files, no transparency",
            _ => "Small files, keeps transparency",
        };
        let comp_desc = match (cfg.format, cfg.effective_compression()) {
            (Kind::Png, _) => "PNG is always lossless",
            (_, config::LOSSLESS) => "Not used while lossless",
            _ => ["Smallest files", "Best quality for the size", "Sharper, larger files", "Closest to the original"][config::quality_step(cfg.quality)],
        };
        let loss_desc = match cfg.format {
            Kind::Png => "Always on for PNG",
            Kind::Webp if cfg.effective_compression() == config::LOSSLESS => "Identical pixels, larger file",
            Kind::Webp => "Smaller file, a little loss",
            _ => "JPEG is always lossy",
        };
        let view = View {
            hotkeys: from_fn(|i| {
                let spec = &cfg.hotkeys[i];
                if spec.is_empty() { String::new() } else { config::pretty_hotkey(spec) }
            }),
            autostart: self.autostart,
            auto_save: cfg.auto_save,
            nested: cfg.nested_capture,
            shell_menu: cfg.shell_menu,
            remember_colors: cfg.remember_colors,
            tools_remembered: cfg.colors.iter().chain(&cfg.options).any(|v| !v.is_empty()),
            save_dir: cfg.save_dir.display().to_string(),
            file_name: template,
            file_preview: preview,
            theme: cfg.theme,
            format: config::OUTPUT_KINDS.iter().position(|k| *k == cfg.format).unwrap_or(0),
            compression: config::quality_step(cfg.quality),
            comp_enabled: cfg.format.has_quality() && cfg.effective_compression() != config::LOSSLESS,
            lossless: cfg.effective_compression() == config::LOSSLESS,
            lossless_enabled: cfg.format.has_lossless_switch(),
            output_desc: [fmt_desc, comp_desc, loss_desc].map(str::to_string),
            config_dir: cfg.missing_dir.as_ref().map_or_else(|| config::config_dir().map_or_else(String::new, |d| d.display().to_string()), |d| format!("{} (missing)", d.display())),
            config_custom: cfg.missing_dir.is_some() || config::config_dir_is_custom(),
            save_dir_custom: cfg.save_dir != config::default_save_dir(),
            dark: cfg.theme.is_dark(),
            rec: cfg.rec,
            privacy: cfg.privacy.clone(),
            privacy_desc: if cfg.privacy.apps.is_empty() { "No apps are hidden".to_string() } else { cfg.privacy.apps.join(", ") },
        };
        if let Some(s) = self.settings.as_mut() {
            s.draw(&view, self.text.as_deref());
        }
    }

    fn settings_msg(&mut self, msg: Option<&str>, is_error: bool) {
        if let Some(s) = self.settings.as_mut() {
            if let Some(text) = msg {
                s.say(text, is_error);
            } else {
                s.message = None;
                s.window.request_redraw();
            }
        }
    }

    pub(crate) fn save_config(&mut self) -> bool {
        if let Some(r) = &self.recorder {
            r.set_privacy(self.config.privacy.clone());
        }
        let Err(e) = self.config.save() else {
            return true;
        };
        if self.settings.is_some() {
            self.settings_msg(Some(&format!("Couldn't save settings: {e}")), true);
        } else {
            beep();
        }
        false
    }

    fn save_settings_message(&mut self, message: Option<&str>) {
        if self.save_config() {
            self.settings_msg(message, false);
        }
    }

    fn change_autostart(&mut self, want: bool) -> Result<(), String> {
        let written = config::set_autostart(want);
        self.autostart = config::autostart_enabled();
        written.map_err(|e| format!("Couldn't change startup: {e}"))?;
        (self.autostart == want).then_some(()).ok_or_else(|| {
            if want { "Windows didn't keep the startup entry" } else { "Couldn't remove the startup entry" }.to_string()
        })
    }

    fn reset_settings_folder(&mut self) -> Option<(String, bool)> {
        (self.config.missing_dir.is_some() || config::config_dir_is_custom()).then(|| {
            config::set_config_dir(None, &mut self.config).map_or_else(
                |e| (format!("Couldn't move the settings: {e}"), true),
                |_| match config::config_dir() {
                    _ if config::config_dir_is_custom() => ("Couldn't move the settings back to the default folder".to_string(), true),
                    Some(d) => (format!("Settings are now in {}", d.display()), false),
                    None => ("Settings are back in the default folder".to_string(), false),
                },
            )
        })
    }

    fn stop_listening(&mut self) {
        if let Some(s) = self.settings.as_mut()
            && s.listening.take().is_some()
        {
            s.window.request_redraw();
        }
        let lost = self.resume_hotkeys(None);
        self.warn_list(&lost);
    }

    fn commit_name(&mut self) {
        let Some(s) = self.settings.as_mut().filter(|s| s.editing_name) else {
            return;
        };
        s.editing_name = false;
        let draft = take(&mut s.draft);
        s.window.request_redraw();
        let trimmed = draft.trim();
        if trimmed.is_empty() {
            self.settings_msg(Some("File name unchanged"), false);
        } else if trimmed != self.config.file_name {
            self.config.file_name = trimmed.to_string();
            if self.save_config() {
                self.settings_msg(Some("File name saved"), false);
            }
        }
    }

    pub(crate) fn settings_char(&mut self, c: char) -> bool {
        let Some(s) = self.settings.as_mut() else {
            return false;
        };
        if !s.editing_name || !crate::is_foreground(&s.window) {
            return false;
        }
        if !c.is_control() && c != '\u{FFFD}' && s.draft.chars().count() < 120 {
            s.draft.push(c);
            s.window.request_redraw();
        }
        true
    }

    fn capture_shortcut(&mut self, action: Action, ev: &KeyEvent) {
        let PhysicalKey::Code(code) = ev.physical_key else {
            return;
        };
        if matches!(code, KeyCode::ControlLeft | KeyCode::ControlRight | KeyCode::AltLeft | KeyCode::AltRight | KeyCode::ShiftLeft | KeyCode::ShiftRight | KeyCode::SuperLeft | KeyCode::SuperRight) {
            return;
        }
        let Some(s) = self.settings.as_mut() else {
            return;
        };
        if code == KeyCode::Escape {
            s.message = None;
            return self.stop_listening();
        }
        let spec = if matches!(code, KeyCode::Backspace | KeyCode::Delete) && !s.mods.control_key() && !s.mods.alt_key() {
            None
        } else {
            let mut spec = [(s.mods.control_key(), "CONTROL+"), (s.mods.alt_key(), "ALT+"), (s.mods.shift_key(), "SHIFT+"), (s.mods.super_key(), "SUPER+")]
                .into_iter()
                .filter_map(|(on, name)| on.then_some(name))
                .collect::<String>();
            let _ = write!(spec, "{code:?}");
            Some(spec)
        };
        if let Some(msg) = spec.as_deref().and_then(|text| config::validate_hotkey(text).err()) {
            s.say(msg, true);
            return;
        }
        s.listening = None;
        let lost = self.resume_hotkeys(Some(action));
        let switched_on = spec.is_some() && action == Action::SnipNested && !self.config.nested_capture;
        if switched_on {
            self.config.nested_capture = true;
        }
        match self.set_hotkey(action, spec.as_deref()) {
            Ok(()) => self.save_settings_message(Some(if spec.is_some() { "Shortcut updated" } else { "Shortcut cleared" })),
            Err(e) => {
                if switched_on {
                    self.config.nested_capture = false;
                }
                self.settings_msg(Some(&e.to_string()), true);
            }
        }
        self.warn_list(&lost);
    }

    fn settings_click(&mut self) {
        let Some(s) = self.settings.as_mut() else {
            return;
        };
        let hover = s.hover;
        if s.listening.is_some() && !matches!(hover, Some(Hit::Hotkey(_))) {
            s.message = None;
            self.stop_listening();
        }
        if self.settings.as_ref().is_some_and(|s| s.editing_name) && hover != Some(Hit::FileName) {
            self.commit_name();
        }
        let Some(s) = self.settings.as_mut() else {
            return;
        };
        let mut changed = false;
        match hover {
            Some(Hit::Close) => return self.close_settings(),
            Some(Hit::Tab(i)) => {
                s.set_tab(i);
                s.message = None;
                s.window.request_redraw();
            }
            Some(Hit::Seg(0, i)) => {
                self.config.theme = ThemeMode::ALL[i.min(2)];
                changed = true;
                if let Some(c) = &self.convert { c.window.request_redraw(); }
            }
            Some(Hit::Seg(1, i)) => {
                self.config.format = config::OUTPUT_KINDS[i.min(config::OUTPUT_KINDS.len() - 1)];
                changed = true;
            }
            Some(Hit::Seg(2, i)) => {
                self.config.shell_menu = [config::SHELL_OFF, config::SHELL_MODERN, config::SHELL_CLASSIC][i.min(2)];
                let saved = self.save_config();
                match shell_menu::sync(self.config.shell_menu) {
                    Ok(()) if saved => {
                        let msg = match self.config.shell_menu {
                            config::SHELL_OFF => "Removed from the Explorer menu",
                            config::SHELL_MODERN if shell_pkg::needs_developer_mode() => "Added under Show more options. New menu needs Developer Mode",
                            config::SHELL_MODERN if shell_pkg::active() => "Added Snipping to the new right-click menu",
                            config::SHELL_MODERN => "Added Snipping to the right-click menu",
                            _ => "Added Snipping to the classic menu (Show more options)",
                        };
                        self.settings_msg(Some(msg), false);
                    }
                    Ok(()) => {}
                    Err(e) => self.settings_msg(Some(&format!("Couldn't change the Explorer menu: {e}")), true),
                }
            }
            Some(Hit::Seg(11, i)) => {
                self.config.privacy.fill = i.min(crate::privacy::FILLS.len() - 1) as u8;
                changed = true;
            }
            Some(Hit::Seg(g, i)) => {
                let pick = |xs: &[u8]| xs[i.min(xs.len() - 1)];
                let r = &mut self.config.rec;
                match g {
                    3 => (r.webp, r.mp4) = (i == 1, i == 2),
                    4 => r.fps = pick(&recfmt::FPS),
                    5 => r.scale = pick(&recfmt::SCALE),
                    6 => r.quality = i.min(2) as u8,
                    7 if !r.mp4 => r.filter = i.min(3) as u8,
                    7 => {}
                    8 => r.pointer = i.min(2) as u8,
                    9 => r.max_secs = recfmt::MAX_SECS[i.min(recfmt::MAX_SECS.len() - 1)],
                    _ => r.countdown = pick(&recfmt::COUNTDOWN),
                }
                changed = true;
            }
            Some(Hit::RecDither) if !(self.config.rec.webp || self.config.rec.mp4) => {
                self.config.rec.dither = !self.config.rec.dither;
                changed = true;
            }
            Some(Hit::Quality) if self.config.format.has_quality() && self.config.effective_compression() != config::LOSSLESS && s.on_quality_track(s.cursor.0) => {
                s.drag_quality = true;
                self.config.quality = s.quality_at(s.cursor.0);
                s.window.request_redraw();
            }
            Some(Hit::Lossless) => {
                s.window.request_redraw();
                if self.config.format.has_lossless_switch() {
                    self.config.compression = if self.config.compression == config::LOSSLESS { config::CUSTOM } else { config::LOSSLESS };
                    self.save_config();
                }
            }
            Some(Hit::Hotkey(action)) => {
                s.listening = Some(action);
                s.say("Press the shortcut, Backspace clears, Esc cancels", false);
                if self.suspended.is_empty() {
                    for action in Action::ALL {
                        if let Some(hk) = self.unregister_one(action) {
                            self.suspended.push((action, hk));
                        }
                    }
                }
            }
            Some(Hit::FileName) if !s.editing_name => {
                s.editing_name = true;
                s.draft = self.config.file_name.clone();
                s.say("Put date tokens between $ $: yyyy MM dd HH mm ss. Enter saves.", false);
            }
            Some(Hit::PrivDesktop) => {
                self.config.privacy.desktop = !self.config.privacy.desktop;
                changed = true;
            }
            Some(Hit::PrivTaskbar) => {
                self.config.privacy.taskbar = !self.config.privacy.taskbar;
                changed = true;
            }
            Some(Hit::PrivApps) => self.privacy_menu(),
            Some(Hit::Autostart) => match self.change_autostart(!self.autostart) {
                Ok(()) => self.settings_msg(None, false),
                Err(e) => self.settings_msg(Some(&e), true),
            },
            Some(Hit::AutoSave) => {
                self.config.auto_save = !self.config.auto_save;
                self.save_settings_message(None);
            }
            Some(Hit::Nested) => {
                self.config.nested_capture = !self.config.nested_capture;
                let (synced, saved) = (self.sync_nested_hotkey(), self.save_config());
                if let Err(e) = synced {
                    self.settings_msg(Some(&e.to_string()), true);
                } else if saved {
                    let msg = (self.config.nested_capture && self.config.hotkeys[Action::SnipNested.index()].is_empty())
                        .then_some("Nested capture is on: give it a shortcut on the Hotkeys tab");
                    self.settings_msg(msg, false);
                }
            }
            Some(Hit::RememberColors) => {
                self.config.remember_colors = !self.config.remember_colors;
                if !self.config.remember_colors {
                    self.clear_tool_prefs();
                }
                self.save_settings_message(None);
            }
            Some(h @ (Hit::ConfigDir | Hit::ChooseFolder)) => {
                let start = if h == Hit::ConfigDir { config::config_dir().unwrap_or_default() } else { self.config.save_dir.clone() };
                let (id, proxy) = (s.id(), self.proxy.clone());
                dialogs::in_background(id.into(), hwnd_of(&s.window), move |owner| {
                    let _ = proxy.send_event(UserEvent::SettingsFolder(id, h, dialogs::pick_folder(owner, &start).map_err(|e| e.to_string())));
                });
            }
            Some(Hit::ConfigReset) => {
                if let Some((msg, err)) = self.reset_settings_folder() {
                    self.settings_msg(Some(&msg), err);
                }
            }
            Some(Hit::RestoreDefaults) => {
                let (d, tab, mut clash) = (Config::defaults(), s.tab, Vec::new());
                match tab {
                    0 => {
                        self.config.theme = d.theme;
                        if let Some(c) = &self.convert { c.window.request_redraw(); }
                        self.config.nested_capture = d.nested_capture;
                        clash.extend(self.sync_nested_hotkey().err().map(|e| e.to_string()));
                        self.config.shell_menu = d.shell_menu;
                        clash.extend(shell_menu::sync(d.shell_menu).err().map(|e| format!("Couldn't change the Explorer menu: {e}")));
                        clash.extend(self.change_autostart(false).err());
                        clash.extend(self.reset_settings_folder().and_then(|(m, err)| err.then_some(m)));
                    }
                    1 => {
                        let c = &mut self.config;
                        (c.auto_save, c.save_dir, c.file_name, c.remember_colors, c.colors, c.options, c.format, c.compression, c.quality) =
                            (d.auto_save, d.save_dir, d.file_name, d.remember_colors, d.colors, d.options, d.format, d.compression, d.quality);
                    }
                    2 => self.config.rec = d.rec,
                    3 => self.config.privacy = d.privacy,
                    _ => {
                        let reset: Vec<_> = Action::ALL.into_iter().filter(|a| !config::same_hotkey(&self.config.hotkeys[a.index()], &d.hotkeys[a.index()])).collect();
                        let before: Vec<_> = reset.iter().map(|a| self.config.hotkeys[a.index()].clone()).collect();
                        for a in &reset { let _ = self.set_hotkey(*a, None); }
                        for (a, old) in reset.iter().zip(&before) {
                            if let Err(e) = self.set_hotkey(*a, Some(&d.hotkeys[a.index()])) {
                                clash.push(format!("{}: {e}", a.title()));
                                let _ = self.set_hotkey(*a, Some(old));
                            }
                        }
                    }
                }
                let saved = self.save_config();
                if !clash.is_empty() { self.warn_list(&clash); } else if saved { self.settings_msg(Some("This page is back to its defaults"), false); }
            }
            Some(Hit::ToolsReset) if self.config.colors.iter().chain(&self.config.options).any(|v| !v.is_empty()) => {
                self.clear_tool_prefs();
                self.save_settings_message(Some("Tools are back to their default colours and styles"));
            }
            Some(Hit::SaveDirReset) if self.config.save_dir != config::default_save_dir() => {
                self.config.save_dir = config::default_save_dir();
                self.save_settings_message(Some("Save folder is back to the default"));
            }
            _ => {}
        }
        if changed {
            if let Some(s) = &self.settings {
                s.window.request_redraw();
            }
            self.save_config();
        }
    }

    fn privacy_menu(&mut self) {
        let (Some(text), Some(s)) = (self.text.clone(), self.settings.as_ref()) else {
            return;
        };
        let Some(r) = s.rect_of(Hit::PrivApps) else {
            return;
        };
        let origin = s.window.inner_position().map_or((0, 0), |p| (p.x, p.y));
        let scale = s.window.scale_factor() as f32;
        let at = (origin.0 + r[0] as i32, origin.1 + (r[1] + r[3]) as i32 + (4.0 * scale) as i32);
        let set = &self.config.privacy;
        let mut names = crate::privacy::running_apps();
        names.extend(set.apps.iter().cloned());
        names.sort();
        names.dedup();
        let mut list: Vec<menu::Entry> = names.iter().map(|n| menu::Entry::item(format!("privacy:{n}"), n.as_str()).checked(set.hides(n))).collect();
        if list.is_empty() {
            list.push(menu::Entry::item("privacy:", "No apps with windows are open").enabled(false));
        }
        if !set.apps.is_empty() {
            list.extend([menu::Entry::Sep, menu::Entry::item("privacy:*", "Unhide all apps")]);
        }
        let proxy = self.proxy.clone();
        menu::show_with(at, list, scale, self.config.theme.is_dark(), text, move |id| {
            let _ = proxy.send_event(UserEvent::Menu(tray_icon::menu::MenuId::new(id)));
        }, menu::Open::Passive);
    }

    pub(crate) fn privacy_pick(&mut self, id: &str) {
        let Some(name) = id.strip_prefix("privacy:").filter(|n| !n.is_empty()) else {
            return;
        };
        let msg = if name == "*" {
            self.config.privacy.apps.clear();
            "No apps are hidden now".to_string()
        } else {
            match self.config.privacy.toggle_app(name) {
                Ok(true) => format!("{name} is hidden in screenshots and recordings"),
                Ok(false) => format!("{name} is no longer hidden"),
                Err(message) => return self.settings_msg(Some(message), true),
            }
        };
        self.save_settings_message(Some(&msg));
        if let Some(s) = &self.settings {
            s.window.request_redraw();
        }
    }

    pub(crate) fn settings_folder_chosen(&mut self, window: WindowId, hit: Hit, res: Result<Option<PathBuf>, String>) {
        if !self.settings.as_ref().is_some_and(|s| s.id() == window) {
            return;
        }
        let dir = match res {
            Ok(Some(dir)) => dir,
            Ok(None) => return,
            Err(e) => return self.settings_msg(Some(&format!("Couldn't open the folder picker: {e}")), true),
        };
        if hit == Hit::ConfigDir {
            match config::set_config_dir(Some(&dir), &mut self.config) {
                Ok(config::Moved::Found) => self.settings_msg(Some("Found settings in that folder. Restart Snipping to use them"), false),
                Ok(config::Moved::KeptOther) => self.settings_msg(Some("Settings now live in that folder. The old config.txt there was kept"), false),
                Ok(config::Moved::Saved) => self.settings_msg(Some("Settings now live in that folder"), false),
                Err(e) => self.settings_msg(Some(&format!("Couldn't use that folder: {e}")), true),
            }
        } else if !config::can_store_path(&dir) {
            self.settings_msg(Some("Couldn't use that folder: its name contains characters that can't be saved"), true);
        } else {
            let temporary = config::legacy_temp_save_dir(&dir);
            self.config.save_dir = dir;
            self.save_settings_message(Some(if temporary { "Files in this temporary folder may be deleted by Windows" } else { "Save folder updated" }));
        }
    }

    fn end_quality_drag(&mut self) {
        let Some(s) = self.settings.as_mut().filter(|s| s.drag_quality) else {
            return;
        };
        s.drag_quality = false;
        s.window.request_redraw();
        self.save_config();
    }

    pub(crate) fn close_settings(&mut self) {
        menu::dismiss();
        self.end_quality_drag();
        self.commit_name();
        self.stop_listening();
        finish_close_panel(&mut self.settings);
    }

    pub(crate) fn settings_event(&mut self, ev: WindowEvent) {
        let Some(s) = self.settings.as_mut() else { return };
        let close = s.hover == Some(Hit::Close);
        let (interrupted, common) = s.common_event(&ev, close);
        if interrupted {
            self.draw_settings();
        }
        match common {
            CommonEv::Close => return self.close_settings(),
            CommonEv::Handled => return,
            CommonEv::Redraw => return self.draw_settings(),
            CommonEv::Dragged => return self.revive_frames(),
            CommonEv::None => {}
        }
        match ev {
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => return self.settings_click(),
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => return self.end_quality_drag(),
            WindowEvent::Focused(false) => {
                self.stop_listening();
                self.commit_name();
                return self.end_quality_drag();
            }
            _ => {}
        }
        let Some(s) = self.settings.as_mut() else { return };
        match ev {
            WindowEvent::CursorMoved { position, .. } => {
                s.cursor = (position.x as f32, position.y as f32);
                let mut redraw = s.track_row();
                if s.drag_quality {
                    self.config.quality = s.quality_at(s.cursor.0);
                    redraw = true;
                }
                let hit = s.hit(s.cursor.0, s.cursor.1);
                if hit != s.hover {
                    s.hover = hit;
                    s.set_pointer(hit.is_some(), hit == Some(Hit::FileName));
                    redraw = true;
                }
                if redraw { s.window.request_redraw(); }
            }
            WindowEvent::CursorLeft { .. } if s.hover.take().is_some() || s.leave_rows() => s.window.request_redraw(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let Some(action) = s.listening {
                    return self.capture_shortcut(action, &event);
                }
                if s.editing_name {
                    match &event.logical_key {
                        Key::Named(NamedKey::Enter) => self.commit_name(),
                        Key::Named(NamedKey::Escape) => {
                            (s.editing_name, s.draft) = (false, String::new());
                            s.window.request_redraw();
                        }
                        Key::Named(NamedKey::Backspace) => {
                            if let Some((i, _)) = s.draft.grapheme_indices(true).next_back() {
                                s.draft.truncate(i);
                            }
                            s.window.request_redraw();
                        }
                        _ => {}
                    }
                } else if matches!(event.logical_key, Key::Named(NamedKey::Escape)) {
                    self.close_settings();
                }
            }
            _ => {}
        }
    }
}
