//! Explicit, reversible per-user Win+E integration.
//! - Packaged (MSIX) builds use `windows.startupTask` + a lightweight
//!   `WH_KEYBOARD_LL` helper (zero registry writes, clean automatic removal on
//!   uninstall, no `unvirtualizedResources` capability).
//! - Unpackaged (Inno `.exe`) builds use the per-user Explorer CLSID override
//!   with backup restoration on toggle-off and on uninstall (`--atlas-restore-win-e`).
mod win_e_helper;

use std::{
    ffi::OsStr,
    io,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::*,
};

const RESTORE_WIN_E_ARG: &str = "--atlas-restore-win-e";
const TARGET: &str =
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command";
const BACKUP: &str = r"Software\Atlas\Integration\WinE";
const TARGET_OPEN: &str =
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\open\command";
const BACKUP_OPEN: &str = r"Software\Atlas\Integration\WinEOpen";
const FOLDER_TARGET: &str = r"Software\Classes\Directory\shell\open\command";
const FOLDER_BACKUP: &str = r"Software\Atlas\Integration\FolderOpen";
const DELEGATE: &str = "DelegateExecute";

/// Tell Windows Explorer to flush its cached shell-verb table immediately so
/// Win+E and folder-open overrides take effect without restarting explorer.exe.
fn notify_shell_assoc_changed() {
    use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null());
    }
}

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Value {
    kind: u32,
    bytes: Vec<u8>,
}
impl Value {
    fn text(text: &str) -> Self {
        Self {
            kind: REG_SZ,
            bytes: text
                .encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn wide_os(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}
fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}
impl Key {
    fn open(path: &str, create: bool) -> io::Result<Option<Self>> {
        let mut key = 0;
        let name = wide(path);
        let code = unsafe {
            if create {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    name.as_ptr(),
                    0,
                    null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_READ | KEY_WRITE,
                    null(),
                    &mut key,
                    null_mut(),
                )
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, name.as_ptr(), 0, KEY_READ, &mut key)
            }
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(code)?;
        Ok(Some(Self(key)))
    }
    fn get(&self, name: &str) -> io::Result<Option<Value>> {
        let name = wide(name);
        let (mut kind, mut size) = (0, 0);
        let code = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                null(),
                &mut kind,
                null_mut(),
                &mut size,
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(code)?;
        if size > 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Registry value too large",
            ));
        }
        let mut bytes = vec![0; size as usize];
        check(unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                null(),
                &mut kind,
                bytes.as_mut_ptr(),
                &mut size,
            )
        })?;
        bytes.truncate(size as usize);
        Ok(Some(Value { kind, bytes }))
    }
    fn set(&self, name: &str, value: Option<&Value>) -> io::Result<()> {
        let name = wide(name);
        let code = unsafe {
            match value {
                Some(value) => RegSetValueExW(
                    self.0,
                    name.as_ptr(),
                    0,
                    value.kind,
                    value.bytes.as_ptr(),
                    value.bytes.len() as u32,
                ),
                None => RegDeleteValueW(self.0, name.as_ptr()),
            }
        };
        if code == ERROR_FILE_NOT_FOUND && value.is_none() {
            Ok(())
        } else {
            check(code)
        }
    }
}
fn command_with_args(executable: &Path, args: Option<&str>) -> io::Result<Value> {
    let text = executable.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Executable path is not Unicode",
        )
    })?;
    if text.contains('"') || !executable.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid executable path",
        ));
    }
    Ok(match args {
        Some(args) => Value::text(&format!("\"{text}\" {args}")),
        None => Value::text(&format!("\"{text}\"")),
    })
}
#[cfg(test)]
fn command(executable: &Path) -> io::Result<Value> {
    command_with_args(executable, None)
}
fn save_original(backup: &Key, name: &str, original: Option<&Value>) -> io::Result<()> {
    // One binary value preserves both the native registry type and raw bytes.
    let bytes = original
        .map(|value| {
            let mut bytes = value.kind.to_le_bytes().to_vec();
            bytes.extend_from_slice(&value.bytes);
            bytes
        })
        .unwrap_or_default();
    backup.set(
        name,
        Some(&Value {
            kind: REG_BINARY,
            bytes,
        }),
    )
}
fn original(backup: &Key, name: &str) -> io::Result<Option<Value>> {
    let value = backup
        .get(name)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing Win+E backup"))?;
    if value.bytes.is_empty() {
        return Ok(None);
    }
    if value.kind != REG_BINARY || value.bytes.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid Win+E backup",
        ));
    }
    Ok(Some(Value {
        kind: u32::from_le_bytes(value.bytes[..4].try_into().unwrap()),
        bytes: value.bytes[4..].to_vec(),
    }))
}
fn owned(target: &Key, backup: &Key) -> io::Result<bool> {
    let expected = backup.get("AtlasCommand")?;
    Ok(expected.is_some()
        && target.get("")? == expected
        && target.get(DELEGATE)? == Some(Value::text("")))
}
pub fn win_e_enabled() -> io::Result<bool> {
    if is_packaged() {
        return win_e_helper::packaged_win_e_enabled();
    }
    let (Some(target), Some(backup)) = (Key::open(TARGET, false)?, Key::open(BACKUP, false)?)
    else {
        return Ok(false);
    };
    let is_owned = owned(&target, &backup)?;
    if is_owned {
        // Upgrade path for installations that enabled Win+E before `shell\open\command`
        // was also overridden alongside `shell\opennewwindow\command`.
        let open_owned = match (
            Key::open(TARGET_OPEN, false)?,
            Key::open(BACKUP_OPEN, false)?,
        ) {
            (Some(t), Some(b)) => owned(&t, &b).unwrap_or(false),
            _ => false,
        };
        if !open_owned {
            if let Ok(exe) = std::env::current_exe() {
                if set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, true).is_ok() {
                    notify_shell_assoc_changed();
                }
            }
        }
    }
    Ok(is_owned)
}
pub fn set_win_e_enabled(enabled: bool) -> io::Result<()> {
    if is_packaged() {
        return win_e_helper::set_packaged_win_e_enabled(enabled);
    }
    let exe = std::env::current_exe()?;
    if enabled {
        set_enabled_at(TARGET, BACKUP, &exe, None, true)?;
        if let Err(err) = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, true) {
            let _ = set_enabled_at(TARGET, BACKUP, &exe, None, false);
            return Err(err);
        }
    } else {
        let r1 = set_enabled_at(TARGET, BACKUP, &exe, None, false);
        let r2 = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, false);
        r1?;
        r2?;
    }
    notify_shell_assoc_changed();
    Ok(())
}

