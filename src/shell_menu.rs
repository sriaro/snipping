use anyhow::{Result, anyhow};
use std::sync::{Mutex, atomic::{AtomicU8, Ordering}};
use windows::Win32::System::Registry::*;
use windows::core::{PCWSTR, PWSTR};

const EXTS: &[&str] = &["png", "jpg", "jpeg", "jfif", "webp", "avif", "jxl", "gif", "tif", "tiff", "bmp", "ico", "heic", "heif", "hif", "jp2", "j2k", "j2c", "jpc", "psd", "svg", "svgz"];
const VERB: &str = "Snipping";
const OLD_VERB: &str = "SnippingConvert";
const OLD_MENU_KEY: &str = "Software\\Classes\\Snipping.ConvertMenu";
const BACKGROUND_KEY: &str = "Software\\Classes\\Directory\\Background\\shell\\Snipping";

pub fn extensions() -> impl Iterator<Item = &'static str> {
    EXTS.iter().copied().chain(crate::readers::RAW_EXTS.iter().copied())
}

fn shell_key(ext: &str, verb: &str) -> String {
    format!("Software\\Classes\\SystemFileAssociations\\.{ext}\\shell\\{verb}")
}

pub(crate) fn put(path: &str, name: Option<&str>, value: &str) -> Result<()> {
    let (p, v) = (crate::wide(path), crate::wide(value));
    let n = name.map(crate::wide);
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(p.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None).ok().map_err(|e| anyhow!("create {path}: {e}"))?;
        let bytes: Vec<u8> = v.iter().flat_map(|u| u.to_le_bytes()).collect();
        let res = RegSetValueExW(key, n.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())), None, REG_SZ, Some(&bytes)).ok();
        let _ = RegCloseKey(key);
        res.map_err(|e| anyhow!("write {path}: {e}"))
    }
}

fn delete_tree(path: &str) {
    let k = crate::wide(path);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
    }
}

static MODE: AtomicU8 = AtomicU8::new(crate::config::SHELL_OFF);

pub fn wants_modern() -> bool {
    MODE.load(Ordering::SeqCst) == crate::config::SHELL_MODERN
}

fn unregister() {
    for ext in extensions() {
        delete_tree(&shell_key(ext, VERB));
        delete_tree(&shell_key(ext, OLD_VERB));
    }
    delete_tree(BACKGROUND_KEY);
    delete_tree(OLD_MENU_KEY);
}

static CLASSIC: Mutex<()> = Mutex::new(());

pub fn package_took_over() {
    let _classic = crate::par::lock(&CLASSIC);
    if wants_modern() {
        unregister();
    }
}

pub fn sync(mode: u8) -> Result<()> {
    use crate::config::{SHELL_CLASSIC, SHELL_MODERN};
    let classic = crate::par::lock(&CLASSIC);
    MODE.store(mode, Ordering::SeqCst);
    let base = crate::wide("Software\\Classes\\SystemFileAssociations");
    let mut names = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(base.as_ptr()), None, KEY_READ, &mut key).ok().is_ok() {
            let mut i = 0;
            loop {
                let mut buf = [0u16; 256];
                let mut len = buf.len() as u32;
                if RegEnumKeyExW(key, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None).0 != 0 {
                    break;
                }
                names.push(String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]));
                i += 1;
            }
            let _ = RegCloseKey(key);
        }
    }
    for n in names {
        delete_tree(&format!("Software\\Classes\\SystemFileAssociations\\{n}\\shell\\{OLD_VERB}"));
    }
    let reg = |key: &str| crate::config::reg_string(HKEY_CURRENT_USER, key, None);
    let convert = reg(&format!("{}\\shell\\1convert\\command", shell_key("png", VERB)));
    let record = reg(&format!("{BACKGROUND_KEY}\\shell\\2record\\command"));
    let old = reg(&format!("{}\\command", shell_key("png", OLD_VERB)));
    let classic_there = convert.is_some() || record.is_some() || old.is_some();
    let add_classic = |always: bool| -> Result<()> {
        let exe = std::env::current_exe()?;
        let cmd_convert = format!("\"{}\" --convert-ui \"%1\"", exe.display());
        let cmd_record = format!("\"{}\" --record", exe.display());
        if always || convert.as_deref() != Some(cmd_convert.as_str()) || record.as_deref() != Some(cmd_record.as_str()) {
            delete_tree(OLD_MENU_KEY);
            for ext in extensions() {
                delete_tree(&shell_key(ext, OLD_VERB));
            }
            let icon = format!("\"{}\",0", exe.display());
            let submenu = |key: &str, items: &[(&str, &str, String)]| -> Result<()> {
                put(key, Some("MUIVerb"), "Snipping")?;
                put(key, Some("Icon"), &icon)?;
                put(key, Some("SubCommands"), "")?;
                for (name, label, command) in items {
                    put(&format!("{key}\\shell\\{name}"), Some("MUIVerb"), label)?;
                    put(&format!("{key}\\shell\\{name}\\command"), None, command)?;
                }
                Ok(())
            };
            let files = [("1convert", "Convert\u{2026}", cmd_convert), ("2record", "Record screen\u{2026}", cmd_record.clone())];
            for ext in extensions() {
                submenu(&shell_key(ext, VERB), &files)?;
            }
            submenu(BACKGROUND_KEY, &[("1capture", "Capture screen", format!("\"{}\" --capture", exe.display())), ("2record", "Record screen\u{2026}", cmd_record)])?;
        }
        Ok(())
    };
    let package = if mode == SHELL_MODERN && crate::shell_pkg::active() {
        if classic_there {
            unregister();
        }
        None
    } else if mode == SHELL_MODERN {
        add_classic(false)?;
        Some(true)
    } else if mode == SHELL_CLASSIC {
        add_classic(true)?;
        Some(false)
    } else {
        if classic_there {
            unregister();
        }
        Some(false)
    };
    drop(classic);
    if let Some(enabled) = package {
        crate::shell_pkg::sync(enabled)?;
    }
    Ok(())
}
