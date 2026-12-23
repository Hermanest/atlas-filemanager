//! Explicit, reversible per-user Win+E integration.
//! - Packaged (MSIX) builds use `windows.startupTask` + a lightweight
//!   `WH_KEYBOARD_LL` helper (zero registry writes, clean automatic removal on
//!   uninstall, no `unvirtualizedResources` capability).
//! - Unpackaged (Inno `.exe`) builds use the per-user Explorer CLSID override
//!   with backup restoration on toggle-off and on uninstall (`--atlas-restore-win-e`),
//!   plus the same `WH_KEYBOARD_LL` helper started from a per-user Startup-folder
//!   shortcut.
//!   Newer Windows 11 builds can launch File Explorer for Win+E directly
//!   without consulting the CLSID's shell verbs, so the override alone no
//!   longer catches the shortcut there.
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
/// Records which executable the unpackaged Win+E helper shortcut runs.
const HELPER_BACKUP: &str = r"Software\Atlas\Integration\WinEHelper";
/// Where Task Manager / Settings -> Apps -> Startup record that the user turned
/// a Startup-folder shortcut off (value named after the `.lnk`, binary flags).
const STARTUP_APPROVED_FOLDER: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder";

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
        // Upgrade path for installations that enabled Win+E before the unpackaged
        // shortcut helper existed, and restart path after the helper exited.
        if let Err(error) =
            std::env::current_exe().and_then(|exe| ensure_unpackaged_helper(&exe, &backup))
        {
            tracing::warn!("Win+E helper: could not restore the startup helper: {error}");
        }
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
        // Refuse before touching the CLSID overrides when the helper could not
        // run anyway.
        check_unpackaged_helper_allowed()?;
        set_enabled_at(TARGET, BACKUP, &exe, None, true)?;
        if let Err(err) = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, true) {
            let _ = set_enabled_at(TARGET, BACKUP, &exe, None, false);
            return Err(err);
        }
        if let Err(err) = enable_unpackaged_helper(&exe) {
            let _ = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, false);
            let _ = set_enabled_at(TARGET, BACKUP, &exe, None, false);
            notify_shell_assoc_changed();
            return Err(err);
        }
    } else {
        // Restore the shell commands first, then remove the record and the
        // shortcut, and stop the helper last. An interrupted turn-off then
        // never leaves Win+E owned with a record but no shortcut (which looks
        // like a shortcut the user deleted and is never recovered), and a
        // helper that is still starting sees the registration gone and exits.
        let r1 = set_enabled_at(TARGET, BACKUP, &exe, None, false);
        let r2 = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, false);
        let r0 = unregister_unpackaged_helper();
        let r3 = win_e_helper::stop_helper_process();
        // Whatever was restored must reach Explorer even if a step failed.
        notify_shell_assoc_changed();
        return r1.and(r2).and(r0).and(r3);
    }
    notify_shell_assoc_changed();
    Ok(())
}

/// Shortcut name in the per-user Startup folder (also the value name Windows
/// uses under `StartupApproved\StartupFolder`).
const HELPER_SHORTCUT: &str = "Atlas Win+E.lnk";

/// Initializes COM on the current thread for the shortcut calls below and
/// balances it on drop. A thread already in another apartment keeps it.
struct ComScope(bool);
impl ComScope {
    fn new() -> Self {
        use windows::Win32::System::Com::{
            CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        Self(
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
                .is_ok(),
        )
    }
}
impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

fn helper_shortcut_path() -> io::Result<std::path::PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Startup, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    };
    let folder = unsafe { SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None) }
        .map_err(|error| io::Error::other(error.to_string()))?;
    let text = unsafe { folder.to_string() };
    unsafe { CoTaskMemFree(Some(folder.0 as _)) };
    let text = text.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Path::new(&text).join(HELPER_SHORTCUT))
}

/// What is at the helper shortcut's path.
#[derive(Debug, PartialEq, Eq)]
enum HelperShortcut {
    Missing,
    /// An Atlas helper shortcut (arguments are exactly `--atlas-win-e-helper`)
    /// for the given executable, created by any copy of Atlas.
    Atlas(std::path::PathBuf),
    /// A file with the same name that Atlas did not create (or cannot read):
    /// never overwritten or deleted.
    Foreign,
}

