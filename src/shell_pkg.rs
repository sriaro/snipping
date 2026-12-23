use crate::config::reg_string;
use crate::convert::write_atomic;
use crate::par::lock;
use crate::shell_menu::{extensions, package_took_over, wants_modern};
use crate::{app_convert, hand_to_running, wide};
use anyhow::anyhow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::marker::PhantomData;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::{self, *}};
use std::time::{Duration, Instant};
use windows::Management::Deployment::*;
use windows::Win32::Foundation::*;
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TokenElevationType, TokenElevationTypeFull};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows::Win32::System::{Com::*, Diagnostics::ToolHelp::*, Registry::*, Threading::*};
use windows::Win32::UI::{Shell::*, WindowsAndMessaging::*};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface};
use windows::core::{PCWSTR, PWSTR, Ref, Result as WinResult, implement};

#[path = "shell_assets.rs"]
mod shell_assets;

mod bundled_assets {
    include!(concat!(env!("OUT_DIR"), "/shell_asset_data.rs"));
    pub const PRI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shell_resources.pri"));
}

const CLSID: GUID = GUID::from_u128(0x6f1f805f_ad7e_486e_acae_68ee86991e81);
const CLSID_TEXT: &str = "6F1F805F-AD7E-486E-ACAE-68EE86991E81";
const PACKAGE: &str = shell_assets::PACKAGE;
const PUBLISHER_ID: &str = "zm1q71sg4b3ye";
const PACKAGE_FAMILY: &str = "Snipping.ShellExtension_zm1q71sg4b3ye";
const MANIFEST_VERSION: u32 = 5;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Root,
    Convert,
    Record,
    Capture,
}

static LIVE: AtomicU32 = AtomicU32::new(0);
static LOCKS: AtomicU32 = AtomicU32::new(0);

#[implement(IExplorerCommand)]
struct Command<'a> {
    kind: Kind,
    _no_dyn: PhantomData<&'a ()>,
}

impl Command<'static> {
    fn create(kind: Kind) -> IExplorerCommand {
        LIVE.fetch_add(1, Relaxed);
        CREATED.fetch_add(1, Relaxed);
        Command { kind, _no_dyn: PhantomData }.into()
    }
}

impl<'a> Drop for Command<'a> {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Relaxed);
    }
}

fn fs_path(item: &IShellItem) -> Option<PathBuf> {
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.as_ptr() as *const _));
        Some(path)
    }
}

fn paths_of(items: Option<&IShellItemArray>) -> Vec<PathBuf> {
    let Some(items) = items else {
        return Vec::new();
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(limit) = items.GetCount() else {
            crate::convert::message_box("Could not read the Explorer selection. Select the files again.");
            return out;
        };
        if limit as usize > crate::convert_ui::MAX_FILES {
            crate::convert::message_box(&format!("Select at most {} files at a time.", crate::convert_ui::MAX_FILES));
            return out;
        }
        for i in 0..limit {
            let Some(path) = items.GetItemAt(i).ok().and_then(|item| fs_path(&item)) else {
                crate::convert::message_box("Could not read all selected paths. No files were added. Select local files and try again.");
                return Vec::new();
            };
            out.push(path);
        }
    }
    out
}

fn on_folder(items: Option<&IShellItemArray>) -> bool {
    let first = items.and_then(|a| unsafe { a.GetCount().ok().filter(|&n| n > 0).and_then(|_| a.GetItemAt(0).ok()) });
    first.is_none_or(|item| fs_path(&item).is_none_or(|p| p.is_dir()))
}

const MAX_COMMAND_LINE: usize = 30_000;

fn dup(s: &str) -> WinResult<PWSTR> {
    let w = wide(s);
    unsafe { SHStrDupW(PCWSTR(w.as_ptr())) }
}

#[allow(non_snake_case)]
impl<'a> IExplorerCommand_Impl for Command_Impl<'a> {
    fn GetTitle(&self, _items: Ref<IShellItemArray>) -> WinResult<PWSTR> {
        dup(match self.kind {
            Kind::Root => "Snipping",
            Kind::Convert => "Convert\u{2026}",
            Kind::Record => "Record screen\u{2026}",
            Kind::Capture => "Capture screen",
        })
    }

    fn GetIcon(&self, _items: Ref<IShellItemArray>) -> WinResult<PWSTR> {
        match (self.kind, std::env::current_exe()) {
            (Kind::Root, Ok(exe)) => dup(&format!("{},-1", exe.display())),
            _ => Err(E_NOTIMPL.into()),
        }
    }

