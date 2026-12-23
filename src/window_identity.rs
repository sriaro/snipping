use crate::{shell_pkg, wide};
use anyhow::{anyhow, ensure};
use std::{env::current_exe, mem::ManuallyDrop, panic::*};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::Packaging::Appx::GetCurrentApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::WM_NCDESTROY;
use windows::core::{GUID, PCWSTR, PWSTR, Result as WinResult};

const PROPERTY_IDS: [u32; 4] = [2, 4, 3, 5];
const SUBCLASS_ID: usize = 0x534e4950;

fn key(id: u32) -> PROPERTYKEY {
    PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: id }
}

struct SavedValue(PROPVARIANT);

impl Drop for SavedValue {
    fn drop(&mut self) {
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

fn set_string(store: &IPropertyStore, id: u32, value: &str) -> WinResult<()> {
    let text = wide(value);
    let text = unsafe { SHStrDupW(PCWSTR(text.as_ptr())) }?;
    let inner = PROPVARIANT_0_0 { vt: VT_LPWSTR, Anonymous: PROPVARIANT_0_0_0 { pwszVal: text }, ..Default::default() };
    let mut value = PROPVARIANT { Anonymous: PROPVARIANT_0 { Anonymous: ManuallyDrop::new(inner) } };
    let result = unsafe { store.SetValue(&key(id), &value) };
    unsafe {
        let _ = PropVariantClear(&mut value);
    }
    result
}

fn clear(store: &IPropertyStore) {
    let empty = PROPVARIANT::default();
    for id in PROPERTY_IDS {
        let _ = unsafe { store.SetValue(&key(id), &empty) };
    }
}

unsafe extern "system" fn subclass(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, id: usize, _: usize) -> LRESULT {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if message == WM_NCDESTROY {
            if let Ok(store) = unsafe { SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) } {
                clear(&store);
            }
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass), id) };
        }
    }));
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

pub fn attach(hwnd: HWND) -> anyhow::Result<()> {
    let mut existing = 0;
    if unsafe { GetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, Some(&mut existing)) }.as_bool() {
        return Ok(());
    }
    let exe = current_exe()?;
    ensure!(exe.is_absolute(), "taskbar executable path is not absolute");
    let path = exe.to_str().ok_or_else(|| anyhow!("taskbar executable path is not Unicode"))?;
    ensure!(!path.contains(['\0', '"']), "taskbar executable path is not valid");
    let path = shell_pkg::strip_extended_prefix(path);
    let mut length = 0;
    let status = unsafe { GetCurrentApplicationUserModelId(&mut length, None) };
    let app_id = if status == ERROR_INSUFFICIENT_BUFFER && (2..=256).contains(&length) {
        let mut val = vec![0u16; length as usize];
        let st = unsafe { GetCurrentApplicationUserModelId(&mut length, Some(PWSTR(val.as_mut_ptr()))) };
        ensure!(st.0 == 0 && length as usize <= val.len(), "taskbar app identity read failed: {}", st.0);
        let end = val[..length as usize].iter().position(|&c| c == 0).ok_or_else(|| anyhow!("taskbar app identity is not terminated"))?;
        String::from_utf16(&val[..end])?
    } else if shell_pkg::has_own_identity() {
        shell_pkg::application_user_model_id()
    } else {
        ensure!(!shell_pkg::has_identity(), "taskbar app identity unavailable: {}", status.0);
        "Snipping.Desktop".into()
    };
    ensure!(!app_id.is_empty() && !app_id.contains('\0'), "taskbar app identity is not valid");
    let values = [(2, format!("\"{path}\"")), (4, "Snipping".into()), (3, format!("{path},-1")), (5, app_id)];
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd)? };
    let mut before = Vec::with_capacity(PROPERTY_IDS.len());
    for id in PROPERTY_IDS {
        before.push((id, SavedValue(unsafe { store.GetValue(&key(id))? })));
    }
    let hook = unsafe { SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, 0) };
    ensure!(hook.as_bool(), "taskbar cleanup hook could not be installed");
    for (id, value) in &values {
        if let Err(error) = set_string(&store, *id, value) {
            for (id, value) in &before {
                let _ = unsafe { store.SetValue(&key(*id), &value.0) };
            }
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID) };
            return Err(error.into());
        }
    }
    Ok(())
}
