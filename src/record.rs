pub use crate::recfmt::Settings;
use crate::convert::{Folders, PartFile, copy_atomic, rename_new, rename_unique, same_file};
use crate::mp4::{discard_first, recover, remove_stage};
use crate::privacy::Coverage;
use crate::anim::le24;
use crate::menu::{ScreenDc, make_dib};
use crate::settings::{PixExt, paint};
use anyhow::{Result, anyhow, bail};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::{self, *}};
use std::sync::{Arc, Once, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tiny_skia::{PathBuilder, Pixmap};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};
use windows::core::w;

const MAX_PIXELS: u64 = 8 * 1024 * 1024;
const QUEUED_PICTURES: usize = 4;
const CLICK_MS: u128 = 350;
const BORDER_MARGIN: i32 = 5;

type Picture = (Instant, Vec<u8>, Coverage);

pub struct Recorder {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    full: Arc<AtomicBool>,
    privacy: Arc<(AtomicUsize, std::sync::Mutex<crate::privacy::Settings>)>,
    grab: std::thread::Thread,
}

impl Recorder {
    pub fn set_paused(&self, on: bool) {
        self.paused.store(on, SeqCst);
        self.grab.unpark();
    }

    pub fn set_privacy(&self, settings: crate::privacy::Settings) {
        let mut slot = crate::par::lock(&self.privacy.1);
        if *slot != settings {
            *slot = settings;
            self.privacy.0.fetch_add(1, Release);
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, SeqCst);
        self.grab.unpark();
    }

    pub fn stop(self, discard: bool) -> Option<PathBuf> {
        self.request_stop();
        if !discard {
            return None;
        }
        let _guard = crate::par::lock(&KEEP_LOCK);
        let kept = kept_path(&self.path);
        let path = if missing(&self.path) && !missing(&kept) { kept } else { self.path.clone() };
        let _ = mark_discard(&path);
        Some(path)
    }

    pub fn reached_size_limit(&self) -> bool {
        self.full.load(SeqCst)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.request_stop();
    }
}

pub fn check_area(area: [i32; 4]) -> Result<()> {
    let [_, _, w, h] = area;
    if w < 16 || h < 16 {
        bail!("the region is too small to record");
    }
    if w as u64 * h as u64 > MAX_PIXELS || w > 4096 || h > 4096 {
        bail!("the region is too large to record");
    }
    Ok(())
}

pub fn start(area: [i32; 4], settings: Settings, privacy: crate::privacy::Settings, done: impl FnOnce(Result<PathBuf, String>) + Send + 'static) -> Result<Recorder> {
    check_area(area)?;
    let [_, _, w, h] = area;
    let work = recording_dir(std::env::var_os("LOCALAPPDATA"), true).map_err(|e| anyhow!("can't prepare the recording folder: {e}"))?;
    let path = work.join(format!("snipping-rec-{}-{}.{}.part", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()), settings.ext()));
    let lock = lock_recording(&path).map_err(|e| anyhow!("can't lock the recording file: {e}"))?;
    let pipeline = crate::recfmt::Pipeline::new(settings, (w as u32, h as u32), &path)?;
    let stop = Arc::new(AtomicBool::new(false));
    let full = Arc::new(AtomicBool::new(false));
    let unreadable = Arc::new(OnceLock::<String>::new());
    let (tx, rx) = mpsc::sync_channel::<Picture>(QUEUED_PICTURES);
    let (back, used) = mpsc::sync_channel::<Vec<u8>>(1);
    let queued = Arc::new(AtomicUsize::new(0));
    let enc_queued = queued.clone();

    let flag = stop.clone();
    let paused = Arc::new(AtomicBool::new(false));
    let pause_flag = paused.clone();
    let enc_unreadable = unreadable.clone();
    let privacy_shared = Arc::new((AtomicUsize::new(0), std::sync::Mutex::new(privacy)));
    let grab_privacy = privacy_shared.clone();
    let grabber = std::thread::Builder::new().name("snipping-rec-grab".into()).spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        let mut priv_gen = grab_privacy.0.load(Acquire);
        let init_privacy = crate::par::lock(&grab_privacy.1).clone();
        let mut grab = match Grabber::new(area, settings.pointer, &init_privacy) {
            Ok(g) => g,
            Err(e) => {
                let _ = unreadable.set(format!("the screen can't be captured ({e:#})"));
                return;
            }
        };
        let step = Duration::from_micros(1_000_000 / settings.grab_fps().max(1));
        let begin = Instant::now();
        let mut next = begin;
        let limit = Duration::from_secs(settings.max_secs as u64);
        let mut cut = Duration::ZERO;
        let mut paused_since: Option<Instant> = None;
        let (mut tried, mut taken) = (false, false);
        let paused_dt = |p: Option<Instant>| p.map_or(Duration::ZERO, |t| t.elapsed());
        while !flag.load(SeqCst) && begin.elapsed().saturating_sub(cut + paused_dt(paused_since)) < limit {
            if pause_flag.load(SeqCst) {
                paused_since.get_or_insert_with(Instant::now);
                while used.try_recv().is_ok() {}
                std::thread::park_timeout(Duration::from_secs(1));
                continue;
            }
            if let Some(t) = paused_since.take() {
                cut += t.elapsed();
                next = Instant::now();
            }
            let g = grab_privacy.0.load(Acquire);
            if g != priv_gen {
                grab.set_privacy(&crate::par::lock(&grab_privacy.1));
                priv_gen = g;
            }
            tried = true;
            if queued.load(SeqCst) < QUEUED_PICTURES
                && !flag.load(SeqCst)
                && let Some((px, coverage)) = grab.grab()
                && !flag.load(SeqCst)
                && grab_privacy.0.load(Acquire) == priv_gen
            {
                taken = true;
                let at = Instant::now().checked_sub(cut).unwrap_or(begin);
                queued.fetch_add(1, SeqCst);
                let buf = match used.try_recv() {
                    Ok(mut buf) if buf.len() == px.len() => {
                        buf.copy_from_slice(px);
                        buf
                    }
                    _ => px.to_vec(),
                };
                match tx.try_send((at, buf, coverage)) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                    Err(mpsc::TrySendError::Full(_)) => {
                        queued.fetch_sub(1, SeqCst);
                    }
                }
            }
            next += step;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now;
            }
        }
        if tried && !taken && !flag.load(SeqCst) {
            let _ = unreadable.set("the screen can't be captured".to_string());
        }
    });
    let grab = match grabber {
        Ok(g) => g.thread().clone(),
        Err(e) => {
            drop(pipeline);
            let _ = fs::remove_file(&path);
            return Err(e.into());
        }
    };

    let enc_path = path.clone();
    let (enc_stop, enc_full) = (stop.clone(), full.clone());
    let encoder = std::thread::Builder::new().name("snipping-rec-encode".into()).spawn(move || {
        crate::par::lower_priority();
        let (result, cut_short) = guarded(&enc_path, lock, || run_encoder(pipeline, rx, &back, &enc_queued, &enc_path, &enc_stop, &enc_full, &enc_unreadable));
        done(result);
        if let Some(why) = cut_short
            && missing(&discard_marker(&enc_path))
            && !crate::session::ending()
        {
            let text = format!("The recording stopped early because of an error. What was recorded until then is kept.\n\n{}", crate::sentence(&why));
            std::thread::spawn(move || crate::convert::message_box(&text));
        }
    });
    if let Err(e) = encoder {
        stop.store(true, SeqCst);
        grab.unpark();
        let _ = fs::remove_file(&path);
        return Err(e.into());
    }

    Ok(Recorder { path, stop, paused, full, privacy: privacy_shared, grab })
}