    fn GetToolTip(&self, _items: Ref<IShellItemArray>) -> WinResult<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> WinResult<GUID> {
        Err(E_NOTIMPL.into())
    }

    fn GetState(&self, items: Ref<IShellItemArray>, _slow: BOOL) -> WinResult<u32> {
        let hidden = match self.kind {
            Kind::Convert => on_folder(items.as_ref()),
            Kind::Capture => !on_folder(items.as_ref()),
            Kind::Root | Kind::Record => false,
        };
        Ok(if hidden { ECS_HIDDEN.0 } else { ECS_ENABLED.0 } as u32)
    }

    fn Invoke(&self, items: Ref<IShellItemArray>, _ctx: Ref<IBindCtx>) -> WinResult<()> {
        let Ok(exe) = std::env::current_exe() else {
            return Err(E_NOTIMPL.into());
        };
        let mut args: Vec<OsString> = Vec::new();
        match self.kind {
            Kind::Convert => {
                let files = paths_of(items.as_ref());
                let Some(first) = files.first() else {
                    return Ok(());
                };
                let body = files.iter().map(|f| app_convert::request_line(f.as_os_str())).collect::<Vec<_>>().join("\n");
                if hand_to_running(&body) {
                    return Ok(());
                }
                args.push("--convert-ui".into());
                let cost = |p: &Path| p.as_os_str().len() + 3;
                let total = cost(&exe) + "--convert-ui".len() + 1 + files.iter().map(|f| cost(f)).sum::<usize>();
                if total <= MAX_COMMAND_LINE {
                    args.extend(files.iter().map(|f| f.as_os_str().to_owned()));
                } else {
                    app_convert::queue_request(&app_convert::requests_dir(), &body)?;
                    args.push(first.as_os_str().to_owned());
                }
            }
            Kind::Record | Kind::Capture => {
                let command = if self.kind == Kind::Record { "--record" } else { "--capture" };
                if hand_to_running(command) {
                    return Ok(());
                }
                args.push(command.into());
            }
            Kind::Root => return Ok(()),
        }
        spawn_outside_package(&exe, &args)?;
        Ok(())
    }

    fn GetFlags(&self) -> WinResult<u32> {
        Ok(if self.kind == Kind::Root { ECF_HASSUBCOMMANDS.0 as u32 } else { 0 })
    }

    fn EnumSubCommands(&self) -> WinResult<IEnumExplorerCommand> {
        if self.kind != Kind::Root {
            return Err(E_NOTIMPL.into());
        }
        let items = vec![Command::create(Kind::Convert), Command::create(Kind::Capture), Command::create(Kind::Record)];
        Ok(Sub::<'static> { items, at: AtomicUsize::new(0), _no_dyn: PhantomData }.into())
    }
}

#[implement(IEnumExplorerCommand)]
struct Sub<'a> {
    items: Vec<IExplorerCommand>,
    at: AtomicUsize,
    _no_dyn: PhantomData<&'a ()>,
}

#[allow(non_snake_case)]
impl<'a> IEnumExplorerCommand_Impl for Sub_Impl<'a> {
    fn Next(&self, celt: u32, out: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if !fetched.is_null() {
            unsafe { *fetched = 0 };
        }
        if celt > 1 && fetched.is_null() {
            return E_INVALIDARG;
        }
        if celt > 0 && out.is_null() {
            return E_POINTER;
        }
        let mut n = 0u32;
        while n < celt {
            let Ok(at) = self.at.try_update(SeqCst, SeqCst, |at| (at < self.items.len()).then_some(at + 1)) else {
                break;
            };
            unsafe { out.add(n as usize).write(Some(self.items[at].clone())) };
            n += 1;
        }
        if !fetched.is_null() {
            unsafe { *fetched = n };
        }
        if n == celt { S_OK } else { S_FALSE }
    }

    fn Skip(&self, celt: u32) -> WinResult<()> {
        let next = |at: usize| Some(at.saturating_add(celt as usize).min(self.items.len()));
        let _ = self.at.try_update(SeqCst, SeqCst, next);
        Ok(())
    }

    fn Reset(&self) -> WinResult<()> {
        self.at.store(0, SeqCst);
        Ok(())
    }

