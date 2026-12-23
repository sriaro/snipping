use crate::par::lock;
use crate::wide;
use anyhow::Result;
use std::ffi::{OsString, c_void};
use std::marker::PhantomData;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};
use windows::Win32::Foundation::*;
use windows::Win32::System::{Com::*, Threading::GetCurrentThreadId};
use windows::Win32::UI::Shell::{Common::COMDLG_FILTERSPEC, *};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, GUID, HRESULT, PCWSTR, Ref, Result as WinResult, implement, w};

const SAVE_DIALOG_GUID: GUID = GUID::from_u128(0x5a3f1c52_7b0e_4d1a_9c3e_2f6b8e4a1d07);

struct Com(bool);

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() }
        }
    }
}

fn path_of(item: &IShellItem) -> Result<PathBuf> {
    unsafe {
        let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(p.as_wide()));
        CoTaskMemFree(Some(p.0 as *const c_void));
        Ok(path)
    }
}

fn accepted(result: WinResult<()>) -> WinResult<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(false),
        Err(e) => Err(e),
    }
}

struct Dialogs {
    open: Vec<(u64, u32)>,
    asked: Vec<u64>,
}

static DIALOGS: Mutex<Dialogs> = Mutex::new(Dialogs { open: Vec::new(), asked: Vec::new() });
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn dialogs() -> std::sync::MutexGuard<'static, Dialogs> {
    crate::par::lock(&DIALOGS)
}

pub fn new_token() -> u64 {
    NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
}

pub fn save_formats_token(token: u64, owner: Option<HWND>, default_name: &str, types: &[(&str, &str)]) -> Result<Option<(PathBuf, usize, bool)>> {
    save_formats_token_with_ready(token, owner, default_name, types, None)
}

type ReadyCallback = Box<dyn FnOnce() + Send>;

pub fn save_formats_token_ready(token: u64, owner: Option<HWND>, default_name: &str, types: &[(&str, &str)], ready: impl FnOnce() + Send + 'static) -> Result<Option<(PathBuf, bool)>> {
    save_formats_token_with_ready(token, owner, default_name, types, Some(Box::new(ready))).map(|choice| choice.map(|(path, _, overwrite)| (path, overwrite)))
}

fn save_formats_token_with_ready(token: u64, owner: Option<HWND>, default_name: &str, types: &[(&str, &str)], ready: Option<ReadyCallback>) -> Result<Option<(PathBuf, usize, bool)>> {
    let tid = unsafe { GetCurrentThreadId() };
    {
        let mut d = dialogs();
        if let Some(i) = d.asked.iter().position(|t| *t == token) {
            d.asked.remove(i);
            return Ok(None);
        }
        d.open.push((token, tid));
    }
    let res = if types.is_empty() {
        Ok(None)
    } else {
        let _com = Com(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok());
        let names: Vec<Vec<u16>> = types.iter().map(|(n, _)| wide(n)).collect();
        let specs: Vec<Vec<u16>> = types.iter().map(|(_, e)| wide(format!("*.{e}"))).collect();
        let f = |n: &[u16], s: &[u16]| COMDLG_FILTERSPEC { pszName: PCWSTR(n.as_ptr()), pszSpec: PCWSTR(s.as_ptr()) };
        let filters: Vec<_> = names.iter().zip(&specs).map(|(n, s)| f(n, s)).collect();
        unsafe {
            (|| -> Result<Option<(PathBuf, usize, bool)>> {
                let dlg: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
                dlg.SetFileTypes(&filters)?;
                dlg.SetFileTypeIndex(1)?;
                let ext = wide(types[0].1);
                dlg.SetDefaultExtension(PCWSTR(ext.as_ptr()))?;
                let name = wide(default_name);
                dlg.SetFileName(PCWSTR(name.as_ptr()))?;
                dlg.SetClientGuid(&SAVE_DIALOG_GUID)?;
                let opts = dlg.GetOptions()?;
                dlg.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT | FOS_PATHMUSTEXIST)?;
                if dialogs().asked.contains(&token) {
                    return Ok(None);
                }
                let overwrite = Arc::new(Mutex::new(None));
                let events: IFileDialogEvents = CloseIfAsked::<'static> { token, ready: Mutex::new(ready), overwrite: overwrite.clone(), _no_dyn: PhantomData }.into();
                let cookie = dlg.Advise(&events).ok();
                let shown = dlg.Show(owner);
                if let Some(c) = cookie {
                    let _ = dlg.Unadvise(c);
                }
                if !accepted(shown)? {
                    return Ok(None);
                }
                let index = (dlg.GetFileTypeIndex()? as usize).clamp(1, types.len()) - 1;
                let path = path_of(&dlg.GetResult()?)?;
                let overwrite = lock(&overwrite).as_ref() == Some(&path);
                Ok(Some((path, index, overwrite)))
            })()
        }
    };
    let mut d = dialogs();
    d.open.retain(|o| o.0 != token);
    d.asked.retain(|t| *t != token);
    res
}