type RecordingOutcome = (Result<PathBuf, String>, Option<String>);

#[allow(clippy::too_many_arguments)]
fn run_encoder(
    mut pipeline: crate::recfmt::Pipeline,
    rx: mpsc::Receiver<Picture>,
    back: &mpsc::SyncSender<Vec<u8>>,
    queued: &AtomicUsize,
    path: &Path,
    stop: &AtomicBool,
    full: &AtomicBool,
    unreadable: &OnceLock<String>,
) -> RecordingOutcome {
    let mut failure = None;
    let (mut pictures, mut kept) = (false, false);
    while let Ok((at, mut bgra, coverage)) = rx.recv() {
        let _ = queued.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        pictures = true;
        let flow = pipeline.frame(at, &mut bgra, coverage);
        let _ = back.try_send(bgra);
        match flow {
            Ok(crate::recfmt::Flow::Continue) => kept = true,
            Ok(crate::recfmt::Flow::Full) => {
                full.store(true, Ordering::SeqCst);
                stop.store(true, Ordering::SeqCst);
                break;
            }
            Err(e) => {
                failure = Some(failure_text(&e));
                stop.store(true, Ordering::SeqCst);
                break;
            }
        }
    }
    drop(rx);
    match failure {
        Some(e) if kept => match finish_recording(pipeline, path) {
            Ok(path) => (Ok(path), Some(e)),
            Err(_) => (Err(e), None),
        },
        Some(e) => {
            drop(pipeline);
            (Err(e), None)
        }
        None if !pictures => {
            drop(pipeline);
            (Err(unreadable.get().cloned().unwrap_or_else(|| NOTHING_RECORDED.to_string())), None)
        }
        None => (finish_recording(pipeline, path).map_err(|e| failure_text(&e)), None),
    }
}

fn finish_recording(pipeline: crate::recfmt::Pipeline, path: &Path) -> Result<PathBuf> {
    pipeline.finish()?;
    Ok(keep(path).unwrap_or_else(|_| path.to_path_buf()))
}

pub(crate) const NOTHING_RECORDED: &str = "nothing was recorded";

fn guarded(path: &Path, lock: File, encode: impl FnOnce() -> RecordingOutcome) -> RecordingOutcome {
    let (result, warning) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(encode))
        .unwrap_or_else(|_| (Err("the recorder stopped unexpectedly".to_string()), None));
    let Err(error) = result else { return (result, warning) };
    if let Some(saved) = recover_locked_file(path, lock) {
        return (Ok(saved), Some(error));
    }
    (Err(error), warning)
}

fn failure_text(e: &anyhow::Error) -> String {
    match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()) {
        Some(io) => format!("the recording file can't be written: {io}"),
        None => format!("{e:#}"),
    }
}

pub fn ext_of(tmp: &Path) -> &'static str {
    let name = tmp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = name.strip_suffix(".part").unwrap_or(&name);
    if name.ends_with(".mp4") {
        "mp4"
    } else if name.ends_with(".webp") {
        "webp"
    } else {
        "gif"
    }
}

fn regular_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
}

fn recording_dir(local: Option<std::ffi::OsString>, create: bool) -> Result<PathBuf> {
    let local = local.map(PathBuf::from).filter(|d| d.is_absolute()).ok_or_else(|| anyhow!("no absolute Local AppData folder is available"))?;
    crate::shell_pkg::local_dir(&local, "tmp", create)
}