    fn Clone(&self) -> WinResult<IEnumExplorerCommand> {
        Ok(Sub::<'static> { items: self.items.clone(), at: AtomicUsize::new(self.at.load(SeqCst)), _no_dyn: PhantomData }.into())
    }
}

#[implement(IClassFactory)]
struct Factory<'a>(PhantomData<&'a ()>);

#[allow(non_snake_case)]
impl<'a> IClassFactory_Impl for Factory_Impl<'a> {
    fn CreateInstance(&self, outer: Ref<IUnknown>, iid: *const GUID, out: *mut *mut core::ffi::c_void) -> WinResult<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *out = null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let requested = unsafe { *iid };
        if requested != IUnknown::IID && requested != IExplorerCommand::IID {
            return Err(E_NOINTERFACE.into());
        }
        unsafe { Command::create(Kind::Root).query(iid, out).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> WinResult<()> {
        if lock.as_bool() {
            LOCKS.fetch_add(1, SeqCst);
        } else {
            let _ = LOCKS.try_update(SeqCst, SeqCst, |n| n.checked_sub(1));
        }
        Ok(())
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct ServerHost {
    cookie: Option<u32>,
    _factory: IClassFactory,
}

impl ServerHost {
    fn start(clsid: &GUID) -> anyhow::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let factory: IClassFactory = Factory::<'static>(PhantomData).into();
        match unsafe { CoRegisterClassObject(clsid, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE) } {
            Ok(cookie) => Ok(Self { cookie: Some(cookie), _factory: factory }),
            Err(e) => {
                unsafe { CoUninitialize() };
                Err(e.into())
            }
        }
    }
}

impl ServerHost {
    fn revoke(&mut self) {
        if let Some(cookie) = self.cookie.take() {
            unsafe {
                let _ = CoRevokeClassObject(cookie);
            }
        }
    }
}

impl Drop for ServerHost {
    fn drop(&mut self) {
        self.revoke();
        unsafe { CoUninitialize() };
    }
}

static CREATED: AtomicU32 = AtomicU32::new(0);

const SERVER_IDLE: Duration = Duration::from_secs(1);
const SERVER_UNUSED: Duration = Duration::from_secs(600);
const SERVER_DRAIN: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq)]
enum ServerStep {
    Serve,
    Revoke,
    Exit,
}

struct ServerClock {
    quiet_since: Instant,
    used_at: Instant,
    seen: u32,
    revoked_at: Option<Instant>,
}

impl ServerClock {
    fn new(now: Instant, created: u32) -> Self {
        Self { quiet_since: now, used_at: now, seen: created, revoked_at: None }
    }

    fn step(&mut self, now: Instant, created: u32, busy: bool) -> ServerStep {
        if created != self.seen {
            (self.seen, self.used_at) = (created, now);
        }
        if busy {
            self.quiet_since = now;
        }
        match self.revoked_at {
            None if now.duration_since(self.quiet_since) >= SERVER_IDLE || now.duration_since(self.used_at) >= SERVER_UNUSED => {
                self.revoked_at = Some(now);
                ServerStep::Revoke
            }
            Some(at) if !busy || now.duration_since(at) >= SERVER_DRAIN => ServerStep::Exit,
            _ => ServerStep::Serve,
        }
    }
}