/// True when unpackaged Atlas currently owns `HKCU\Software\Classes\Directory\shell\open\command`
/// so double-clicking filesystem folders opens them in Atlas. Always `false` for packaged MSIX
/// builds, which never write outside package storage.
pub fn default_folder_handler_enabled() -> io::Result<bool> {
    if is_packaged() {
        return Ok(false);
    }
    let (Some(target), Some(backup)) = (
        Key::open(FOLDER_TARGET, false)?,
        Key::open(FOLDER_BACKUP, false)?,
    ) else {
        return Ok(false);
    };
    owned(&target, &backup)
}

/// Toggle unpackaged per-user `Directory\shell\open\command` integration so
/// opening folders on the desktop launches Atlas. Keeps Control Panel, Recycle
/// Bin, and virtual shell folders (`Folder`) untouched, and restores the prior
/// registry values (or deletes the empty key) when turned off or uninstalled.
pub fn set_default_folder_handler_enabled(enabled: bool) -> io::Result<()> {
    if is_packaged() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Default folder replacement is unavailable in the Microsoft Store package",
        ));
    }
    set_enabled_at(
        FOLDER_TARGET,
        FOLDER_BACKUP,
        &std::env::current_exe()?,
        Some("\"%1\""),
        enabled,
    )?;
    notify_shell_assoc_changed();
    Ok(())
}