pub fn clean_stale() -> Vec<PathBuf> {
    let local = recording_dir(std::env::var_os("LOCALAPPDATA"), false).ok();
    let managed = local.clone();
    sweep_stale_dirs(local, &std::env::temp_dir(), |dir| sweep(dir, Some(dir) == managed.as_deref()))
}

fn sweep_stale_dirs(local: Option<PathBuf>, temp: &Path, mut scan: impl FnMut(&Path) -> Vec<PathBuf>) -> Vec<PathBuf> {
    let local = local.as_deref().filter(|dir| regular_dir(dir));
    let mut kept = local.map(&mut scan).unwrap_or_default();
    let same_dir = |d: &Path| d == temp || fs::canonicalize(d).ok().zip(fs::canonicalize(temp).ok()).is_some_and(|(a, b)| a == b);
    if regular_dir(temp) && !local.is_some_and(same_dir) {
        kept.extend(scan(temp));
    }
    kept
}

fn sweep(dir: &Path, managed: bool) -> Vec<PathBuf> {
    let own = std::process::id();
    let mut live = None;
    scan_orphans(dir, managed, |pid| {
        pid != own
            && live
                .get_or_insert_with(|| {
                    let name = std::env::current_exe().ok()?.file_name()?.to_os_string();
                    crate::shell_pkg::processes_named(&name).filter(|pids| pids.contains(&own))
                })
                .as_ref()
                .is_some_and(|l| !l.contains(&pid))
    })
}

static KEEP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn discard_marker(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".discard");
    PathBuf::from(name)
}

const DISCARD: &[u8] = b"Snipping discard v1";

fn mark_discard(path: &Path) -> io::Result<()> {
    write_marker(&discard_marker(path), |file| {
        file.write_all(DISCARD)?;
        file.sync_all()
    })
}

fn write_marker(marker: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    match File::create_new(marker) {
        Ok(mut file) => write(&mut file).inspect_err(|_| {
            drop(file);
            let _ = fs::remove_file(marker);
        }),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && valid_marker(marker) => Ok(()),
        Err(e) => Err(e),
    }
}

fn valid_marker(marker: &Path) -> bool {
    let Ok(file) = File::options().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(marker) else { return false };
    let mut bytes = Vec::new();
    file.metadata().is_ok_and(|m| m.is_file() && m.len() <= DISCARD.len() as u64 && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
        && file.take(DISCARD.len() as u64 + 1).read_to_end(&mut bytes).is_ok()
        && bytes.len() <= DISCARD.len()
        && bytes.iter().zip(DISCARD).all(|(byte, expected)| *byte == 0 || byte == expected)
}

fn erase_recording(path: &Path) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let original = name.strip_prefix("snipping-kept-").map(|n| path.with_file_name(format!("snipping-rec-{n}.part")));
    let part = original.as_deref().unwrap_or(path);
    let _lock = lock_recording(part)?;
    if ext_of(part) == "mp4" && (original.is_none() || missing(part)) {
        for extension in ["first", "frames", "prefix", "mux"] {
            remove_stage(&part.with_extension(extension))?;
        }
    }
    remove_stage(path)?;
    let marker = discard_marker(path);
    if valid_marker(&marker) {
        remove_stage(&marker)?;
    }
    Ok(())
}

pub fn discard(path: &Path) -> io::Result<()> {
    let marked = mark_discard(path);
    if let Err(error) = erase_recording(path) {
        if let Err(mark) = marked {
            return Err(io::Error::other(format!("{error}. Could not mark the file for deletion: {mark}. It may be recovered on restart")));
        }
        return Err(error);
    }
    Ok(())
}

fn scan_orphans(dir: &Path, managed: bool, mut orphaned: impl FnMut(u32) -> bool) -> Vec<PathBuf> {
    let mut kept = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return kept;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if managed && let Some(base) = name.strip_suffix(".discard") {
            if let Some((pid, TempKind::Recording | TempKind::Kept)) = rec_owner(base)
                && orphaned(pid) && valid_marker(&e.path())
            {
                let _ = erase_recording(&dir.join(base));
            }
            continue;
        }
        let Some((pid, kind)) = rec_owner(&name) else {
            continue;
        };
        if !e.file_type().is_ok_and(|t| t.is_file()) || !orphaned(pid) {
            continue;
        }
        let path = e.path();
        if !managed && matches!(kind, TempKind::Kept | TempKind::Recording) && valid_marker(&discard_marker(&path)) {
            continue;
        }
        if managed && !matches!(kind, TempKind::Estimate) {
            let marker = match kind {
                TempKind::Mp4Recovery | TempKind::RecoverLock => {
                    let part = path.with_extension("part");
                    if missing(&part) && !missing(&discard_marker(&kept_path(&part))) { continue; }
                    discard_marker(&part)
                }
                _ => discard_marker(&path),
            };
            if !missing(&marker) || missing(&path) {
                continue;
            }
        }
        match kind {
            TempKind::Kept => kept.push(path),
            TempKind::Estimate => {
                let _ = fs::remove_file(path);
            }
            TempKind::Recording => kept.extend(recover_file(&path)),
            TempKind::Mp4Recovery => {
                let original = path.with_extension("part");
                if let Ok(lock) = lock_recording(&original)
                    && fs::symlink_metadata(&original).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                {
                    if path.extension().is_some_and(|e| e == "first") {
                        kept.extend(recover_locked_file(&original, lock));
                    } else {
                        let _ = remove_stage(&path);
                    }
                }
            }
            TempKind::RecoverLock => {
                let original = path.with_extension("part");
                if fs::symlink_metadata(&original).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
                    let _ = lock_recording(&original);
                }
            }
        }
    }
    kept
}