pub fn serve() -> anyhow::Result<()> {
    let mut host = ServerHost::start(&CLSID)?;
    let mut clock = ServerClock::new(Instant::now(), CREATED.load(Ordering::SeqCst));
    loop {
        let busy = LIVE.load(Ordering::SeqCst) + LOCKS.load(Ordering::SeqCst) > 0;
        match clock.step(Instant::now(), CREATED.load(Ordering::SeqCst), busy) {
            ServerStep::Revoke => host.revoke(),
            ServerStep::Exit => return Ok(()),
            ServerStep::Serve => {}
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn push_quoted(line: &mut Vec<u16>, arg: &OsStr) {
    let (quote, slash) = (b'"' as u16, b'\\' as u16);
    if !line.is_empty() {
        line.push(b' ' as u16);
    }
    line.push(quote);
    let mut slashes = 0usize;
    for unit in arg.encode_wide() {
        if unit == slash {
            slashes += 1;
        } else {
            if unit == quote {
                line.extend(std::iter::repeat_n(slash, slashes + 1));
            }
            slashes = 0;
        }
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(slash, slashes));
    line.push(quote);
}

fn spawn_outside_package(exe: &Path, args: &[OsString]) -> std::io::Result<()> {
    let parent = unsafe {
        let shell = GetShellWindow();
        let mut pid = 0u32;
        if !shell.is_invalid() {
            GetWindowThreadProcessId(shell, Some(&mut pid));
        }
        (pid != 0).then(|| OpenProcess(PROCESS_CREATE_PROCESS, false, pid).ok()).flatten().map(OwnedHandle)
    };
    let Some(parent) = parent else {
        std::process::Command::new(exe).args(args).creation_flags(CREATE_NO_WINDOW).spawn()?;
        return Ok(());
    };
    let mut line = Vec::new();
    push_quoted(&mut line, exe.as_os_str());
    for arg in args {
        push_quoted(&mut line, arg);
    }
    line.push(0);
    let app = wide(exe);
    let folder = exe.parent().map(wide);
    let mut size = 0usize;
    let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
    let mut storage = vec![0u64; size.div_ceil(8).max(1)];
    let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
    unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }.map_err(std::io::Error::other)?;
    let result = (|| {
        let par = Some((&parent.0 as *const HANDLE).cast());
        unsafe { UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS as usize, par, size_of::<HANDLE>(), None, None) }?;
        let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOEXW>() as u32, ..Default::default() };
        let info = STARTUPINFOEXW { StartupInfo: startup, lpAttributeList: list };
        let mut process = PROCESS_INFORMATION::default();
        let dir = folder.as_ref().map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr()));
        let flags = EXTENDED_STARTUPINFO_PRESENT | PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW);
        unsafe {
            CreateProcessW(PCWSTR(app.as_ptr()), Some(PWSTR(line.as_mut_ptr())), None, None, false, flags, None, dir, &info.StartupInfo, &mut process)?;
            let _ = CloseHandle(process.hThread);
            let _ = CloseHandle(process.hProcess);
        }
        WinResult::Ok(())
    })();
    unsafe { DeleteProcThreadAttributeList(list) };
    result.map_err(std::io::Error::other)
}

fn is_server_flag(arg: &str) -> bool {
    arg.eq_ignore_ascii_case("-ServerEmbedding") || arg.eq_ignore_ascii_case("/ServerEmbedding")
}

pub fn is_server_launch(args: &[OsString]) -> bool {
    args.get(1).and_then(|a| a.to_str()).is_some_and(is_server_flag)
}

pub fn has_identity() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentPackageFullName(length: *mut u32, name: *mut u16) -> i32;
    }
    const APPMODEL_ERROR_NO_PACKAGE: i32 = 15700;
    let mut len = 0u32;
    unsafe { GetCurrentPackageFullName(&mut len, null_mut()) != APPMODEL_ERROR_NO_PACKAGE }
}

pub fn has_own_identity() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentPackageFamilyName(length: *mut u32, name: *mut u16) -> i32;
    }
    let mut len = 0u32;
    if unsafe { GetCurrentPackageFamilyName(&mut len, null_mut()) } != 122 || !(2..=256).contains(&len) {
        return false;
    }
    let mut text = vec![0u16; len as usize];
    if unsafe { GetCurrentPackageFamilyName(&mut len, text.as_mut_ptr()) } != 0 || len as usize > text.len() {
        return false;
    }
    let Some(end) = text[..len as usize].iter().position(|&c| c == 0) else { return false };
    String::from_utf16(&text[..end]).is_ok_and(|family| family.eq_ignore_ascii_case(PACKAGE_FAMILY))
}

fn installed_packages() -> Option<Vec<String>> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetPackagesByPackageFamily(family: *const u16, count: *mut u32, names: *mut *mut u16, buffer_len: *mut u32, buffer: *mut u16) -> i32;
    }
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    let family = wide(format!("{PACKAGE}_{PUBLISHER_ID}"));
    let (mut count, mut len) = (0u32, 0u32);
    unsafe {
        match GetPackagesByPackageFamily(family.as_ptr(), &mut count, null_mut(), &mut len, null_mut()) {
            0 => return Some(Vec::new()),
            ERROR_INSUFFICIENT_BUFFER => {}
            _ => return None,
        }
        let mut names = vec![null_mut(); count as usize];
        let mut buffer = vec![0u16; len as usize];
        if GetPackagesByPackageFamily(family.as_ptr(), &mut count, names.as_mut_ptr(), &mut len, buffer.as_mut_ptr()) != 0 {
            return None;
        }
        names.iter().take(count as usize).map(|&n| PCWSTR(n).to_string().ok()).collect()
    }
}