/// Must run before GUI/logging initialization in `atlas.exe`.
/// Handles:
/// - `--atlas-win-e-helper`: packaged MSIX Win+E shortcut listener.
/// - `--atlas-restore-win-e`: unpackaged Inno uninstall cleanup that restores
///   the original Win+E and Directory-open registry commands if Atlas owns them.
pub fn try_run_helper() -> bool {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        return false;
    }
    if args.iter().any(|arg| arg == win_e_helper::HELPER_ARG) {
        let from_session = args.iter().any(|arg| arg == win_e_helper::SESSION_ARG);
        win_e_helper::run_helper(from_session);
        return true;
    }
    if args.iter().any(|arg| arg == RESTORE_WIN_E_ARG) {
        if !is_packaged() {
            if let Ok(exe) = std::env::current_exe() {
                let _ = set_enabled_at(TARGET, BACKUP, &exe, None, false);
                let _ = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, false);
                let _ = set_enabled_at(FOLDER_TARGET, FOLDER_BACKUP, &exe, Some("\"%1\""), false);
                notify_shell_assoc_changed();
            }
        }
        return true;
    }
    false
}
pub fn is_packaged() -> bool {
    use windows_sys::Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER, Storage::Packaging::Appx::GetCurrentPackageFullName,
    };
    let mut len = 0;
    unsafe {
        GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) == ERROR_INSUFFICIENT_BUFFER
    }
}
fn set_enabled_at(
    target_path: &str,
    backup_path: &str,
    executable: &Path,
    args: Option<&str>,
    enabled: bool,
) -> io::Result<()> {
    let backup = Key::open(backup_path, enabled)?;
    let Some(backup) = backup else {
        return Ok(());
    };
    let target = Key::open(target_path, true)?.expect("created registry key");
    let existing_owner = backup.get("AtlasCommand")?.is_some();
    let is_owner = existing_owner && owned(&target, &backup)?;
    if !enabled && existing_owner && !is_owner {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Shell command was changed by another application; its command was preserved",
        ));
    }
    if enabled {
        let command = command_with_args(executable, args)?;
        if !is_owner {
            save_original(&backup, "Command", target.get("")?.as_ref())?;
            save_original(&backup, "Delegate", target.get(DELEGATE)?.as_ref())?;
        }
        let old_command = target.get("")?;
        let old_delegate = target.get(DELEGATE)?;
        let old_owner = backup.get("AtlasCommand")?;
        let result = (|| {
            backup.set("AtlasCommand", Some(&command))?;
            target.set("", Some(&command))?;
            target.set(DELEGATE, Some(&Value::text("")))
        })();
        if let Err(error) = result {
            target.set("", old_command.as_ref())?;
            target.set(DELEGATE, old_delegate.as_ref())?;
            backup.set("AtlasCommand", old_owner.as_ref())?;
            return Err(error);
        }
    } else if existing_owner {
        let old_command = original(&backup, "Command")?;
        let old_delegate = original(&backup, "Delegate")?;
        let installed = target.get("")?;
        target.set("", old_command.as_ref())?;
        if let Err(error) = target.set(DELEGATE, old_delegate.as_ref()) {
            target.set("", installed.as_ref())?;
            return Err(error);
        }
        // Close the target handle before optionally removing the empty key so
        // an empty HKCU\...\command key does not shadow HKLM defaults.
        let remove_empty_target = old_command.is_none() && old_delegate.is_none();
        drop(target);
        if remove_empty_target {
            let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide(target_path).as_ptr()) };
        }
        // Only remove our private backup after both original values are restored.
        check(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(backup_path).as_ptr()) })?;
    }
    Ok(())
}

/// Call on an initialized COM apartment after the startup shell work settles.
pub fn free_unused_com_libraries() {
    unsafe {
        windows::Win32::System::Com::CoFreeUnusedLibraries();
    }
}