fn read_helper_shortcut(shortcut: &Path) -> HelperShortcut {
    use windows::{
        core::{Interface, HSTRING},
        Win32::{
            System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ},
            UI::Shell::{IShellLinkW, ShellLink},
        },
    };
    if !shortcut.exists() {
        return HelperShortcut::Missing;
    }
    let _com = ComScope::new();
    let read = (|| -> windows::core::Result<(String, String)> {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.cast::<IPersistFile>()?
                .Load(&HSTRING::from(shortcut.as_os_str()), STGM_READ)?;
            let mut path = vec![0u16; 32_768];
            link.GetPath(&mut path, std::ptr::null_mut(), 0)?;
            let mut args = vec![0u16; 32_768];
            link.GetArguments(&mut args)?;
            let text = |buffer: &[u16]| {
                let len = buffer
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(buffer.len());
                String::from_utf16_lossy(&buffer[..len])
            };
            Ok((text(&path), text(&args)))
        }
    })();
    match read {
        Ok((path, args))
            if args.trim() == win_e_helper::HELPER_ARG && launches_atlas(Path::new(&path)) =>
        {
            HelperShortcut::Atlas(std::path::PathBuf::from(path))
        }
        _ => HelperShortcut::Foreign,
    }
}

/// A helper shortcut must start some copy of `atlas.exe`; one with the helper
/// argument that starts another program is not Atlas's to change.
fn launches_atlas(target: &Path) -> bool {
    target
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("atlas.exe"))
}

/// Paths as Windows compares them (case-insensitive, resolving 8.3 short names
/// such as `RUNNER~1` vs `runneradmin` when the files exist on disk).
fn same_path(a: &Path, b: &Path) -> bool {
    if a.as_os_str().to_string_lossy().to_lowercase()
        == b.as_os_str().to_string_lossy().to_lowercase()
    {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => {
            ca.as_os_str().to_string_lossy().to_lowercase()
                == cb.as_os_str().to_string_lossy().to_lowercase()
        }
        _ => false,
    }
}

fn foreign_shortcut_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "The Startup folder already has an unrelated \"Atlas Win+E.lnk\"",
    )
}

/// Refuse to turn Win+E on when the unpackaged helper could not run: from an
/// elevated Atlas, when the user disabled it in Windows' startup apps, or when
/// an unrelated file already uses the shortcut's name.
fn check_unpackaged_helper_allowed() -> io::Result<()> {
    if win_e_helper::running_elevated_split_token()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Reopen Atlas without administrator privileges, then try again.",
        ));
    }
    if unpackaged_helper_disabled_by_user()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Atlas Win+E startup app is disabled in Windows Settings -> Apps -> Startup",
        ));
    }
    if read_helper_shortcut(&helper_shortcut_path()?) == HelperShortcut::Foreign {
        return Err(foreign_shortcut_error());
    }
    Ok(())
}

/// Create (or replace an Atlas) Startup-folder shortcut that runs
/// `"<atlas.exe>" --atlas-win-e-helper` at sign-in. Never overwrites a file
/// with the same name that Atlas did not create.
fn write_helper_shortcut(shortcut: &Path, executable: &Path) -> io::Result<()> {
    use windows::{
        core::{Interface, HSTRING},
        Win32::{
            System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER},
            UI::Shell::{IShellLinkW, ShellLink},
        },
    };
    if read_helper_shortcut(shortcut) == HelperShortcut::Foreign {
        return Err(foreign_shortcut_error());
    }
    let _com = ComScope::new();
    let result = (|| -> windows::core::Result<()> {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(executable.as_os_str()))?;
            link.SetArguments(&HSTRING::from(win_e_helper::HELPER_ARG))?;
            if let Some(parent) = executable.parent() {
                link.SetWorkingDirectory(&HSTRING::from(parent.as_os_str()))?;
            }
            link.SetDescription(&HSTRING::from("Atlas Win+E shortcut helper"))?;
            link.cast::<IPersistFile>()?
                .Save(&HSTRING::from(shortcut.as_os_str()), true)
        }
    })();
    result.map_err(|error| io::Error::other(error.to_string()))
}