pub(crate) fn is_windows_11() -> bool {
    let build = reg_string(HKEY_LOCAL_MACHINE, "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion", Some("CurrentBuildNumber"));
    build.and_then(|b| b.parse::<u32>().ok()).is_some_and(|b| b >= 22000)
}

pub fn developer_mode() -> bool {
    let (key, name) = (wide("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\AppModelUnlock"), wide("AllowDevelopmentWithoutDevLicense"));
    let (mut value, mut size) = (0u32, size_of::<u32>() as u32);
    let ok = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_DWORD, None, Some((&mut value as *mut u32).cast()), Some(&mut size)) };
    ok.is_ok() && value == 1
}

pub fn needs_developer_mode() -> bool {
    is_windows_11() && !developer_mode()
}

fn is_uac_elevated() -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut kind = TOKEN_ELEVATION_TYPE::default();
    let mut size = size_of::<TOKEN_ELEVATION_TYPE>() as u32;
    let ok = unsafe {
        GetTokenInformation(token, TokenElevationType, Some((&mut kind as *mut TOKEN_ELEVATION_TYPE).cast()), size, &mut size)
    }
    .is_ok();
    let _ = unsafe { CloseHandle(token) };
    ok && kind == TokenElevationTypeFull
}

fn check_regular_dir(path: &Path) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(anyhow!("{} is not a regular folder", path.display()));
    }
    Ok(())
}

fn checked_dir(base: &Path, parts: &[&str], create: bool) -> anyhow::Result<PathBuf> {
    check_regular_dir(base)?;
    let mut current = base.to_path_buf();
    for part in parts {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    return Err(anyhow!("{} is not a regular folder", current.display()));
                }
            }
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                check_regular_dir(&current)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(current)
}

pub(crate) fn local_dir(local: &Path, name: &str, create: bool) -> anyhow::Result<PathBuf> {
    let app = local.join("Snipping");
    if create && let Err(e) = fs::create_dir(&app) && e.kind() != std::io::ErrorKind::AlreadyExists {
        return Err(e.into());
    }
    let direct = check_regular_dir(local).and_then(|()| check_regular_dir(&app)).is_ok();
    let root = if direct {
        app
    } else {
        let real = fs::canonicalize(&app)?;
        real.to_str().map(|text| PathBuf::from(strip_extended_prefix(text))).unwrap_or(real)
    };
    checked_dir(&root, &[name], create)
}

fn ensure_package_dir() -> anyhow::Result<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow!("no LOCALAPPDATA"))?);
    local_dir(&local, "shellext", true)
}

fn package_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Snipping").join("shellext"))
}

fn marker(dir: &Path) -> PathBuf {
    dir.join("registered.txt")
}

fn stamp(exe: &Path) -> String {
    format!("{MANIFEST_VERSION}\n{}", exe.display())
}