enum TempKind {
    Kept,
    Estimate,
    Recording,
    Mp4Recovery,
    RecoverLock,
}

fn rec_owner(name: &str) -> Option<(u32, TempKind)> {
    let (kind, rest) = name.strip_prefix("snipping-")?.split_once('-')?;
    let (pid, rest) = rest.split_once('-')?;
    let (number, ext) = rest.split_once('.')?;
    if !pid.as_bytes().first()?.is_ascii_digit() || !number.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    let kind = match (kind, ext) {
        ("kept", "gif" | "webp" | "mp4") => TempKind::Kept,
        ("rec", "gif.part" | "webp.part" | "mp4.part") => TempKind::Recording,
        ("rec", "mp4.frames" | "mp4.prefix" | "mp4.mux" | "mp4.first") => TempKind::Mp4Recovery,
        ("rec", "gif.recover-lock" | "webp.recover-lock" | "mp4.recover-lock") => TempKind::RecoverLock,
        ("estimate", ext) if crate::convert::Kind::from_extension(ext).is_some_and(|kind| kind.ext() == ext) => TempKind::Estimate,
        _ => return None,
    };
    let number: u128 = number.parse().ok()?;
    if matches!(kind, TempKind::Estimate) && number > u128::from(u32::MAX) {
        return None;
    }
    Some((pid.parse().ok()?, kind))
}

fn lock_recording(path: &Path) -> io::Result<File> {
    let lock = path.with_extension("recover-lock");
    let open = |create_new: bool, delete_on_close: bool| {
        let flags = FILE_FLAG_OPEN_REPARSE_POINT.0 | if delete_on_close { FILE_FLAG_DELETE_ON_CLOSE.0 } else { 0 };
        fs::OpenOptions::new()
            .write(true)
            .create_new(create_new)
            .share_mode(0)
            .access_mode(GENERIC_WRITE.0 | DELETE.0)
            .custom_flags(flags)
            .open(&lock)
    };
    let (file, reused) = match open(true, true) {
        Ok(file) => (file, false),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&lock).is_ok_and(|m| m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 && m.len() == 0) =>
        {
            (open(false, false)?, true)
        }
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 || (reused && meta.len() != 0) {
        return Err(io::Error::other("invalid lock file"));
    }
    if reused {
        crate::convert::delete_on_close(&file, true)?;
    }
    Ok(file)
}

fn recover_file(path: &Path) -> Option<PathBuf> {
    recover_locked_file(path, lock_recording(path).ok()?)
}

fn recover_locked_file(path: &Path, _lock: File) -> Option<PathBuf> {
    let mp4 = ext_of(path) == "mp4";
    let recovered = if matches!(check_recording(path, true), Ok(true)) {
        if mp4 {
            discard_first(path);
        }
        Ok(true)
    } else if mp4 {
        recover(path, false)
    } else {
        Ok(false)
    };
    if matches!(recovered, Ok(true)) {
        return Some(keep(path).unwrap_or_else(|_| path.to_path_buf()));
    }
    if matches!(recovered, Ok(false)) && fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0) {
        let _ = fs::remove_file(path);
    }
    None
}

fn check_recording(path: &Path, repair: bool) -> io::Result<bool> {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let mut file = File::options().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("recording is not a regular file"));
    }
    let len = meta.len();
    let gif = name.ends_with(".gif.part");
    let end = if gif {
        match gif_finalized(&mut file, len) {
            Ok(true) => return Ok(true),
            result if !repair => return result,
            _ => {}
        }
        file.rewind()?;
        gif_prefix(BufReader::new(&mut file))?
    } else if name.ends_with(".webp.part") {
        let (complete, end) = scan_webp(&mut file, len, repair)?;
        if complete || !repair {
            return Ok(complete);
        }
        end
    } else if name.ends_with(".mp4.part") {
        return finalized_mp4(&mut file, len);
    } else {
        return Err(io::Error::other("unknown recording format"));
    };
    if end == 0 {
        return Ok(false);
    }
    file.rewind()?;
    let folders = Folders::default();
    let mut out = PartFile::new(path.to_path_buf(), Some(&folders));
    let copied = io::copy(&mut file.take(end), &mut out)?;
    if copied != end {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "recording changed during recovery"));
    }
    if gif {
        out.write_all(&[0x3b])?;
    } else {
        let size = u32::try_from(end - 8).map_err(io::Error::other)?;
        out.seek(SeekFrom::Start(4))?;
        out.write_all(&size.to_le_bytes())?;
    }
    let times = meta.modified().ok().map(|at| fs::FileTimes::new().set_modified(at));
    out.replace(times)?;
    Ok(true)
}

fn gif_prefix(mut source: impl std::io::BufRead) -> io::Result<u64> {
    use gif::streaming_decoder::{Block, Decoded, OutputBuffer, StreamingDecoder};
    let mut scan = StreamingDecoder::new();
    let (mut consumed, mut complete, mut stalled) = (0, 0, 0usize);
    loop {
        let input = source.fill_buf()?;
        if input.is_empty() {
            break;
        }
        let Ok((bytes, event)) = scan.update(input, &mut OutputBuffer::None) else {
            break;
        };
        if bytes == 0 {
            stalled += 1;
            if stalled > 32 {
                break;
            }
        } else {
            stalled = 0;
        }
        source.consume(bytes);
        consumed += bytes as u64;
        match event {
            Decoded::DataEnd => complete = consumed,
            Decoded::BlockStart(Block::Trailer) => break,
            _ => {}
        }
    }
    Ok(complete)
}

