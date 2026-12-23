use crate::convert::{Kind, Params, PngLevel, write_atomic};
use crate::par::lock;
use crate::theme::ThemeMode;
use crate::wide;
use anyhow::{Result, anyhow};
use global_hotkey::hotkey::{Code::{self, *}, HotKey, Modifiers};
use std::ffi::OsString;
use std::fs;
use std::io::{Error, ErrorKind, Read, Write};
use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::{Registry::*, SystemInformation::GetLocalTime, Time::*};
use windows::Win32::UI::Shell::*;
use windows::core::{PCWSTR, w};

pub const DEFAULT_HOTKEY: &str = "ALT+F1";
pub const DEFAULT_NESTED_HOTKEY: &str = "ALT+F2";
pub const DEFAULT_RECORD_HOTKEY: &str = "ALT+F3";

#[derive(Clone, Copy, PartialEq)]
pub enum Action {
    Snip,
    SnipCopy,
    Paste,
    TogglePins,
    ClickThrough,
    SnipNested,
    Record,
}

impl Action {
    pub const ALL: [Action; 7] = [Action::Snip, Action::SnipCopy, Action::Paste, Action::TogglePins, Action::ClickThrough, Action::SnipNested, Action::Record];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn key(self) -> &'static str {
        ["snip", "snip_copy", "paste", "toggle_pins", "click_through", "snip_nested", "record"][self.index()]
    }

    pub fn title(self) -> &'static str {
        ["Snip", "Snip and copy", "Paste as pin", "Hide / show pins", "Pin click-through", "Nested snip", "Record screen"][self.index()]
    }

    pub fn desc(self) -> &'static str {
        [
            "Start a capture",
            "Copy right after selecting",
            "Pin the clipboard image",
            "Hide or show all pins",
            "Clicks pass through pins",
            "Capture the capture screen itself",
            "Record a region; press again to stop",
        ][self.index()]
    }
}

pub const ACTION_COUNT: usize = Action::ALL.len();

pub const SHELL_OFF: u8 = 0;
pub const SHELL_MODERN: u8 = 1;
pub const SHELL_CLASSIC: u8 = 2;

pub struct Config {
    pub hotkeys: [String; ACTION_COUNT],
    pub auto_save: bool,
    pub save_dir: PathBuf,
    pub save_dir_reset: bool,
    pub file_name: String,
    pub theme: ThemeMode,
    pub remember_colors: bool,
    pub colors: [String; 9],
    pub options: [String; 9],
    pub format: Kind,
    pub nested_capture: bool,
    pub shell_menu: u8,
    pub compression: u8,
    pub quality: u8,
    pub rec: crate::recfmt::Settings,
    pub convert: crate::convert_prefs::ConvertPrefs,
    pub privacy: crate::privacy::Settings,
    pub unreadable: bool,
    pub privacy_unknown: Option<(Option<PathBuf>, bool)>,
    pub missing_dir: Option<PathBuf>,
}

pub const OUTPUT_KINDS: [Kind; 3] = [Kind::Png, Kind::Jpeg, Kind::Webp];
pub const QUALITY_STEPS: [(&str, u8); 4] = [("Small", 60), ("Balanced", 80), ("High", 90), ("Maximum", 97)];

pub fn quality_step(q: u8) -> usize {
    (0..QUALITY_STEPS.len()).min_by_key(|i| (QUALITY_STEPS[*i].1 as i32 - q as i32).abs()).unwrap_or(1)
}

pub const CUSTOM: u8 = 1;
pub const LOSSLESS: u8 = 2;

pub fn parse_color(v: &str) -> Option<(usize, Option<[u8; 3]>)> {
    let v = v.trim();
    if let Some(n) = v.strip_prefix('p') {
        let n: usize = n.parse().ok()?;
        return (n < crate::annot::PALETTE.len()).then_some((n, None));
    }
    crate::picker::parse_hex(v.strip_prefix('#')?).map(|c| (0, Some(c)))
}

pub fn color_string(color: usize, custom: Option<[u8; 3]>) -> String {
    match custom {
        Some(c) => format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]),
        None => format!("p{color}"),
    }
}

pub fn options_string(st: &crate::annot::Style) -> String {
    format!("{},{},{},{},{},{},{}", st.width, st.strength, st.fill, st.arrow, st.dash, st.mosaic, st.bold)
}

pub fn apply_options(v: &str, st: &mut crate::annot::Style) -> bool {
    const LIMITS: [(u32, u32); 7] = [(1, 12), (1, 12), (0, 2), (0, 4), (0, 1), (0, 1), (0, 1)];
    let mut parts = v.trim().split(',');
    let mut n = [0u32; 7];
    for (slot, (lo, hi)) in n.iter_mut().zip(LIMITS) {
        match parts.next().and_then(|part| part.trim().parse().ok()) {
            Some(x) if (lo..=hi).contains(&x) => *slot = x,
            _ => return false,
        }
    }
    if parts.next().is_some() {
        return false;
    }
    st.width = n[0];
    st.strength = n[1] as u8;
    st.fill = n[2] as u8;
    st.arrow = n[3] as u8;
    st.dash = n[4] as u8;
    st.mosaic = n[5] as u8;
    st.bold = n[6] as u8;
    true
}