fn manifest(exe_name: &str, unvirtualized: bool) -> String {
    let (ns, ignorable, props, caps) = if unvirtualized {
        (
            "\n  xmlns:desktop6=\"http://schemas.microsoft.com/appx/manifest/desktop/windows10/6\"",
            " desktop6",
            "\n    <desktop6:RegistryWriteVirtualization>disabled</desktop6:RegistryWriteVirtualization>",
            "<rescap:Capability Name=\"unvirtualizedResources\"/>",
        )
    } else {
        ("", "", "", "")
    };
    let verb = |t: &str| format!("        <desktop5:ItemType Type=\"{t}\"><desktop5:Verb Id=\"Snipping\" Clsid=\"{CLSID_TEXT}\"/></desktop5:ItemType>\n");
    let mut types: String = extensions().map(|e| verb(&format!(".{e}"))).collect();
    types.push_str(&verb("Directory\\Background"));
    let exe = exe_name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:uap10="http://schemas.microsoft.com/appx/manifest/uap/windows10/10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  xmlns:com="http://schemas.microsoft.com/appx/manifest/com/windows10"
  xmlns:desktop4="http://schemas.microsoft.com/appx/manifest/desktop/windows10/4"
  xmlns:desktop5="http://schemas.microsoft.com/appx/manifest/desktop/windows10/5"{ns}
  IgnorableNamespaces="uap uap10 rescap com desktop4 desktop5{ignorable}">
  <Identity Name="{PACKAGE}" Publisher="CN=Snipping" Version="1.0.{MANIFEST_VERSION}.0" ProcessorArchitecture="x64"/>
  <Properties>
    <DisplayName>Snipping</DisplayName>
    <PublisherDisplayName>Snipping</PublisherDisplayName>
    <Logo>Assets\StoreLogo.png</Logo>
    <uap10:AllowExternalContent>true</uap10:AllowExternalContent>{props}
  </Properties>
  <Resources><Resource Language="en-us"/></Resources>
  <Dependencies><TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.22000.0" MaxVersionTested="10.0.26100.0"/></Dependencies>
  <Capabilities><rescap:Capability Name="runFullTrust"/>{caps}</Capabilities>
  <Applications>
    <Application Id="Snipping" Executable="{exe}" uap10:TrustLevel="mediumIL" uap10:RuntimeBehavior="win32App">
      <uap:VisualElements DisplayName="Snipping" Description="Snipping" BackgroundColor="transparent" AppListEntry="none"
        Square150x150Logo="Assets\Square150x150Logo.png" Square44x44Logo="Assets\Square44x44Logo.png"/>
      <Extensions>
        <com:Extension Category="windows.comServer">
          <com:ComServer>
            <com:ExeServer Executable="{exe}" Arguments="-ServerEmbedding" DisplayName="Snipping" LaunchAndActivationPermission="O:PSG:BUD:(A;;11;;;IU)">
              <com:Class Id="{CLSID_TEXT}" DisplayName="Snipping"/>
            </com:ExeServer>
          </com:ComServer>
        </com:Extension>
        <desktop4:Extension Category="windows.fileExplorerContextMenus">
          <desktop4:FileExplorerContextMenus>
{types}          </desktop4:FileExplorerContextMenus>
        </desktop4:Extension>
      </Extensions>
    </Application>
  </Applications>
</Package>
"#
    )
}

fn write_asset(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    let mut existing = Vec::with_capacity(bytes.len());
    if fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.len() == bytes.len() as u64)
        && File::open(path).and_then(|f| f.take(bytes.len() as u64 + 1).read_to_end(&mut existing)).is_ok()
        && existing == bytes
    {
        return Ok(false);
    }
    write_atomic(path, bytes).map(|()| true)
}

fn write_assets(folder: &Path) -> anyhow::Result<bool> {
    let assets = checked_dir(folder, &["Assets"], true)?;
    let mut changed = false;
    for ((name, _), bytes) in shell_assets::specs().zip(bundled_assets::PNGS) {
        changed |= write_asset(&assets.join(name), bytes)?;
    }
    changed |= write_asset(&folder.join("resources.pri"), bundled_assets::PRI)?;
    Ok(changed)
}

pub fn ensure_package_assets() -> anyhow::Result<()> {
    if is_uac_elevated() {
        return Ok(());
    }
    let folder = ensure_package_dir()?;
    if write_assets(&folder)? {
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
    Ok(())
}

pub fn application_user_model_id() -> String {
    format!("{PACKAGE_FAMILY}!Snipping")
}

const DEPLOY_LIMIT: Duration = Duration::from_secs(120);

fn win_err(e: windows::core::Error) -> String {
    e.message()
}

fn settle(status: impl Fn() -> WinResult<i32>, cancel: impl Fn(), limit: Duration) -> Result<i32, String> {
    const STARTED: i32 = 0;
    let by = Instant::now() + limit;
    loop {
        let state = status().map_err(win_err)?;
        if state != STARTED {
            return Ok(state);
        }
        if Instant::now() >= by {
            cancel();
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn outcome(state: i32, result: WinResult<DeploymentResult>) -> Result<(), String> {
    const COMPLETED: i32 = 1;
    if state == COMPLETED {
        return Ok(());
    }
    let detail = result.ok().map(|r| {
        let text = r.ErrorText().map(|t| t.to_string()).unwrap_or_default();
        let code = r.ExtendedErrorCode().map(|c| format!("{:#010X}", c.0 as u32)).unwrap_or_default();
        format!("{code} {text}").trim().replace(['\r', '\n'], " ")
    });
    Err(detail.filter(|d| !d.is_empty()).unwrap_or_else(|| format!("deployment ended in state {state}")))
}

pub(crate) fn strip_extended_prefix(text: &str) -> String {
    text.strip_prefix(r"\\?\UNC\").map(|rest| format!(r"\\{rest}")).unwrap_or_else(|| text.strip_prefix(r"\\?\").unwrap_or(text).to_string())
}

fn uri(path: &Path) -> Result<windows::Foundation::Uri, String> {
    let text = path.to_str().ok_or_else(|| format!("{} is not a Unicode path", path.display()))?;
    windows::Foundation::Uri::CreateUri(&HSTRING::from(strip_extended_prefix(text))).map_err(win_err)
}
fn command_line(process: HANDLE) -> Option<String> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(process: HANDLE, class: u32, info: *mut core::ffi::c_void, length: u32, returned: *mut u32) -> i32;
    }
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
    let mut needed = 0u32;
    unsafe { NtQueryInformationProcess(process, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut needed) };
    if !(16..=1 << 20).contains(&needed) {
        return None;
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    let size = (buf.len() * 8) as u32;
    if unsafe { NtQueryInformationProcess(process, PROCESS_COMMAND_LINE_INFORMATION, buf.as_mut_ptr().cast(), size, &mut needed) } < 0 {
        return None;
    }
    let bytes = buf[0] as u16 as usize;
    let text = buf[1] as usize;
    let (start, end) = (buf.as_ptr() as usize, buf.as_ptr() as usize + buf.len() * 8);
    if bytes == 0 {
        return Some(String::new());
    }
    if text < start || !text.is_multiple_of(2) || text.checked_add(bytes).is_none_or(|t| t > end) {
        return None;
    }
    Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text as *const u16, bytes / 2) }))
}