pub fn close_dialog(token: u64) {
    unsafe extern "system" fn close(hwnd: HWND, _: LPARAM) -> BOOL {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        true.into()
    }
    let tid = {
        let mut d = dialogs();
        if !d.asked.contains(&token) {
            if d.asked.len() >= 64 {
                d.asked.remove(0);
            }
            d.asked.push(token);
        }
        d.open.iter().find(|o| o.0 == token).map(|o| o.1)
    };
    if let Some(tid) = tid {
        unsafe {
            let _ = EnumThreadWindows(tid, Some(close), LPARAM(0));
        }
    }
}

#[implement(IFileDialogEvents)]
struct CloseIfAsked<'a> {
    token: u64,
    ready: Mutex<Option<ReadyCallback>>,
    overwrite: Arc<Mutex<Option<PathBuf>>>,
    _no_dyn: PhantomData<&'a ()>,
}

impl<'a> IFileDialogEvents_Impl for CloseIfAsked_Impl<'a> {
    fn OnFileOk(&self, _: Ref<IFileDialog>) -> WinResult<()> {
        Ok(())
    }
    fn OnFolderChanging(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> WinResult<()> {
        Ok(())
    }
    fn OnFolderChange(&self, pfd: Ref<IFileDialog>) -> WinResult<()> {
        if dialogs().asked.contains(&self.token) {
            if let Some(dlg) = pfd.as_ref() {
                unsafe {
                    let _ = dlg.Close(HRESULT::from_win32(ERROR_CANCELLED.0));
                }
            }
            return Ok(());
        }
        let ready = { crate::par::lock(&self.ready).take() };
        if let Some(ready) = ready {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(ready));
        }
        Ok(())
    }
    fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> WinResult<()> {
        Ok(())
    }
    fn OnShareViolation(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> WinResult<FDE_SHAREVIOLATION_RESPONSE> {
        Ok(FDESVR_DEFAULT)
    }
    fn OnTypeChange(&self, _: Ref<IFileDialog>) -> WinResult<()> {
        Ok(())
    }
    fn OnOverwrite(&self, _: Ref<IFileDialog>, item: Ref<IShellItem>) -> WinResult<FDE_OVERWRITE_RESPONSE> {
        *lock(&self.overwrite) = item.as_ref().and_then(|item| path_of(item).ok());
        Ok(FDEOR_DEFAULT)
    }
}

fn open_dialog<T>(owner: Option<HWND>, start: Option<&Path>, extra: FILEOPENDIALOGOPTIONS, result: impl FnOnce(&IFileOpenDialog) -> Result<T>) -> Result<Option<T>> {
    let _com = Com(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok());
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let exts = || crate::shell_menu::extensions().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";");
        let spec = start.is_none().then(|| wide(exts()));
        if let Some(spec) = spec.as_deref() {
            let spec = PCWSTR(spec.as_ptr());
            dlg.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("Images"), pszSpec: spec }, COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") }])?;
        }
        dlg.SetOptions(dlg.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | extra)?;
        if let Some(start) = start.filter(|path| path.is_dir()) {
            let s = wide(start);
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(s.as_ptr()), None) {
                let _ = dlg.SetFolder(&item);
            }
        }
        accepted(dlg.Show(owner))?.then(|| result(&dlg)).transpose()
    }
}

pub fn open_image(owner: Option<HWND>) -> Result<Option<PathBuf>> {
    open_dialog(owner, None, FILEOPENDIALOGOPTIONS(0), |dlg| path_of(&unsafe { dlg.GetResult()? }))
}

pub fn open_images(owner: Option<HWND>) -> Result<Option<Vec<PathBuf>>> {
    open_dialog(owner, None, FOS_ALLOWMULTISELECT, |dlg| unsafe {
        let items = dlg.GetResults()?;
        (0..items.GetCount()?).map(|i| path_of(&items.GetItemAt(i)?)).collect()
    })
}

pub fn pick_folder(owner: Option<HWND>, start: &Path) -> Result<Option<PathBuf>> {
    open_dialog(owner, Some(start), FOS_PICKFOLDERS, |dlg| path_of(&unsafe { dlg.GetResult()? }))
}

static BUSY: Mutex<Vec<u64>> = Mutex::new(Vec::new());

struct Busy(u64);

impl Drop for Busy {
    fn drop(&mut self) {
        lock(&BUSY).retain(|k| *k != self.0);
    }
}

pub fn in_background(key: u64, owner: Option<HWND>, show: impl FnOnce(Option<HWND>) + Send + 'static) {
    let busy = {
        let mut list = lock(&BUSY);
        if list.contains(&key) {
            return;
        }
        list.push(key);
        Busy(key)
    };
    let owner = owner.map(|h| h.0 as isize);
    std::thread::spawn(move || {
        let _busy = busy;
        show(owner.map(|v| HWND(v as *mut c_void)));
    });
}