pub const DEFAULT_FILE_NAME: &str = "$yyyy-MM-dd_HH-mm-ss$";

pub struct Stamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub millis: u16,
}

pub fn now_stamp() -> Stamp {
    stamp_of(&unsafe { GetLocalTime() })
}

pub fn stamp_at(filetime: u64) -> Option<Stamp> {
    stamp_at_tz(filetime, None)
}

fn stamp_at_tz(filetime: u64, tz: Option<*const DYNAMIC_TIME_ZONE_INFORMATION>) -> Option<Stamp> {
    if filetime == 0 {
        return None;
    }
    let at = FILETIME { dwLowDateTime: filetime as u32, dwHighDateTime: (filetime >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        FileTimeToSystemTime(&at, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTimeEx(tz, &utc, &mut local).ok()?;
    }
    Some(stamp_of(&local))
}

fn stamp_of(t: &SYSTEMTIME) -> Stamp {
    Stamp { year: t.wYear, month: t.wMonth, day: t.wDay, hour: t.wHour, minute: t.wMinute, second: t.wSecond, millis: t.wMilliseconds }
}

pub fn expand_name(template: &str, t: &Stamp) -> String {
    use std::fmt::Write;
    let tokens = [
        ("yyyy", t.year, 4), ("yy", t.year % 100, 2), ("MM", t.month, 2), ("dd", t.day, 2),
        ("HH", t.hour, 2), ("mm", t.minute, 2), ("ss", t.second, 2), ("zzz", t.millis, 3),
    ];
    let mut out = String::with_capacity(template.len());
    for (i, part) in template.split('$').enumerate() {
        if i % 2 == 0 {
            out.push_str(part);
            continue;
        }
        let mut rest = part;
        while !rest.is_empty() {
            if let Some((tail, value, width)) = tokens.iter().find_map(|&(key, value, width)| {
                rest.strip_prefix(key).map(|tail| (tail, value, width))
            }) {
                let _ = write!(out, "{value:0width$}");
                rest = tail;
            } else {
                let c = rest.chars().next().unwrap();
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    let out = crate::convert::sanitize_stem(out, |name| {
        name.char_indices().nth(120).map_or(name.len(), |(index, _)| index)
    });
    if out.is_empty() { expand_name(DEFAULT_FILE_NAME, t) } else { out }
}

const LOCATION_FILE: &str = "Snipping.location";
const MAX_SETTINGS_BYTES: u64 = 1 << 20;

pub fn can_store_path(path: &Path) -> bool {
    path.to_str().is_some_and(|text| !text.contains('\u{FFFD}'))
}

fn damaged_line(line: &str) -> bool {
    line.contains('\u{FFFD}')
        && line.split_once('=').is_none_or(|(key, value)| key.contains('\u{FFFD}') || value.contains('=') || line.to_ascii_lowercase().contains("privacy"))
}

fn read_settings(path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    let path = path.as_ref();
    let file = fs::File::open(path)?;
    let oversized = || Error::new(ErrorKind::InvalidData, "the settings file is too large");
    if file.metadata()?.len() > MAX_SETTINGS_BYTES {
        return Err(oversized());
    }
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(oversized());
    }
    let text = text_of(&bytes);
    let location = path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(LOCATION_FILE));
    if text.contains('\0')
        || (location && text.contains('\u{FFFD}'))
        || (!bytes.len().is_multiple_of(2) && (bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF")))
        || (!location && (text.trim().is_empty() || text.lines().any(damaged_line) || !crate::privacy::Settings::valid_lines(&text)))
    {
        return Err(Error::new(ErrorKind::InvalidData, "the settings file is damaged or contains invalid privacy settings"));
    }
    Ok(bytes)
}

fn read_settings_if_present(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match read_settings(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

type PrivacySource = (Option<PathBuf>, bool);

fn is_missing_file(error: &Error) -> bool {
    error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32)
}

fn read_or_legacy(primary: Option<&Path>, legacy: impl IntoIterator<Item = PathBuf>) -> (Option<Vec<u8>>, bool, bool, Option<PrivacySource>) {
    let retried = primary.map(|p| {
        for _ in 0..3 {
            match read_settings(p) {
                Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
                result => return result,
            }
        }
        read_settings(p)
    });
    match retried {
        Some(Ok(bytes)) => (Some(bytes), false, false, None),
        Some(Err(e)) if e.kind() != ErrorKind::NotFound => (None, true, false, Some((primary.map(Path::to_path_buf), true))),
        _ => {
            for old in legacy {
                match read_settings(&old) {
                    Ok(bytes) => return (Some(bytes), false, true, None),
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(_) => return (None, true, true, Some((Some(old), false))),
                }
            }
            (None, false, true, None)
        }
    }
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(PathBuf::from)
}

fn writable(dir: &Path) -> bool {
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let pid = std::process::id();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    for n in 0..8 {
        let probe = dir.join(format!(".snipping-write-test-{pid}-{now}-{n}"));
        let opened = fs::OpenOptions::new().write(true).create_new(true).share_mode(FILE_SHARE_DELETE).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(&probe);
        match opened {
            Ok(f) => {
                let _ = fs::remove_file(&probe);
                drop(f);
                return true;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return false,
        }
    }
    false
}

fn location_at(path: &Path) -> Option<PathBuf> {
    parse_location(&read_settings(path).ok()?)
}

fn parse_location(bytes: &[u8]) -> Option<PathBuf> {
    let text = text_of(bytes);
    if text.contains('\u{FFFD}') {
        return None;
    }
    let line = text.lines().next()?.trim();
    if line.is_empty() || line.chars().any(char::is_control) {
        return None;
    }
    let dir = PathBuf::from(line);
    dir.is_absolute().then_some(dir)
}

fn resolved_dir(path: &Path) -> Option<PathBuf> {
    let mut path = std::path::absolute(path).ok()?;
    let mut rest = Vec::new();
    loop {
        if let Ok(mut resolved) = path.canonicalize() {
            for name in rest.into_iter().rev() {
                resolved.push(name);
            }
            return Some(resolved);
        }
        rest.push(path.file_name()?.to_os_string());
        path.pop();
    }
}

fn settings_folder_allowed(dir: &Path, beside: &Path) -> bool {
    if !dir.is_absolute() {
        return false;
    }
    let (Some(dir), Some(beside)) = (resolved_dir(dir), resolved_dir(beside)) else {
        return false;
    };
    let dir = dir.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let beside = beside.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    if dir == beside {
        return false;
    }
    match dir.strip_prefix(&beside) {
        Some(tail) if tail.starts_with(['\\', '/']) => tail.trim_matches(['\\', '/']).eq_ignore_ascii_case("data"),
        _ => true,
    }
}

fn custom_dir(home: &Path) -> Option<PathBuf> {
    location_at(&home.join(LOCATION_FILE))
}

fn requested_settings(home: &Path, beside: &Path, legacy: Option<&Path>) -> (Option<PathBuf>, bool, bool) {
    match migrate_settings_from(home, beside, legacy) {
        Ok(requested) => (requested, false, false),
        Err(_) => {
            for pointer in [Some(home), legacy, Some(beside)].into_iter().flatten().map(|dir| dir.join(LOCATION_FILE)) {
                match read_settings_if_present(&pointer) {
                    Ok(Some(bytes)) => {
                        if text_of(&bytes).trim().is_empty() {
                            continue;
                        }
                        return match parse_location(&bytes) {
                            Some(dir) => (Some(dir), true, false),
                            None => (None, true, true),
                        };
                    }
                    Ok(None) => {}
                    Err(_) => return (None, true, true),
                }
            }
            (None, true, false)
        }
    }
}

fn read_stranded(own: &Path, primary: Option<&Path>) -> (Option<Vec<u8>>, Option<PrivacySource>) {
    let read = read_settings(own);
    let blocked = read.as_ref().is_err_and(|e| !is_missing_file(e));
    let bytes = read.ok().or_else(|| primary.and_then(|p| read_settings(p).ok()));
    let unknown = (blocked || bytes.is_none()).then(|| (Some(own.to_path_buf()), false));
    (bytes, unknown)
}

fn lost_settings(dir: &Path) -> bool {
    fs::metadata(dir.join("config.txt")).is_err_and(|e| {
        e.kind() == ErrorKind::NotFound || matches!(e.raw_os_error(), Some(code) if [ERROR_NOT_READY, ERROR_BAD_NETPATH, ERROR_BAD_NET_NAME].iter().any(|known| code == known.0 as i32))
    })
}

fn find_dir(
    beside: Option<&Path>, home: Option<&Path>, requested: Option<&Path>,
) -> (Option<PathBuf>, bool) {
    let dir = requested.filter(|d| beside.is_some_and(|exe| settings_folder_allowed(d, exe)) && d.is_dir() && writable(d)).or(home);
    (dir.map(Path::to_path_buf), dir.is_some() && dir == requested)
}

fn legacy_appdata_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from).map(|dir| dir.join("Snipping"))
}

fn default_dir(beside: &Path) -> Option<PathBuf> {
    let dir = beside.join("data");
    settings_folder_allowed(&dir, beside).then_some(dir)
}

fn copy_settings_once(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(existing) = read_settings_if_present(path)? {
        if existing == bytes {
            return Ok(());
        }
        return Err(anyhow!("different settings already exist at {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let part = crate::convert::write_part(path, bytes, None)?;
    let (from, to) = (crate::wide(&part), crate::wide(path));
    let result = unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_WRITE_THROUGH) };
    if result.is_err() {
        let _ = fs::remove_file(part);
        if read_settings(path).is_ok_and(|existing| existing == bytes) {
            return Ok(());
        }
    }
    result.map_err(Into::into)
}

fn remove_copied_settings(path: &Path, expected: &[u8]) {
    if read_settings(path).is_ok_and(|bytes| bytes == expected) {
        let _ = fs::remove_file(path);
    }
}

fn first_settings<'a>(directories: impl Iterator<Item = &'a Path>, name: &str) -> Result<Option<(&'a Path, Vec<u8>)>> {
    for dir in directories {
        if let Some(bytes) = read_settings_if_present(&dir.join(name))? {
            return Ok(Some((dir, bytes)));
        }
    }
    Ok(None)
}

const BAD_DIR: &str = "the settings folder must not be inside the application folder (except its data folder)";

fn checked_location(bytes: &[u8]) -> Result<Option<PathBuf>> {
    if text_of(bytes).trim().is_empty() {
        return Ok(None);
    }
    parse_location(bytes).ok_or_else(|| anyhow!("invalid settings location")).map(Some)
}

fn migrate_settings_from(home: &Path, beside: &Path, legacy: Option<&Path>) -> Result<Option<PathBuf>> {
    if !settings_folder_allowed(home, beside) {
        return Err(anyhow!(BAD_DIR));
    }
    let pointer = home.join(LOCATION_FILE);
    if let Some(bytes) = read_settings_if_present(&pointer)? {
        let location = checked_location(&bytes)?;
        if location.is_none() {
            remove_copied_settings(&pointer, &bytes);
        }
        return Ok(location);
    }

    let directories = [legacy, Some(beside)].into_iter().flatten();
    let old_pointer = first_settings(directories.clone(), LOCATION_FILE)?;
    let from = match &old_pointer {
        Some((dir, _)) => Some((*dir, read_settings_if_present(&dir.join("config.txt"))?)),
        None => first_settings(directories, "config.txt")?.map(|(dir, bytes)| (dir, Some(bytes))),
    };
    let Some((source, config)) = from else { return Ok(None) };
    let requested = old_pointer.as_ref().map(|(_, bytes)| checked_location(bytes)).transpose()?.flatten();
    let points_to_custom = requested.as_deref().is_some_and(|dir| settings_folder_allowed(dir, beside));
    let fallback = home.join("config.txt");
    let preserve_default = points_to_custom || old_pointer.is_none();
    if let Some(bytes) = &config
        && (!preserve_default || read_settings_if_present(&fallback)?.is_none())
    {
        copy_settings_once(&fallback, bytes)?;
    }
    if let Some((dir, bytes)) = old_pointer {
        if requested.is_some() {
            copy_settings_once(&pointer, &bytes)?;
        }
        remove_copied_settings(&dir.join(LOCATION_FILE), &bytes);
    }
    if !points_to_custom
        && let Some(bytes) = config
        && read_settings(&fallback).is_ok_and(|saved| saved == bytes)
        && source.canonicalize().ok().zip(home.canonicalize().ok()).is_some_and(|(source, home)| source != home)
    {
        remove_copied_settings(&source.join("config.txt"), &bytes);
        if legacy == Some(source) {
            let _ = fs::remove_dir(source);
        }
    }
    Ok(requested)
}

static DIR: std::sync::Mutex<Option<(Option<PathBuf>, bool)>> = std::sync::Mutex::new(None);

fn known_dir() -> (Option<PathBuf>, bool) {
    let mut slot = crate::par::lock(&DIR);
    slot.get_or_insert_with(|| {
        let beside = exe_dir();
        let home = beside.as_deref().and_then(default_dir);
        let requested = home.as_deref().and_then(custom_dir);
        find_dir(beside.as_deref(), home.as_deref(), requested.as_deref())
    })
    .clone()
}

pub fn config_dir() -> Option<PathBuf> {
    known_dir().0
}

fn legacy_roots(home: Option<&Path>, beside: Option<&Path>) -> [Option<PathBuf>; 2] {
    if home.is_some_and(|h| h.join(LOCATION_FILE).exists()) {
        return [None, None];
    }
    [legacy_appdata_dir(), beside.map(Path::to_path_buf)]
}

pub fn saved_theme() -> ThemeMode {
    let beside = exe_dir();
    let home = beside.as_deref().and_then(default_dir);
    let legacy = legacy_roots(home.as_deref(), beside.as_deref());
    let legacy_custom = legacy.iter().flatten().find_map(|d| location_at(&d.join(LOCATION_FILE)));
    let requested = home.as_deref().and_then(custom_dir);
    let places = [requested.as_deref(), legacy_custom.as_deref(), home.as_deref(), legacy[0].as_deref(), legacy[1].as_deref()].into_iter().flatten().map(|d| d.join("config.txt"));
    let Some(bytes) = places.into_iter().find_map(|p| read_settings(p).ok()) else {
        return ThemeMode::System;
    };
    text_of(&bytes).lines().filter_map(|l| l.strip_prefix("theme=").and_then(ThemeMode::parse)).next_back().unwrap_or_default()
}

pub fn config_dir_is_custom() -> bool {
    known_dir().1
}

const UNREADABLE: &str = "settings were damaged or unavailable at startup. Check the file and restart Snipping";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    Saved,
    KeptOther,
    Found,
}

pub fn set_config_dir(dir: Option<&Path>, cfg: &mut Config) -> Result<Moved> {
    if cfg.unreadable && cfg.missing_dir.is_none() {
        return Err(anyhow!(UNREADABLE));
    }
    let exe = exe_dir().ok_or_else(|| anyhow!("no exe folder"))?;
    if dir.is_some_and(|dir| !settings_folder_allowed(dir, &exe)) {
        return Err(anyhow!(BAD_DIR));
    }
    let home = default_dir(&exe).ok_or_else(|| anyhow!("no settings folder"))?;
    let folder = match dir {
        Some(d) if !can_store_path(d) => return Err(anyhow!("the folder name contains characters that can't be saved")),
        Some(d) if d.is_absolute() && writable(d) => d.to_path_buf(),
        Some(d) => return Err(anyhow!("can't write to {}", d.display())),
        None => home.clone(),
    };
    let moved = move_settings(&home, dir, &folder.join("config.txt"), cfg)?;
    *lock(&DIR) = None;
    Ok(moved)
}

fn keep_other_settings(target: &Path, new: &str) -> Result<Option<PathBuf>> {
    let old = match fs::read(target) {
        Ok(old) => old,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if old == new.as_bytes() {
        return Ok(None);
    }
    for n in 1..1000 {
        let name = if n == 1 { "config (old).txt".to_string() } else { format!("config (old {n}).txt") };
        let path = target.with_file_name(name);
        match fs::File::create_new(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(&old).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(error.into());
                }
                return Ok(Some(path));
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(anyhow!("that folder already has too many old settings files"))
}

fn move_settings(home: &Path, dir: Option<&Path>, target: &Path, cfg: &mut Config) -> Result<Moved> {
    let found = cfg.missing_dir.is_some() && read_settings_if_present(target)?.is_some();
    let restart = found && dir.is_some();
    let mut kept = None;
    if !restart {
        let current = custom_dir(home).unwrap_or_else(|| home.to_path_buf());
        if dir.is_some_and(|dir| dir != current) {
            kept = keep_other_settings(target, &cfg.text())?;
        }
        if let Err(error) = cfg.save_to(target) {
            if let Some(copy) = &kept
                && fs::read(target).is_ok_and(|now| fs::read(copy).is_ok_and(|old| old == now))
            {
                let _ = fs::remove_file(copy);
            }
            return Err(error);
        }
    }
    let pointer = home.join(LOCATION_FILE);
    match dir {
        Some(d) => {
            if let Some(parent) = pointer.parent() {
                fs::create_dir_all(parent)?;
            }
            write_atomic(&pointer, d.display().to_string().as_bytes())?;
        }
        None => match fs::remove_file(&pointer) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        },
    }
    if cfg.missing_dir.take().is_some() {
        cfg.unreadable = restart;
        cfg.privacy_unknown = restart.then(|| (Some(target.to_path_buf()), false));
    }
    Ok(match (restart, kept.is_some()) {
        (true, _) => Moved::Found,
        (false, true) => Moved::KeptOther,
        (false, false) => Moved::Saved,
    })
}

pub fn legacy_temp_save_dir(path: &Path) -> bool {
    let old = std::env::temp_dir().join("Snipping");
    path.is_absolute() && path.components().count() == old.components().count()
        && path.components().zip(old.components()).all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
}

pub fn default_save_dir() -> PathBuf {
    let known = unsafe { SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None) }.ok().map(|p| unsafe {
        let path = PathBuf::from(OsString::from_wide(p.as_wide()));
        CoTaskMemFree(Some(p.as_ptr() as *const _));
        path
    });
    save_folder(known, std::env::var_os("USERPROFILE").map(PathBuf::from), std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
}

fn save_folder(pictures: Option<PathBuf>, profile: Option<PathBuf>, local: Option<PathBuf>) -> PathBuf {
    pictures.filter(|p| p.is_absolute())
        .or_else(|| profile.filter(|p| p.is_absolute()).map(|p| p.join("Pictures")))
        .map(|p| p.join("Snipping"))
        .or_else(|| local.filter(|p| p.is_absolute()).map(|p| p.join("Snipping").join("Saved")))
        .unwrap_or_default()
}

impl Config {
    pub fn defaults() -> Self {
        Self::parse("")
    }

    pub fn load() -> Self {
        let beside = exe_dir();
        let home = beside.as_deref().and_then(default_dir);
        let (requested, migration_failed, pointer_unreadable) = match home.as_deref().zip(beside.as_deref()) {
            Some((home, beside)) => requested_settings(home, beside, legacy_appdata_dir().as_deref()),
            None => (None, true, true),
        };
        let (dir, custom) = find_dir(beside.as_deref(), home.as_deref(), requested.as_deref());
        let primary = dir.as_ref().map(|dir| dir.join("config.txt"));
        let stranded = requested.as_deref().filter(|_| !custom);
        *lock(&DIR) = Some((dir, custom));
        let (bytes, unreadable, first_run, privacy_unknown) = if let Some(dir) = stranded {
            let (bytes, unknown) = read_stranded(&dir.join("config.txt"), primary.as_deref());
            (bytes, true, false, unknown)
        } else {
            read_or_legacy(primary.as_deref(), legacy_roots(home.as_deref(), beside.as_deref()).into_iter().flatten().map(|d| d.join("config.txt")))
        };
        let mut cfg = Self::parse(&bytes.as_deref().map(text_of).unwrap_or_default());
        cfg.privacy_unknown = if pointer_unreadable { Some((None, false)) } else { privacy_unknown };
        cfg.unreadable = unreadable | migration_failed;
        cfg.missing_dir = stranded.filter(|dir| !migration_failed && !pointer_unreadable && lost_settings(dir)).map(Path::to_path_buf);
        if first_run && !cfg.unreadable && primary.is_some_and(|path| !path.exists()) {
            let _ = cfg.save();
        }
        cfg
    }

    fn parse(text: &str) -> Self {
        let mut cfg = Self {
            hotkeys: [DEFAULT_HOTKEY.into(), String::new(), String::new(), String::new(), String::new(), DEFAULT_NESTED_HOTKEY.into(), DEFAULT_RECORD_HOTKEY.into()],
            auto_save: false,
            save_dir: default_save_dir(),
            save_dir_reset: false,
            file_name: DEFAULT_FILE_NAME.into(),
            theme: ThemeMode::System,
            remember_colors: true,
            colors: Default::default(),
            options: Default::default(),
            format: Kind::Png,
            nested_capture: true,
            shell_menu: SHELL_MODERN,
            compression: CUSTOM,
            quality: 80,
            rec: Default::default(),
            convert: Default::default(),
            privacy: Default::default(),
            unreadable: false,
            privacy_unknown: None,
            missing_dir: None,
        };
        let mut legacy_balanced = false;
        for line in text.lines() {
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let t = val.trim();
            let idx = |pre: &str| key.strip_prefix(pre).and_then(|s| s.parse::<usize>().ok()).filter(|&i| i < 9);
            if key == "hotkey" && !t.is_empty() {
                if validate_hotkey(t).is_ok() {
                    cfg.hotkeys[Action::Snip.index()] = t.into();
                }
            } else if let Some(name) = key.strip_prefix("hotkey.") {
                if let Some(a) = Action::ALL.iter().find(|a| a.key() == name)
                    && (t.is_empty() || validate_hotkey(t).is_ok())
                {
                    cfg.hotkeys[a.index()] = t.into();
                }
            } else if let Some(i) = idx("color.") {
                if parse_color(val).is_some() {
                    cfg.colors[i] = t.into();
                }
            } else if let Some(i) = idx("options.") {
                if apply_options(val, &mut crate::annot::Style::default()) {
                    cfg.options[i] = t.into();
                }
            } else {
                match key {
                    "auto_save" => cfg.auto_save = t == "1",
                    "shell_menu" => cfg.shell_menu = match t { "0" => SHELL_OFF, "2" => SHELL_CLASSIC, _ => SHELL_MODERN },
                    "nested_capture" => cfg.nested_capture = t == "1",
                    "format" => if let Some(k) = Kind::from_extension(t).filter(|k| OUTPUT_KINDS.contains(k)) { cfg.format = k; },
                    "compression" => match t {
                        "balanced" => (cfg.compression, legacy_balanced) = (CUSTOM, true),
                        "custom" => cfg.compression = CUSTOM,
                        "lossless" => cfg.compression = LOSSLESS,
                        _ => {}
                    },
                    "quality" => if let Ok(q) = t.parse::<u32>() { cfg.quality = QUALITY_STEPS[quality_step(q.clamp(1, 100) as u8)].1; },
                    "remember_colors" => cfg.remember_colors = t != "0",
                    "theme" => if let Some(m) = ThemeMode::parse(val) { cfg.theme = m; },
                    "file_name" if !t.is_empty() && t.chars().count() <= 120 && !t.contains('\u{FFFD}') && !t.chars().any(char::is_control) => cfg.file_name = t.to_string(),
                    "save_dir" => {
                        let dir = PathBuf::from(t);
                        if dir.is_absolute() && !t.contains('\u{FFFD}') && !t.chars().any(char::is_control) {
                            cfg.save_dir = dir;
                        }
                    }
                    _ => {
                        let _ = cfg.rec.parse_line(line) || cfg.convert.parse_line(line) || cfg.privacy.parse_line(line);
                    }
                }
            }
        }
        if legacy_temp_save_dir(&cfg.save_dir) && !text.lines().any(|line| line == "save_dir_temp=1") {
            cfg.save_dir = default_save_dir();
            cfg.save_dir_reset = true;
        }
        if legacy_balanced {
            cfg.quality = QUALITY_STEPS[1].1;
        }
        cfg
    }

    pub fn effective_compression(&self) -> u8 {
        match self.format {
            Kind::Png => LOSSLESS,
            Kind::Webp if self.compression == LOSSLESS => LOSSLESS,
            _ => CUSTOM,
        }
    }

    pub fn output_params(&self) -> Params {
        let mut p = Params { png_level: PngLevel::Default, ..Params::new(self.format) };
        match self.effective_compression() {
            LOSSLESS if self.format.has_lossless_switch() => p.lossless = true,
            CUSTOM if self.format.has_quality() => p.quality = self.quality,
            _ => {}
        }
        p
    }

    pub fn privacy_known(&mut self) -> bool {
        let Some((path, missing_is_default)) = &self.privacy_unknown else {
            return true;
        };
        let privacy = match path.as_deref().map(read_settings) {
            Some(Ok(bytes)) => Self::parse(&text_of(&bytes)).privacy,
            Some(Err(e)) if *missing_is_default && is_missing_file(&e) => Default::default(),
            _ => return false,
        };
        self.privacy = privacy;
        self.privacy_unknown = None;
        true
    }

    pub fn save(&self) -> Result<()> {
        if let Some(dir) = &self.missing_dir {
            return Err(anyhow!("{} was missing at startup. Reconnect it and restart Snipping, or choose another settings folder", dir.display()));
        }
        if self.unreadable {
            return Err(anyhow!(UNREADABLE));
        }
        self.save_to(&config_dir().ok_or_else(|| anyhow!("no settings folder"))?.join("config.txt"))
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        write_atomic(path, self.text().as_bytes())?;
        Ok(())
    }

    fn text(&self) -> String {
        let text = format!(
                "{}auto_save={}\nsave_dir={}\n{}file_name={}\ntheme={}\nremember_colors={}\nnested_capture={}\nshell_menu={}\nformat={}\ncompression={}\nquality={}\n{}{}{}{}{}",
                Action::ALL.iter().map(|a| format!("hotkey.{}={}\n", a.key(), self.hotkeys[a.index()])).collect::<String>(),
                if self.auto_save { 1 } else { 0 },
                self.save_dir.display(),
                if legacy_temp_save_dir(&self.save_dir) { "save_dir_temp=1\n" } else { "" },
                self.file_name,
                self.theme.key(),
                if self.remember_colors { 1 } else { 0 },
                if self.nested_capture { 1 } else { 0 },
                self.shell_menu.min(SHELL_CLASSIC),
                self.format.ext(),
                if self.compression == LOSSLESS { "lossless" } else { "custom" },
                self.quality,
                self.rec.lines(),
                self.convert.lines(),
                self.privacy.lines(),
                self.colors.iter().enumerate().filter(|(_, c)| !c.is_empty()).map(|(i, c)| format!("color.{i}={c}\n")).collect::<String>(),
                self.options.iter().enumerate().filter(|(_, o)| !o.is_empty()).map(|(i, o)| format!("options.{i}={o}\n")).collect::<String>()
            );
        text.split_inclusive('\n').filter(|line| !line.contains('\u{FFFD}')).collect()
    }
}

fn text_of(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    let utf16 = |b: &[u8], unit: fn([u8; 2]) -> u16| String::from_utf16_lossy(&b.as_chunks::<2>().0.iter().map(|c| unit(*c)).collect::<Vec<u16>>());
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        return utf16(rest, u16::from_le_bytes).into();
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        return utf16(rest, u16::from_be_bytes).into();
    }
    String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes))
}

pub fn validate_hotkey(spec: &str) -> std::result::Result<(), &'static str> {
    const STANDALONE: &[Code] = &[F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, F13, F14, F15, F16, F17, F18, F19, F20, F21, F22, F23, F24, PrintScreen, Pause, ScrollLock];
    const CTRL_RESERVED: &[Code] = &[Escape, F4, KeyC, KeyV, KeyX, KeyZ, KeyY, KeyA, KeyS, KeyF, KeyP, KeyW, KeyT, KeyN, KeyO, KeyR, KeyH];
    if spec.trim().is_empty() {
        return Err("Empty shortcut");
    }
    let hk = HotKey::from_str(spec.trim()).map_err(|_| "That key can't be used")?;
    let key = hk.key;
    let control_or_win = Modifiers::CONTROL | Modifiers::SUPER;
    let mods = hk.mods & (control_or_win | Modifiers::ALT | Modifiers::SHIFT);
    if !STANDALONE.contains(&key) && !mods.intersects(control_or_win) && mods.bits().count_ones() < 2 {
        return Err("Hold Ctrl or Win (or two modifiers) with the key");
    }
    let reserved = (mods == Modifiers::ALT && [F4, Space, Tab, Escape].contains(&key))
        || (mods == Modifiers::CONTROL && CTRL_RESERVED.contains(&key))
        || (mods == Modifiers::SHIFT && [Delete, F10].contains(&key));
    if reserved {
        return Err("Windows and apps use that one; pick another");
    }
    Ok(())
}

pub fn same_hotkey(a: &str, b: &str) -> bool {
    match (HotKey::from_str(a.trim()), HotKey::from_str(b.trim())) {
        (Ok(x), Ok(y)) => x.mods == y.mods && x.key == y.key,
        _ => false,
    }
}

pub fn pretty_hotkey(s: &str) -> String {
    s.split('+')
        .map(|part| match part.to_ascii_uppercase().as_str() {
            "CONTROL" | "CTRL" => "Ctrl".to_string(),
            "ALT" => "Alt".to_string(),
            "SHIFT" => "Shift".to_string(),
            "SUPER" | "META" | "WIN" => "Win".to_string(),
            _ => part.strip_prefix("Key").or_else(|| part.strip_prefix("Digit")).unwrap_or(part).to_string(),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

const VALUE_NAME: PCWSTR = w!("Snipping");
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const APPROVED_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_key(path: PCWSTR, access: REG_SAM_FLAGS) -> Result<RegKey> {
    let mut key = HKEY::default();
    unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path, None, access, &mut key) }.ok().map_err(|e| anyhow!("open registry key: {e}"))?;
    Ok(RegKey(key))
}

pub(crate) fn reg_string(root: HKEY, key: &str, name: Option<&str>) -> Option<String> {
    const MAX_VALUE_BYTES: u32 = 1 << 20;
    let (key, name) = (wide(key), name.map(wide));
    let (key, name) = (PCWSTR(key.as_ptr()), name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())));
    let mut size = 0u32;
    unsafe { RegGetValueW(root, key, name, RRF_RT_REG_SZ, None, None, Some(&mut size)) }.ok().ok()?;
    if size == 0 || size > MAX_VALUE_BYTES {
        return None;
    }
    let mut buf = vec![0u16; size as usize / 2 + 1];
    size = (buf.len() * 2) as u32;
    let out = Some(buf.as_mut_ptr().cast());
    unsafe { RegGetValueW(root, key, name, RRF_RT_REG_SZ, None, out, Some(&mut size)) }.ok().ok()?;
    let len = (size as usize / 2).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]).trim_end_matches('\0').to_string())
}