fn process_image(process: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

pub(crate) fn processes_named(name: &OsStr) -> Option<Vec<u32>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut found = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while more {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        if OsString::from_wide(&entry.szExeFile[..len]).eq_ignore_ascii_case(name) {
            found.push(entry.th32ProcessID);
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    Some(found)
}

fn end_servers(exe_name: &OsStr) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let current = strip_extended_prefix(&exe.to_string_lossy());
    let me = unsafe { GetCurrentProcessId() };
    for pid in processes_named(exe_name).unwrap_or_default().into_iter().filter(|&pid| pid != me) {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        if let Ok(process) = unsafe { OpenProcess(access, false, pid) } {
            let same = process_image(process).is_some_and(|image| strip_extended_prefix(&image).eq_ignore_ascii_case(&current));
            if same {
                let server = command_line(process).is_some_and(|line| {
                    let wide = wide(line);
                    let mut count = 0i32;
                    let argv = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut count) };
                    if argv.is_null() {
                        return false;
                    }
                    let flag = (count >= 2).then(|| unsafe { (*argv.add(1)).to_string().ok() }).flatten();
                    unsafe {
                        let _ = LocalFree(Some(HLOCAL(argv.cast())));
                    }
                    flag.is_some_and(|f| is_server_flag(&f))
                });
                if server && unsafe { TerminateProcess(process, 1) }.is_ok() {
                    let _ = unsafe { WaitForSingleObject(process, 5000) } == WAIT_OBJECT_0;
                }
            }
            let _ = unsafe { CloseHandle(process) };
        }
    }
}

macro_rules! finish_deploy {
    ($op:expr) => {{
        let op = $op.map_err(win_err)?;
        let state = settle(|| op.Status().map(|s| s.0), || drop(op.Cancel()), DEPLOY_LIMIT)?;
        outcome(state, op.GetResults())
    }};
}

fn remove_installed(exe_name: &OsStr) -> Result<(), String> {
    end_servers(exe_name);
    let installed = installed_packages().ok_or("the installed packages could not be listed")?;
    if installed.is_empty() {
        return Ok(());
    }
    let manager = PackageManager::new().map_err(win_err)?;
    for name in installed {
        finish_deploy!(manager.RemovePackageAsync(&HSTRING::from(name.as_str())))
            .map_err(|e| format!("removing {name}: {e}"))?;
    }
    Ok(())
}

fn add_package(manifest: &Path, folder: &Path) -> Result<(), String> {
    let manager = PackageManager::new().map_err(win_err)?;
    let options = RegisterPackageOptions::new().map_err(win_err)?;
    options.SetDeveloperMode(true).map_err(win_err)?;
    options.SetExternalLocationUri(&uri(folder)?).map_err(win_err)?;
    finish_deploy!(manager.RegisterPackageByUriAsync(&uri(manifest)?, &options))
}