struct RiffChunk {
    kind: [u8; 4],
    size: u64,
    body: u64,
    next: u64,
}

struct WebpReader<'a> {
    file: io::BufReader<&'a mut File>,
    offset: u64,
}

impl WebpReader<'_> {
    fn read_at<const N: usize>(&mut self, at: u64) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        let skip = at.checked_sub(self.offset).and_then(|bytes| i64::try_from(bytes).ok())
            .ok_or_else(|| io::Error::other("invalid WebP chunk order"))?;
        self.file.seek_relative(skip)?;
        self.file.read_exact(&mut bytes)?;
        self.offset = at + N as u64;
        Ok(bytes)
    }
}

fn riff_chunk(file: &mut WebpReader<'_>, at: u64, end: u64) -> io::Result<Option<RiffChunk>> {
    if end.saturating_sub(at) < 8 {
        return Ok(None);
    }
    let tag = file.read_at::<8>(at)?;
    let size = u64::from(u32::from_le_bytes([tag[4], tag[5], tag[6], tag[7]]));
    let body = at + 8;
    Ok((size + size % 2 <= end - body).then(|| RiffChunk {
        kind: [tag[0], tag[1], tag[2], tag[3]], size, body, next: body + size + size % 2,
    }))
}

fn webp_picture_header(file: &mut WebpReader<'_>, chunk: &RiffChunk) -> io::Result<Option<(u32, u32)>> {
    let lossy = &chunk.kind == b"VP8 ";
    if chunk.size <= if lossy { 10 } else { 5 } {
        return Ok(None);
    }
    let bytes = if lossy { file.read_at::<10>(chunk.body)?.to_vec() } else { file.read_at::<5>(chunk.body)?.to_vec() };
    Ok(crate::anim::webp_picture_size(&bytes, lossy).filter(|&(w, h)| w != 0 && h != 0))
}

fn webp_frame(file: &mut WebpReader<'_>, chunk: &RiffChunk, (canvas_w, canvas_h): (u32, u32)) -> io::Result<bool> {
    if chunk.size < 16 {
        return Ok(false);
    }
    let header = file.read_at::<16>(chunk.body)?;
    let (x, y) = (2 * le24(&header, 0), 2 * le24(&header, 3));
    let (w, h) = (le24(&header, 6) + 1, le24(&header, 9) + 1);
    if x + w > canvas_w || y + h > canvas_h {
        return Ok(false);
    }
    let (mut at, end) = (chunk.body + 16, chunk.body + chunk.size);
    let mut picture = false;
    while at < end {
        let Some(sub) = riff_chunk(file, at, end)? else { return Ok(false) };
        if matches!(&sub.kind, b"VP8 " | b"VP8L") {
            if picture || webp_picture_header(file, &sub)? != Some((w, h)) {
                return Ok(false);
            }
            picture = true;
        }
        at = sub.next;
    }
    Ok(picture)
}

fn scan_webp(file: &mut File, len: u64, recover_partial: bool) -> io::Result<(bool, u64)> {
    if len < 20 {
        return Ok((false, 0));
    }
    file.rewind()?;
    let file = &mut WebpReader { file: io::BufReader::with_capacity(4096, file), offset: 0 };
    let header = file.read_at::<12>(0)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WEBP" {
        return Ok((false, 0));
    }
    let declared = u64::from(u32::from_le_bytes([header[4], header[5], header[6], header[7]])) + 8;
    if declared != len && !recover_partial {
        return Ok((false, 0));
    }
    let (mut at, mut last_frame) = (12, 0);
    let (mut canvas, mut animated, mut anim_header, mut still) = (None, false, false, false);
    while at < len {
        let Some(chunk) = riff_chunk(file, at, len)? else { break };
        match &chunk.kind {
            b"VP8X" if at == 12 && chunk.size == 10 => {
                let extended = file.read_at::<10>(chunk.body)?;
                animated = extended[0] & 2 != 0;
                canvas = Some((le24(&extended, 4) + 1, le24(&extended, 7) + 1));
            }
            b"ANIM" if animated && !anim_header && chunk.size == 6 => anim_header = true,
            b"ANMF" if anim_header => {
                let Some(size) = canvas else { break };
                if !webp_frame(file, &chunk, size)? {
                    break;
                }
                last_frame = chunk.next;
            }
            b"VP8 " | b"VP8L" if !animated && !still => {
                let Some(picture) = webp_picture_header(file, &chunk)? else { break };
                if canvas.is_some_and(|size| size != picture) {
                    break;
                }
                still = true;
            }
            b"VP8X" | b"ANIM" | b"ANMF" | b"VP8 " | b"VP8L" => break,
            _ => {}
        }
        at = chunk.next;
    }
    Ok((declared == len && at == len && (still || last_frame != 0), last_frame))
}

fn gif_finalized(f: &mut File, len: u64) -> io::Result<bool> {
    if len < 14 {
        return Ok(false);
    }
    f.seek(SeekFrom::End(-1))?;
    let mut trailer = [0; 1];
    f.read_exact(&mut trailer)?;
    if trailer != [0x3b] {
        return Ok(false);
    }
    f.rewind()?;
    let mut options = gif::DecodeOptions::new();
    options.skip_frame_decoding(true);
    let mut reader = options.read_info(f).map_err(io::Error::other)?;
    let mut seen_frame = false;
    while reader.next_frame_info().map_err(io::Error::other)?.is_some() {
        seen_frame = true;
    }
    Ok(seen_frame)
}

const MP4_BOX_LIMIT: usize = 1024;