pub fn autostart_enabled() -> bool {
    let Some(value) = reg_string(HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run", Some("Snipping")) else {
        return false;
    };
    if !std::env::current_exe().is_ok_and(|exe| value.eq_ignore_ascii_case(&format!("\"{}\"", exe.display()))) {
        return false;
    }
    let Ok(key) = open_key(APPROVED_KEY, KEY_QUERY_VALUE) else {
        return true;
    };
    let (mut buf, mut len) = ([0u8; 16], 16u32);
    let ok = unsafe { RegQueryValueExW(key.0, VALUE_NAME, None, None, Some(buf.as_mut_ptr()), Some(&mut len)) }.is_ok();
    !(ok && len > 0 && buf[0] & 1 == 1)
}

pub fn set_autostart(on: bool) -> Result<()> {
    let cmd = if on { Some(format!("\"{}\"", std::env::current_exe()?.display())) } else { None };
    let key = if on {
        let mut key = HKEY::default();
        let (acc, opt) = (KEY_SET_VALUE, REG_OPTION_NON_VOLATILE);
        unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, PCWSTR::null(), opt, acc, None, &mut key, None) }.ok().map_err(|e| anyhow!("create registry key: {e}"))?;
        RegKey(key)
    } else {
        open_key(RUN_KEY, KEY_SET_VALUE)?
    };
    let res = if let Some(cmd) = cmd {
        let bytes: Vec<u8> = wide(&cmd).iter().flat_map(|u| u.to_le_bytes()).collect();
        unsafe { RegSetValueExW(key.0, VALUE_NAME, None, REG_SZ, Some(&bytes)) }.ok()
    } else {
        let _ = unsafe { RegDeleteValueW(key.0, VALUE_NAME) };
        Ok(())
    };
    drop(key);
    res.map_err(|e| anyhow!("write Run key: {e}"))?;
    if on && let Ok(key) = open_key(APPROVED_KEY, KEY_SET_VALUE) {
        let gone = unsafe { RegDeleteValueW(key.0, VALUE_NAME) };
        if gone.is_err() && gone != ERROR_FILE_NOT_FOUND {
            return Err(anyhow!("clear the startup switch: {gone:?}"));
        }
    }
    Ok(())
}