pub fn double_click_interval_ms() -> u32 {
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() }
}

/// Open a local file or folder with its default Windows Shell association via
/// `ShellExecuteExW` on an STA thread (never `cmd /c start`, which spawns a
/// console intermediary and triggers Windows Photos' "trusted source" warning
/// on Windows 11 26H2).
pub fn shell_open_file(path: &Path) -> io::Result<()> {
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::UI::{
        Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    };

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let _com = ComGuard(hr.is_ok());

    let file_wide = wide_os(path.as_os_str());
    let dir_wide = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| wide_os(parent.as_os_str()));

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOASYNC;
    info.lpFile = file_wide.as_ptr();
    info.lpDirectory = dir_wide.as_ref().map_or(null(), |dir| dir.as_ptr());
    info.nShow = SW_SHOWNORMAL;

    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_registry_round_trip_preserves_types_and_newer_owner() {
        let root = format!(r"Software\Atlas\Tests\WinE-{}", std::process::id());
        let target_path = format!(r"{root}\target");
        let backup_path = format!(r"{root}\backup");
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr());
                }
            }
        }
        let _cleanup = Cleanup(root);
        let target = Key::open(&target_path, true).unwrap().unwrap();
        let original = Value {
            kind: REG_EXPAND_SZ,
            bytes: Value::text("%SystemRoot%\\explorer.exe").bytes,
        };
        target.set("", Some(&original)).unwrap();
        let exe = Path::new(r"C:\Atlas Test\atlas.exe");
        set_enabled_at(&target_path, &backup_path, exe, None, true).unwrap();
        set_enabled_at(&target_path, &backup_path, exe, None, true).unwrap();
        assert_eq!(target.get("").unwrap(), Some(command(exe).unwrap()));
        set_enabled_at(&target_path, &backup_path, exe, None, false).unwrap();
        assert_eq!(target.get("").unwrap(), Some(original));
        assert_eq!(target.get(DELEGATE).unwrap(), None);
        set_enabled_at(&target_path, &backup_path, exe, None, true).unwrap();
        let other = Value::text("other.exe");
        target.set("", Some(&other)).unwrap();
        assert!(set_enabled_at(&target_path, &backup_path, exe, None, false).is_err());
        assert_eq!(target.get("").unwrap(), Some(other.clone()));
        // Re-enabling Atlas after another app took over succeeds, backs up the
        // newer owner, and restores it if Atlas is disabled afterwards (#103).
        set_enabled_at(&target_path, &backup_path, exe, None, true).unwrap();
        assert_eq!(target.get("").unwrap(), Some(command(exe).unwrap()));
        set_enabled_at(&target_path, &backup_path, exe, None, false).unwrap();
        assert_eq!(target.get("").unwrap(), Some(other));
    }

    #[test]
    fn folder_handler_round_trip_cleans_up_created_key() {
        let root = format!(r"Software\Atlas\Tests\FolderOpen-{}", std::process::id());
        let target_path = format!(r"{root}\command");
        let backup_path = format!(r"{root}\backup");
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr());
                }
            }
        }
        let _cleanup = Cleanup(root);
        let exe = Path::new(r"C:\Atlas Test\atlas.exe");
        set_enabled_at(&target_path, &backup_path, exe, Some("\"%1\""), true).unwrap();
        let opened = Key::open(&target_path, false).unwrap().unwrap();
        assert_eq!(
            opened.get("").unwrap(),
            Some(Value::text(r#""C:\Atlas Test\atlas.exe" "%1""#))
        );
        assert_eq!(opened.get(DELEGATE).unwrap(), Some(Value::text("")));
        drop(opened);
        set_enabled_at(&target_path, &backup_path, exe, Some("\"%1\""), false).unwrap();
        assert!(Key::open(&target_path, false).unwrap().is_none());
        assert!(Key::open(&backup_path, false).unwrap().is_none());
    }
}