/// Delete the helper shortcut if Atlas created it; a same-named file Atlas did
/// not create is left alone.
fn remove_helper_shortcut(shortcut: &Path) -> io::Result<()> {
    if !matches!(read_helper_shortcut(shortcut), HelperShortcut::Atlas(_)) {
        return Ok(());
    }
    #[allow(clippy::disallowed_methods)]
    // reason: one small file, off the render path like the registry writes here
    match std::fs::remove_file(shortcut) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The executable whose helper shortcut Atlas created, recorded next to the
/// Win+E backup so ownership is checked without parsing the `.lnk` file.
fn recorded_helper_executable() -> io::Result<Option<Value>> {
    match Key::open(HELPER_BACKUP, false)? {
        Some(key) => key.get("Executable"),
        None => Ok(None),
    }
}

fn record_helper_executable(executable: Option<&Value>) -> io::Result<()> {
    match executable {
        Some(value) => Key::open(HELPER_BACKUP, true)?
            .expect("created registry key")
            .set("Executable", Some(value)),
        None => check(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(HELPER_BACKUP).as_ptr()) })
            .or_else(|error| {
                if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                    Ok(())
                } else {
                    Err(error)
                }
            }),
    }
}

fn executable_value(executable: &Path) -> io::Result<Value> {
    let text = executable.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Executable path is not Unicode",
        )
    })?;
    Ok(Value::text(text))
}

/// `StartupApproved\StartupFolder` stores a flags DWORD followed by a
/// timestamp; an odd first byte (`03`) means the user disabled the entry,
/// `02`/`06` enabled.
fn startup_approved_disabled(value: Option<&Value>) -> bool {
    value.is_some_and(|value| value.bytes.first().is_some_and(|flags| flags & 1 == 1))
}

/// Whether the user turned the helper off in Task Manager or Settings -> Apps -> Startup.
fn unpackaged_helper_disabled_by_user() -> io::Result<bool> {
    let Some(approved) = Key::open(STARTUP_APPROVED_FOLDER, false)? else {
        return Ok(false);
    };
    Ok(startup_approved_disabled(
        approved.get(HELPER_SHORTCUT)?.as_ref(),
    ))
}

/// Register the unpackaged Win+E shortcut helper to start at sign-in and start
/// it for the current session. Rolls the shortcut back if the helper cannot
/// start. Refuses, like the packaged `DisabledByUser` case, when the user
/// turned the helper off in Windows' startup apps.
fn enable_unpackaged_helper(executable: &Path) -> io::Result<()> {
    check_unpackaged_helper_allowed()?;
    let shortcut = helper_shortcut_path()?;
    let previous = recorded_helper_executable()?;
    let previous_shortcut = read_helper_shortcut(&shortcut);
    let rollback = || {
        let _ = remove_helper_shortcut(&shortcut);
        let _ = record_helper_executable(previous.as_ref());
        // Bring back only an Atlas shortcut that was there before (with its
        // previous target), never one the user had deleted.
        if let HelperShortcut::Atlas(target) = &previous_shortcut {
            let _ = write_helper_shortcut(&shortcut, target);
        }
    };
    let registered = write_helper_shortcut(&shortcut, executable)
        .and_then(|()| record_helper_executable(Some(&executable_value(executable)?)));
    if let Err(error) = registered {
        rollback();
        return Err(error);
    }
    let started = start_own_helper(executable, true);
    if started.is_err() {
        rollback();
    }
    started
}

/// Make sure the running unpackaged helper is this executable's: replaces a
/// helper left running by another copy of Atlas (it would open that copy on
/// Win+E), then starts ours. With `wait`, returns only once the new helper's
/// hook is installed.
fn start_own_helper(executable: &Path, wait: bool) -> io::Result<()> {
    let hwnd = win_e_helper::find_helper_window();
    if hwnd != 0 {
        if win_e_helper::helper_executable(hwnd).as_deref() == Some(executable) {
            return Ok(());
        }
        win_e_helper::stop_helper_process()?;
    }
    let mut child = win_e_helper::spawn_helper_process()?;
    if wait && !wait_for_own_helper(executable) {
        // The helper may still become ready after this check (and pass its own
        // recheck before the caller rolls the registration back): end the
        // process this call started so no hook outlives the failed turn-on.
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Atlas Win+E shortcut helper did not start in time",
        ));
    }
    Ok(())
}