pub(crate) struct Mp4Box {
    pub(crate) kind: [u8; 4],
    pub(crate) body: u64,
    pub(crate) end: u64,
    pub(crate) to_eof: bool,
}

pub(crate) fn read_mp4_box(at: u64, end: u64, read: &mut impl FnMut(u64, &mut [u8]) -> io::Result<()>) -> io::Result<Option<Mp4Box>> {
    let remaining = end.saturating_sub(at);
    if remaining < 8 {
        return Ok(None);
    }
    let mut header = [0; 8];
    read(at, &mut header)?;
    let size_field = u32::from_be_bytes(header[..4].try_into().unwrap());
    let (size, header_len) = match size_field {
        0 => (remaining, 8),
        1 if remaining >= 16 => {
            let mut large = [0; 8];
            read(at + 8, &mut large)?;
            (u64::from_be_bytes(large), 16)
        }
        n => (u64::from(n), 8),
    };
    Ok((size >= header_len && size <= remaining).then(|| Mp4Box {
        kind: header[4..].try_into().unwrap(),
        body: at + header_len,
        end: at + size,
        to_eof: size_field == 0,
    }))
}

fn mp4_has_video(read: &mut impl FnMut(u64, &mut [u8]) -> io::Result<()>, mut at: u64, end: u64, path: &[[u8; 4]], budget: &mut usize) -> io::Result<bool> {
    let Some((kind, rest)) = path.split_first() else {
        if end - at < 24 {
            return Ok(false);
        }
        let mut handler = [0; 4];
        read(at + 8, &mut handler)?;
        return Ok(&handler == b"vide");
    };
    while at < end {
        *budget = budget.checked_sub(1).ok_or_else(|| io::Error::other("too many MP4 movie boxes to check"))?;
        let Some(part) = read_mp4_box(at, end, read)? else { return Ok(false) };
        if &part.kind == kind && mp4_has_video(read, part.body, part.end, rest, budget)? {
            return Ok(true);
        }
        at = part.end;
    }
    Ok(false)
}

pub(crate) fn mp4_movie_has_video(f: &mut File, start: u64, end: u64) -> io::Result<bool> {
    let mut budget = MP4_BOX_LIMIT;
    mp4_has_video(&mut mp4_file_reader(f), start, end, &[*b"trak", *b"mdia", *b"hdlr"], &mut budget)
}

pub(crate) fn mp4_file_reader(f: &mut File) -> impl FnMut(u64, &mut [u8]) -> io::Result<()> + '_ {
    let mut file = BufReader::new(f);
    let mut position = None;
    move |at, bytes| {
        if let Some(skip) = position.and_then(|at_position| at.checked_sub(at_position)).filter(|&n| n <= file.buffer().len() as u64) {
            file.consume(skip as usize);
        } else {
            file.seek(SeekFrom::Start(at))?;
        }
        file.read_exact(bytes)?;
        position = Some(at + bytes.len() as u64);
        Ok(())
    }
}

fn finalized_mp4(f: &mut File, len: u64) -> io::Result<bool> {
    let mut read = mp4_file_reader(f);
    let (mut at, mut has_type, mut has_video, mut has_media) = (0, false, false, false);
    let mut movie_budget = MP4_BOX_LIMIT;
    for _ in 0..MP4_BOX_LIMIT {
        let Some(part) = read_mp4_box(at, len, &mut read)? else { return Ok(false) };
        if &part.kind == b"moof" {
            return Ok(false);
        }
        if part.end > part.body {
            match &part.kind {
                b"ftyp" => has_type = true,
                b"moov" if !has_video => has_video = mp4_has_video(&mut read, part.body, part.end, &[*b"trak", *b"mdia", *b"hdlr"], &mut movie_budget)?,
                b"mdat" => has_media = true,
                _ => {}
            }
        }
        at = part.end;
        if at == len {
            return Ok(has_type && has_video && has_media);
        }
    }
    Err(io::Error::other("too many MP4 boxes to check"))
}

const REC_WAIT: Duration = Duration::from_millis(40);

struct Grabber {
    dc: ScreenDc,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut c_void,
    area: [i32; 4],
    buf_len: usize,
    pointer: u8,
    last_press: Option<Instant>,
    privacy: Option<crate::privacy::Scanner>,
    wgc: Option<crate::wgc::Compositor>,
    wgc_failed: bool,
    cursor_hotspot: Option<(isize, i32, i32)>,
}

impl Grabber {
    fn new(area: [i32; 4], pointer: u8, privacy: &crate::privacy::Settings) -> Result<Self> {
        if area[2] <= 0 || area[3] <= 0 {
            bail!("recording area has no size");
        }
        let buf_len = (area[2] as usize).checked_mul(area[3] as usize).and_then(|n| n.checked_mul(4)).ok_or_else(|| anyhow!("recording area too large"))?;
        let dc = ScreenDc::new().map_err(anyhow::Error::msg)?;
        let (bmp, bits) = make_dib(dc.mem, area[2], area[3]).ok_or_else(|| anyhow!("CreateDIBSection failed"))?;
        let old = unsafe { SelectObject(dc.mem, HGDIOBJ(bmp.0)) };
        if old.is_invalid() {
            unsafe { let _ = DeleteObject(HGDIOBJ(bmp.0)); }
            bail!("couldn't select the recording bitmap");
        }
        Ok(Self { dc, bmp, old, bits, area, buf_len, pointer, last_press: None, privacy: crate::privacy::Scanner::new(privacy), wgc: None, wgc_failed: false, cursor_hotspot: None })
    }