fn with_runtime<T>(job: impl FnOnce() -> T) -> T {
    static MTA: std::sync::Once = std::sync::Once::new();
    MTA.call_once(|| {
        let _ = unsafe { CoIncrementMTAUsage() };
    });
    job()
}
fn register(exe: &Path) -> anyhow::Result<()> {
    let dir = ensure_package_dir()?;
    let name = exe.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow!("exe name"))?;
    let folder = exe.parent().ok_or_else(|| anyhow!("exe folder"))?;
    write_assets(&dir)?;
    let _ = fs::remove_file(marker(&dir));
    let manifest_path = dir.join("AppxManifest.xml");
    let result = with_runtime(|| -> anyhow::Result<()> {
        remove_installed(OsStr::new(name)).map_err(|e| anyhow!("removing the old package: {e}"))?;
        let mut result = Ok(());
        for unvirtualized in [true, false] {
            write_atomic(&manifest_path, manifest(name, unvirtualized).as_bytes())?;
            result = add_package(&manifest_path, folder);
            if result.is_ok() {
                break;
            }
        }
        result.map_err(|e| anyhow!("registering the package: {e}"))
    });
    result?;
    write_atomic(&marker(&dir), stamp(exe).as_bytes())?;
    Ok(())
}

fn unregister(dir: &Path) {
    let exe_name = std::env::current_exe().ok().and_then(|e| e.file_name().map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("Snipping.exe"));
    if with_runtime(|| remove_installed(exe_name.as_os_str())).is_ok() {
        let _ = fs::remove_file(marker(dir));
    }
}

fn is_registered(dir: &Path, exe: &Path) -> bool {
    let mut bytes = Vec::new();
    let ok = File::open(marker(dir)).and_then(|f| f.take(64 << 10).read_to_end(&mut bytes)).is_ok() && String::from_utf8(bytes).as_deref() == Ok(stamp(exe).as_str());
    let current = format!("{PACKAGE}_1.0.{MANIFEST_VERSION}.0_x64__{PUBLISHER_ID}");
    ok && installed_packages().is_none_or(|installed| installed.iter().any(|n| n.eq_ignore_ascii_case(&current)))
}

fn is_left(dir: &Path) -> bool {
    marker(dir).exists() || installed_packages().is_some_and(|installed| !installed.is_empty())
}

pub fn active() -> bool {
    let (Some(dir), Ok(exe)) = (package_dir(), std::env::current_exe()) else {
        return false;
    };
    PENDING.load(Ordering::SeqCst) == 0 && is_registered(&dir, &exe)
}

static PKG_LOCK: Mutex<()> = Mutex::new(());
static PENDING: AtomicUsize = AtomicUsize::new(0);

pub fn prepare_package(enabled: bool) {
    if is_uac_elevated() {
        return;
    }
    let Ok(dir) = ensure_package_dir() else {
        return;
    };
    let _guard = lock(&PKG_LOCK);
    if enabled {
        if write_assets(&dir).is_err() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        if is_registered(&dir, &exe) || has_identity() || !is_windows_11() || !developer_mode() {
            return;
        }
        let _ = register(&exe);
    } else if !has_identity() && is_left(&dir) {
        unregister(&dir);
    }
}

struct Pending;

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, Ordering::SeqCst);
    }
}

fn spawn_sync(job: impl FnOnce() + Send + 'static) {
    PENDING.fetch_add(1, Ordering::SeqCst);
    let pending = Pending;
    let _ = std::thread::Builder::new().name("shell-sync".into()).spawn(move || {
        let _pending = pending;
        let guard = lock(&PKG_LOCK);
        job();
        drop(guard);
    });
}

pub fn sync(enabled: bool) -> anyhow::Result<()> {
    if has_identity() {
        return Ok(());
    }
    let Some(dir) = package_dir() else { return Ok(()) };
    if is_uac_elevated() {
        let pending = if enabled { is_windows_11() && developer_mode() && !active() } else { is_left(&dir) };
        return if pending { Err(anyhow!("the Windows 11 menu can't be changed while Snipping runs as administrator. Restart Snipping normally")) } else { Ok(()) };
    }
    if enabled {
        let Ok(exe) = std::env::current_exe() else { return Ok(()) };
        if !is_windows_11() || !developer_mode() || active() {
            return Ok(());
        }
        spawn_sync(move || {
            if wants_modern() && (is_registered(&dir, &exe) || register(&exe).is_ok()) {
                package_took_over();
            }
        });
    } else if PENDING.load(Ordering::SeqCst) > 0 || is_left(&dir) {
        spawn_sync(move || {
            if !wants_modern() && is_left(&dir) {
                unregister(&dir);
            }
        });
    }
    Ok(())
}