/// Wait until a ready helper window owned by `executable` exists (another
/// copy's helper does not count).
fn wait_for_own_helper(executable: &Path) -> bool {
    let deadline = std::time::Instant::now() + win_e_helper::HELPER_SYNC_TIMEOUT;
    loop {
        let hwnd = win_e_helper::find_helper_window();
        if hwnd != 0 && win_e_helper::helper_executable(hwnd).as_deref() == Some(executable) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(test)]
fn value_text(value: &Value) -> Option<String> {
    let units: Vec<u16> = value
        .bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16(&units).ok()
}

/// Remove the unpackaged helper's record, then its Startup shortcut. Turning
/// Win+E off is global (like restoring the CLSID values), so this removes the
/// registration whichever copy of Atlas created it. Callers restore the CLSID
/// values before this and stop the running helper afterwards with
/// `win_e_helper::stop_helper_process`.
fn unregister_unpackaged_helper() -> io::Result<()> {
    record_helper_executable(None)
        .and_then(|()| helper_shortcut_path())
        .and_then(|shortcut| remove_helper_shortcut(&shortcut))
}

/// Keep an already-enabled unpackaged Win+E integration's helper registered
/// and running. Only acts when this executable is the copy that turned Win+E
/// on and the helper shortcut is missing or was created for it, so a second
/// copy (for example a development build) never takes over the installed
/// copy's registration. Leaves everything alone when the user disabled the
/// helper in Windows' startup apps, or deleted the shortcut Atlas created
/// (only an install that never had one, i.e. Win+E enabled by an older
/// version, gets it created). Idempotent: writes only a missing shortcut and
/// spawns only when this executable's helper isn't running (the helper's
/// mutex drops a racing duplicate).
fn ensure_unpackaged_helper(executable: &Path, backup: &Key) -> io::Result<()> {
    // An elevated Atlas (or one that cannot tell) leaves the helper alone.
    if win_e_helper::running_elevated_split_token().unwrap_or(true)
        || backup.get("AtlasCommand")? != Some(command_with_args(executable, None)?)
        || unpackaged_helper_disabled_by_user()?
    {
        return Ok(());
    }
    let mine = executable_value(executable)?;
    let shortcut = helper_shortcut_path()?;
    match (
        recorded_helper_executable()?,
        read_helper_shortcut(&shortcut),
    ) {
        // A same-named file Atlas did not create is never replaced.
        (_, HelperShortcut::Foreign) => return Ok(()),
        // Another copy's helper shortcut is not this copy's to take over.
        (None, HelperShortcut::Atlas(target)) if !same_path(&target, executable) => {
            return Ok(());
        }
        (None, existing) => {
            write_helper_shortcut(&shortcut, executable)?;
            if let Err(error) = record_helper_executable(Some(&mine)) {
                // Without its record the shortcut would look like one Atlas
                // never created and come back after the user deletes it.
                if existing == HelperShortcut::Missing {
                    let _ = remove_helper_shortcut(&shortcut);
                }
                return Err(error);
            }
        }
        (Some(recorded), _) if recorded != mine => return Ok(()),
        (Some(_), HelperShortcut::Atlas(target)) if same_path(&target, executable) => {}
        // The user deleted the shortcut (or it now points elsewhere).
        (Some(_), _) => return Ok(()),
    }
    start_own_helper(executable, false)
}

/// Whether an unpackaged helper launched at logon or by the installer should
/// keep running: only while Atlas still owns the Win+E override, it was turned
/// on by this executable, and its Startup shortcut is present and not disabled.
fn unpackaged_helper_wanted() -> bool {
    let (Ok(Some(target)), Ok(Some(backup))) = (Key::open(TARGET, false), Key::open(BACKUP, false))
    else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mine = command_with_args(&exe, None);
    owned(&target, &backup).unwrap_or(false)
        && matches!((backup.get("AtlasCommand"), mine), (Ok(Some(owner)), Ok(mine)) if owner == mine)
        // The installer also starts the helper after an update; it must not
        // bring back a helper the user disabled or whose shortcut they deleted.
        && !unpackaged_helper_disabled_by_user().unwrap_or(true)
        && helper_shortcut_path().is_ok_and(|shortcut| {
            matches!(read_helper_shortcut(&shortcut), HelperShortcut::Atlas(target) if same_path(&target, &exe))
        })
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
/// - `--atlas-win-e-helper`: Win+E shortcut listener (packaged and unpackaged).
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
            // Same order as turning Win+E off: shell commands, then record and
            // shortcut, then the helper.
            if let Ok(exe) = std::env::current_exe() {
                let _ = set_enabled_at(TARGET, BACKUP, &exe, None, false);
                let _ = set_enabled_at(TARGET_OPEN, BACKUP_OPEN, &exe, None, false);
                let _ = set_enabled_at(FOLDER_TARGET, FOLDER_BACKUP, &exe, Some("\"%1\""), false);
                notify_shell_assoc_changed();
            }
            let _ = unregister_unpackaged_helper();
            // Stop the helper last (a starting helper sees the registration is
            // gone and exits) and wait for it so the uninstaller can delete atlas.exe.
            let _ = win_e_helper::stop_helper_process();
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
    fn recorded_helper_executable_round_trips_through_value_text() {
        let exe = Path::new(r"C:\Atlas Test\atlas.exe");
        let value = executable_value(exe).unwrap();
        assert_eq!(
            value_text(&value).as_deref(),
            Some(r"C:\Atlas Test\atlas.exe")
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // reason: test fixture files in a temp directory
    fn helper_shortcut_never_replaces_or_removes_a_foreign_file() {
        let dir = std::env::temp_dir().join(format!("atlas-win-e-lnk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shortcut = dir.join(HELPER_SHORTCUT);
        let exe = dir.join("Atlas.exe");
        std::fs::write(&exe, b"").unwrap();
        let other = dir.join("other.exe");
        std::fs::write(&other, b"").unwrap();

        assert_eq!(read_helper_shortcut(&shortcut), HelperShortcut::Missing);
        // The helper argument alone does not make a shortcut Atlas's.
        write_helper_shortcut(&shortcut, &other).unwrap();
        assert_eq!(read_helper_shortcut(&shortcut), HelperShortcut::Foreign);
        remove_helper_shortcut(&shortcut).unwrap();
        assert!(shortcut.exists());
        std::fs::remove_file(&shortcut).unwrap();

        write_helper_shortcut(&shortcut, &exe).unwrap();
        match read_helper_shortcut(&shortcut) {
            HelperShortcut::Atlas(target) => assert!(same_path(&target, &exe)),
            other => panic!("expected an Atlas shortcut, got {other:?}"),
        }
        remove_helper_shortcut(&shortcut).unwrap();
        assert_eq!(read_helper_shortcut(&shortcut), HelperShortcut::Missing);

        // A same-named file Atlas did not create survives write and remove.
        std::fs::write(&shortcut, b"not a shortcut").unwrap();
        assert_eq!(read_helper_shortcut(&shortcut), HelperShortcut::Foreign);
        let error = write_helper_shortcut(&shortcut, &exe).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        remove_helper_shortcut(&shortcut).unwrap();
        assert_eq!(std::fs::read(&shortcut).unwrap(), b"not a shortcut");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_approved_flags_follow_task_manager_toggle() {
        let flags = |first: u8| Value {
            kind: REG_BINARY,
            bytes: vec![first, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        assert!(!startup_approved_disabled(None));
        assert!(!startup_approved_disabled(Some(&flags(0x02))));
        assert!(!startup_approved_disabled(Some(&flags(0x06))));
        assert!(startup_approved_disabled(Some(&flags(0x03))));
        assert!(!startup_approved_disabled(Some(&Value {
            kind: REG_BINARY,
            bytes: Vec::new(),
        })));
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