    fn set_privacy(&mut self, privacy: &crate::privacy::Settings) {
        if !privacy.active() {
            self.privacy = None;
            self.wgc = None;
        } else if let Some(scan) = self.privacy.as_mut() {
            scan.update(privacy);
        } else {
            self.privacy = crate::privacy::Scanner::new(privacy);
        }
    }

    fn grab(&mut self) -> Option<(&[u8], Coverage)> {
        let [x, y, w, h] = self.area;
        unsafe {
            let (mem, screen) = (self.dc.mem, self.dc.screen);
            let blit = || crate::capture::copy_bitmap(mem, screen, self.area).is_ok();
            if self.privacy.is_some() && self.wgc.is_none() && !self.wgc_failed {
                self.wgc = crate::wgc::Compositor::new();
                self.wgc_failed = self.wgc.is_none();
            }
            let mut lost = false;
            let coverage = match (self.privacy.as_mut(), self.wgc.as_mut()) {
                (Some(scan), Some(wgc)) => {
                    let px = std::slice::from_raw_parts_mut(self.bits as *mut u8, self.buf_len);
                    if wgc.compose(scan, self.area, None, REC_WAIT, px) {
                        scan.remember(self.area);
                        Some(Coverage::Masked)
                    } else {
                        lost = wgc.lost();
                        scan.run(mem, self.area, None, blit)
                    }
                }
                (Some(scan), None) => scan.run(mem, self.area, None, blit),
                (None, _) => blit().then_some(Coverage::Clear),
            };
            if lost {
                self.wgc = None;
            }
            let coverage = coverage?;
            let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
            if self.pointer >= 1 && GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & CURSOR_SHOWING.0 != 0 {
                let cx = ci.ptScreenPos.x.saturating_sub(x);
                let cy = ci.ptScreenPos.y.saturating_sub(y);
                if self.pointer >= 2 {
                    let down = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|k| GetAsyncKeyState(k.0 as i32) as u16 & 0x8000 != 0);
                    if down {
                        self.last_press = Some(Instant::now());
                    }
                    if let Some(t) = self.last_press {
                        let age = t.elapsed().as_millis();
                        if age < CLICK_MS {
                            let buf = std::slice::from_raw_parts_mut(self.bits as *mut u8, self.buf_len);
                            highlight(buf, w as usize, h as usize, cx, cy, 1.0 - age as f32 / CLICK_MS as f32);
                        }
                    }
                }
                let icon = HICON(ci.hCursor.0);
                let key = ci.hCursor.0 as isize;
                let hotspot = match self.cursor_hotspot {
                    Some((k, hx, hy)) if k == key => Some((hx, hy)),
                    _ => {
                        let mut info = ICONINFO::default();
                        if GetIconInfo(icon, &mut info).is_ok() {
                            if !info.hbmMask.is_invalid() {
                                let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
                            }
                            if !info.hbmColor.is_invalid() {
                                let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
                            }
                            let h = (info.xHotspot as i32, info.yHotspot as i32);
                            self.cursor_hotspot = Some((key, h.0, h.1));
                            Some(h)
                        } else {
                            None
                        }
                    }
                };
                if let Some((hx, hy)) = hotspot {
                    let (px, py) = (cx.saturating_sub(hx), cy.saturating_sub(hy));
                    let _ = DrawIconEx(self.dc.mem, px, py, icon, 0, 0, 0, None, DI_NORMAL);
                    if !GdiFlush().as_bool() {
                        return None;
                    }
                }
            }
            Some((std::slice::from_raw_parts(self.bits as *const u8, self.buf_len), coverage))
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc.mem, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bmp.0));
        }
    }
}

fn highlight(buf: &mut [u8], w: usize, h: usize, cx: i32, cy: i32, strength: f32) {
    const R: i32 = 22;
    let (x0, x1) = (cx.saturating_sub(R).max(0), cx.saturating_add(R + 1).min(w as i32));
    let (y0, y1) = (cy.saturating_sub(R).max(0), cy.saturating_add(R + 1).min(h as i32));
    for y in y0..y1 {
        for x in x0..x1 {
            let d = (((x - cx).pow(2) + (y - cy).pow(2)) as f32).sqrt();
            if d > R as f32 + 0.5 {
                continue;
            }
            let a = if d > R as f32 - 2.5 { 0.85 } else { 0.38 } * strength;
            let i = (y as usize * w + x as usize) * 4;
            for (c, tint) in [(0usize, 20.0f32), (1, 205.0), (2, 255.0)] {
                buf[i + c] = (buf[i + c] as f32 * (1.0 - a) + tint * a) as u8;
            }
        }
    }
}

pub enum SaveDestination {
    Chosen { path: PathBuf, overwrite: bool },
    Automatic(PathBuf),
}

impl SaveDestination {
    pub fn automatic(dir: &Path, stem: &str, ext: &str) -> io::Result<Self> {
        crate::convert::prepare_output_path(dir, stem, ext).map(Self::Automatic)
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Chosen { path, .. } | Self::Automatic(path) => path,
        }
    }

    fn publish(&self, from: &Path) -> io::Result<PathBuf> {
        match self {
            Self::Chosen { path, overwrite: true } => std::fs::rename(from, path).map(|()| path.clone()),
            Self::Chosen { path, overwrite: false } => rename_new(from, path).map(|()| path.clone()),
            Self::Automatic(path) => rename_unique(from, path),
        }
    }
}

pub fn move_file(rec: &mut PathBuf, to: &SaveDestination) -> std::io::Result<PathBuf> {
    let meta = fs::symlink_metadata(&*rec)?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "recording source is not a regular file"));
    }
    match to.publish(rec) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists || matches!(to, SaveDestination::Chosen { overwrite: true, .. }) => copy_file(rec, to),
        result => result,
    }
}

fn copy_file(rec: &mut PathBuf, to: &SaveDestination) -> std::io::Result<PathBuf> {
    if let Ok(kept) = keep(rec) {
        *rec = kept;
    }
    let source = File::options().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(&*rec)?;
    let meta = source.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "recording source is not a regular file"));
    }
    let saved = copy_atomic(source, to.path(), |part| to.publish(part))?;
    if !same_file(rec, &saved)
        && let Err(error) = fs::remove_file(&*rec)
        && error.kind() != io::ErrorKind::NotFound
        && let Err(mark) = mark_discard(rec)
        && !crate::session::ending()
    {
        let text = format!("Recording saved to {}.\n\nCould not remove the temporary file ({error}) or mark it for cleanup ({mark}). It may be recovered again:\n\n{}", saved.display(), rec.display());
        std::thread::spawn(move || crate::convert::message_box(&text));
    }
    Ok(saved)
}

fn kept_path(rec: &Path) -> PathBuf {
    let name = rec.file_name().unwrap_or_default().to_string_lossy();
    rec.with_file_name(format!("snipping-kept-{}", name.trim_start_matches("snipping-rec-").trim_end_matches(".part")))
}

pub fn keep(rec: &Path) -> std::io::Result<PathBuf> {
    let _guard = crate::par::lock(&KEEP_LOCK);
    if rec.file_name().is_some_and(|n| n.to_string_lossy().starts_with("snipping-kept-")) || !missing(&discard_marker(rec)) {
        return Ok(rec.to_path_buf());
    }
    let kept = kept_path(rec);
    rename_new(rec, &kept).map(|()| kept)
}

pub struct Border {
    hwnd: HWND,
    margin: i32,
    rgb: [u8; 3],
    editable: bool,
}

const HANDLE_MARGIN: i32 = 14;

type BorderHook = fn(u32, HWND) -> bool;

thread_local! {
    static BORDER_HOOK: std::cell::Cell<Option<BorderHook>> = const { std::cell::Cell::new(None) };
}

pub fn set_border_hook(hook: BorderHook) {
    BORDER_HOOK.with(|h| h.set(Some(hook)));
}

unsafe extern "system" fn border_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let for_hook = match msg {
        WM_CAPTURECHANGED => lparam.0 != hwnd.0 as isize,
        _ => matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE | WM_SETCURSOR),
    };
    if for_hook
        && let Some(hook) = BORDER_HOOK.with(|h| h.get())
        && std::panic::catch_unwind(|| hook(msg, hwnd)).unwrap_or(false)
    {
        return LRESULT(if msg == WM_SETCURSOR { 1 } else { 0 });
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

impl Border {
    pub fn new(area: [i32; 4], rgb: [u8; 3]) -> Option<Self> {
        Self::make(area, rgb, false)
    }

    pub fn editable(area: [i32; 4], rgb: [u8; 3]) -> Option<Self> {
        Self::make(area, rgb, true)
    }

    pub fn move_to(&self, area: [i32; 4]) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, area[0] - self.margin, area[1] - self.margin, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    pub fn set_area(&self, area: [i32; 4]) {
        self.draw(area);
    }

    fn make(area: [i32; 4], rgb: [u8; 3], editable: bool) -> Option<Self> {
        static ONCE: Once = Once::new();
        let hinst = crate::menu::register_class(&ONCE, w!("SnippingRecBorder"), Some(border_proc), None, false)?;
        let base = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        let style = if editable { base } else { base | WS_EX_TRANSPARENT };
        let hwnd = unsafe { CreateWindowExW(style, w!("SnippingRecBorder"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None) }.ok()?;
        let border = Self { hwnd, margin: if editable { HANDLE_MARGIN } else { BORDER_MARGIN }, rgb, editable };
        border.draw(area)?;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        Some(border)
    }

    fn draw(&self, area: [i32; 4]) -> Option<()> {
        let m = self.margin;
        let (ww, wh) = (area[2].checked_add(2 * m)?, area[3].checked_add(2 * m)?);
        if ww <= 0 || wh <= 0 {
            return None;
        }
        let mut pix = Pixmap::new(ww as u32, wh as u32)?;
        if self.editable {
            pix.fill(tiny_skia::Color::from_rgba8(0, 0, 0, 1));
        }
        let (lx, ly, lw, lh) = ((m - 3) as f32, (m - 3) as f32, (area[2] + 6) as f32, (area[3] + 6) as f32);
        let ring = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(lx, ly, lw, lh)?);
        let p = paint(self.rgb, 255);
        pix.stroke_p(&ring, &p, 2.0);
        if self.editable {
            let fill = paint([255, 255, 255], 255);
            let (xs, ys) = ([lx, lx + lw / 2.0, lx + lw], [ly, ly + lh / 2.0, ly + lh]);
            for (i, &x) in xs.iter().enumerate() {
                for (j, &y) in ys.iter().enumerate() {
                    if i == 1 && j == 1 {
                        continue;
                    }
                    let Some(dot) = PathBuilder::from_circle(x, y, 5.0) else {
                        continue;
                    };
                    pix.fill_p(&dot, &fill);
                    pix.stroke_p(&dot, &p, 2.0);
                }
            }
        }
        let pos = POINT { x: area[0] - m, y: area[1] - m };
        let size = SIZE { cx: ww, cy: wh };
        crate::menu::LayeredDib::new(ww, wh)?.present(self.hwnd, &pix, 255, Some((pos, size)));
        Some(())
    }
}

impl Drop for Border {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
