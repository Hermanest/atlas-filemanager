//! Win+E shortcut helper: a lightweight `WH_KEYBOARD_LL` listener process.
//! - Packaged (MSIX) builds start it through `windows.startupTask`. Writes zero
//!   registry keys and requires no `unvirtualizedResources` capability;
//!   uninstalling the MSIX package automatically terminates the helper and
//!   removes the startup task, restoring Windows Explorer's default Win+E
//!   behavior immediately.
//! - Unpackaged (Inno) builds start it from a per-user Startup-folder shortcut (managed in
//!   `integration.rs`) alongside the Explorer CLSID override, because newer
//!   Windows 11 builds can launch File Explorer for Win+E directly without
//!   consulting that CLSID's shell verbs.
use std::{
    ffi::OsStr,
    io,
    mem::{size_of, zeroed},
    os::windows::{ffi::OsStrExt, process::CommandExt},
    process::Command,
    ptr::null,
    sync::{
        atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering},
        mpsc, OnceLock,
    },
    time::{Duration, Instant},
};
use windows::{
    core::HSTRING,
    ApplicationModel::{StartupTask, StartupTaskState},
    Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT,
        WAIT_OBJECT_0, WPARAM,
    },
    System::{
        LibraryLoader::GetModuleHandleW,
        SystemInformation::GetTickCount64,
        Threading::{
            CreateMutexW, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
            CREATE_NO_WINDOW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        },
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
            KEYEVENTF_KEYUP, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
            VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            AllowSetForegroundWindow, CallNextHookEx, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW, GetWindowThreadProcessId,
            PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowTextW, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, ASFW_ANY, HC_ACTION,
            KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_APP, WM_CLOSE, WM_DESTROY,
            WM_ENDSESSION, WM_KEYDOWN, WM_KEYUP, WM_POWERBROADCAST, WM_QUERYENDSESSION,
            WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSEXW, WS_EX_TOOLWINDOW,
        },
    },
};

pub(super) const HELPER_ARG: &str = "--atlas-win-e-helper";
/// Passed when Atlas explicitly spawns the helper for the current session so it
/// does not race a momentarily stale `StartupTask::State()` right after enabling.
pub(super) const SESSION_ARG: &str = "--atlas-win-e-session";
const STARTUP_TASK_ID: &str = "AtlasWinEHelper";
const MUTEX_NAME: &str = r"Local\AtlasWinEHelperMutex_CuberLabs";
const WINDOW_CLASS: &str = "AtlasWinEHelperWindow_CuberLabs";
/// Unpackaged (Inno) helpers use their own names so a packaged Atlas never
/// finds, closes or blocks an installer build's helper (and vice versa) when
/// both are installed.
const UNPACKAGED_MUTEX_NAME: &str = r"Local\AtlasWinEHelperMutex_CuberLabs_Unpackaged";
const UNPACKAGED_WINDOW_CLASS: &str = "AtlasWinEHelperWindow_CuberLabs_Unpackaged";
const WM_LAUNCH_ATLAS: u32 = WM_APP + 1;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const VK_E: u32 = b'E' as u32;
/// Unassigned virtual key (same mask-key convention as AutoHotkey/PowerToys)
/// injected while Win is still physically held so releasing Win does not open
/// the Start menu. Sent asynchronously from `helper_wnd_proc`, NEVER inside
/// `WH_KEYBOARD_LL`, to avoid `LowLevelHooksTimeout` silent unhooking.
const VK_WIN_MASK: u16 = 0xE8;
const ATLAS_MASK_EXTRA_INFO: usize = 0x4154_4C53_5745; // "ATLSWE"
const LAUNCH_DEBOUNCE: Duration = Duration::from_millis(250);
pub(super) const HELPER_SYNC_TIMEOUT: Duration = Duration::from_millis(4000);

static HELPER_HWND: AtomicIsize = AtomicIsize::new(0);
static HELPER_HOOK: AtomicIsize = AtomicIsize::new(0);
static E_SUPPRESSED: AtomicBool = AtomicBool::new(false);
/// Tick timestamp (`GetTickCount64`) when LWIN/RWIN was last pressed (`0` = released).
/// Only overrides `GetAsyncKeyState` within `TRACKED_WIN_GRACE_MS` so fast chords never
/// race while missed key-ups across Lock Screen (`Win+L`) or UAC auto-heal immediately.
static TRACKED_LWIN_DOWN_MS: AtomicU64 = AtomicU64::new(0);
static TRACKED_RWIN_DOWN_MS: AtomicU64 = AtomicU64::new(0);
const TRACKED_WIN_GRACE_MS: u64 = 200;
static LAUNCH_TX: OnceLock<mpsc::Sender<()>> = OnceLock::new();

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct MtaScope(bool);
impl Drop for MtaScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Run WinRT `StartupTask` operations on a dedicated MTA thread so calling
/// `IAsyncOperation::get()` never blocks or deadlocks an STA UI thread.
fn run_on_mta<T: Send + 'static>(
    action: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    std::thread::spawn(move || {
        let _mta = MtaScope(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
        action()
    })
    .join()
    .map_err(|_| io::Error::other("Win+E startup task worker panicked"))?
}

fn winrt_err(error: windows::core::Error) -> io::Error {
    io::Error::other(error.to_string())
}

fn query_startup_task_state() -> io::Result<StartupTaskState> {
    run_on_mta(|| {
        let task = StartupTask::GetAsync(&HSTRING::from(STARTUP_TASK_ID))
            .map_err(winrt_err)?
            .get()
            .map_err(winrt_err)?;
        task.State().map_err(winrt_err)
    })
}

fn is_state_enabled(state: StartupTaskState) -> bool {
    state == StartupTaskState::Enabled || state == StartupTaskState::EnabledByPolicy
}

fn window_class() -> &'static str {
    if super::is_packaged() {
        WINDOW_CLASS
    } else {
        UNPACKAGED_WINDOW_CLASS
    }
}

fn mutex_name() -> &'static str {
    if super::is_packaged() {
        MUTEX_NAME
    } else {
        UNPACKAGED_MUTEX_NAME
    }
}

/// Find this flavor's helper window. The helper sets the window title to the
/// class name only after its keyboard hook is installed, so a found window
/// means the hook is live.
pub(super) fn find_helper_window() -> HWND {
    let class_name = wide(window_class());
    // The helper window is a hidden top-level window (not message-only) so it
    // receives system broadcasts such as WM_POWERBROADCAST.
    unsafe { FindWindowExW(0, 0, class_name.as_ptr(), class_name.as_ptr()) }
}

/// Full path of the executable that owns a helper window.
pub(super) fn helper_executable(hwnd: HWND) -> Option<std::path::PathBuf> {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    let process = OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0 == 0 {
        return None;
    }
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    } == 0
    {
        return None;
    }
    buffer.truncate(len as usize);
    Some(std::path::PathBuf::from(
        <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&buffer),
    ))
}

/// True when this process runs with the full token of a split (UAC) admin
/// session, e.g. when an already elevated setup started it. A helper must not
/// hook the keyboard from there: the Atlas windows it opens on Win+E would
/// inherit administrator rights, and an unelevated Atlas could not close it.
/// Accounts without a split token (UAC off) report `TokenElevationTypeDefault`.
/// Errors when the token cannot be queried; callers then do not start a helper.
pub(super) fn running_elevated_split_token() -> io::Result<bool> {
    use windows_sys::Win32::{
        Security::{GetTokenInformation, TokenElevationType, TokenElevationTypeFull, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut token = 0;
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(token);
    let mut elevation_type = 0;
    let mut len = 0;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevationType,
            (&mut elevation_type as *mut i32).cast(),
            size_of::<i32>() as u32,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(elevation_type == TokenElevationTypeFull)
}

pub(super) fn spawn_helper_process() -> io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    Command::new(exe)
        .args([HELPER_ARG, SESSION_ARG])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

pub(super) fn wait_for_helper_state(want_running: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let running = find_helper_window() != 0;
        if running == want_running {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether a helper process of this flavor is alive. The helper holds its
/// mutex from before its keyboard hook is installed until it exits, so this
/// also sees a helper that is still starting and has no findable window yet.
fn helper_mutex_exists() -> bool {
    use windows_sys::Win32::{Storage::FileSystem::SYNCHRONIZE, System::Threading::OpenMutexW};
    let name = wide(mutex_name());
    let mutex = OwnedHandle(unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) });
    mutex.0 != 0
}

/// Close this flavor's helper and wait until its process has exited, within
/// one overall deadline.
pub(super) fn stop_helper_process() -> io::Result<()> {
    let deadline = Instant::now() + HELPER_SYNC_TIMEOUT * 2;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let hwnd = find_helper_window();
    if hwnd != 0 {
        // Open the helper process before closing its window so callers such as
        // the uninstaller's `--atlas-restore-win-e` return only once atlas.exe
        // is no longer running and can be deleted or replaced.
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        let process = OwnedHandle(if pid == 0 {
            0
        } else {
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) }
        });
        if unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) } == 0 {
            // Read the error first. A helper that exited on its own since it
            // was found is not a failure; anything else (for example
            // ERROR_ACCESS_DENIED from an elevated helper) is.
            let error = io::Error::last_os_error();
            let gone = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd) } == 0
                || (process.0 != 0
                    && unsafe { WaitForSingleObject(process.0, 0) } == WAIT_OBJECT_0);
            if !gone {
                return Err(error);
            }
        } else {
            let window_closed = wait_for_helper_state(false, remaining());
            let exited = if process.0 == 0 {
                window_closed
            } else {
                let wait =
                    unsafe { WaitForSingleObject(process.0, remaining().as_millis() as u32) };
                wait == WAIT_OBJECT_0
            };
            if !exited {
                return Err(helper_exit_timeout());
            }
        }
    }
    // An unpackaged helper that was still starting had no window to close. It
    // exits on its own at its post-hook recheck once the registration is gone
    // (callers stop the helper last), so wait for its process too.
    if !super::is_packaged() {
        while helper_mutex_exists() {
            if remaining().is_zero() {
                return Err(helper_exit_timeout());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

fn helper_exit_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Atlas Win+E shortcut helper did not exit in time",
    )
}

/// Read packaged Win+E status from the MSIX `StartupTask` and keep the
/// background helper synchronized (e.g. restarting it after a Store update or
/// stopping it if the user disabled the startup task in Windows Settings).
/// When Windows policy blocks `StartupTask` (`DisabledByPolicy`), fall back to
/// reporting whether the session shortcut helper is actively running.
pub(super) fn packaged_win_e_enabled() -> io::Result<bool> {
    let state = query_startup_task_state()?;
    let running = find_helper_window() != 0;
    if state == StartupTaskState::DisabledByPolicy {
        return Ok(running);
    }
    let enabled = is_state_enabled(state);
    if enabled && !running {
        let _ = spawn_helper_process();
    } else if !enabled && running {
        let hwnd = find_helper_window();
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
    Ok(enabled)
}

/// Enable or disable the packaged Win+E shortcut helper via `StartupTask`.
/// If Windows policy disables packaged startup tasks (`DisabledByPolicy`),
/// still start/stop the session shortcut helper so `Win+E` works immediately.
pub(super) fn set_packaged_win_e_enabled(enabled: bool) -> io::Result<()> {
    if enabled {
        let state = run_on_mta(|| {
            let task = StartupTask::GetAsync(&HSTRING::from(STARTUP_TASK_ID))
                .map_err(winrt_err)?
                .get()
                .map_err(winrt_err)?;
            let current = task.State().map_err(winrt_err)?;
            if current == StartupTaskState::Disabled {
                task.RequestEnableAsync()
                    .map_err(winrt_err)?
                    .get()
                    .map_err(winrt_err)
            } else {
                Ok(current)
            }
        })?;
        let rollback_startup_task = match state {
            StartupTaskState::Enabled | StartupTaskState::EnabledByPolicy => true,
            // Policy-restricted or tweaked Windows PCs block StartupTask registration;
            // still run the helper for the current session so Win+E works immediately.
            StartupTaskState::DisabledByPolicy => false,
            StartupTaskState::DisabledByUser => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Atlas Win+E startup task is disabled in Windows Settings -> Apps -> Startup",
                ));
            }
            _ => {
                return Err(io::Error::other(
                    "Could not enable the Atlas Win+E startup task",
                ));
            }
        };
        if find_helper_window() == 0 {
            if let Err(error) = spawn_helper_process() {
                if rollback_startup_task {
                    let _ = disable_startup_task();
                }
                return Err(error);
            }
            if !wait_for_helper_state(true, HELPER_SYNC_TIMEOUT) {
                if rollback_startup_task {
                    let _ = disable_startup_task();
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Atlas Win+E shortcut helper did not start in time",
                ));
            }
        }
        Ok(())
    } else {
        let _ = disable_startup_task();
        if let Err(error) = stop_helper_process() {
            tracing::warn!("Win+E helper: {error}");
        }
        Ok(())
    }
}

fn disable_startup_task() -> io::Result<()> {
    run_on_mta(|| {
        let task = StartupTask::GetAsync(&HSTRING::from(STARTUP_TASK_ID))
            .map_err(winrt_err)?
            .get()
            .map_err(winrt_err)?;
        task.Disable().map_err(winrt_err)
    })
}

/// Pure decision state for the low-level Win+E keyboard hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Modifiers {
    win: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookAction {
    PassThrough,
    SwallowOnly,
    SwallowAndLaunch,
}

#[derive(Debug, Default)]
struct WinEStateMachine {
    e_suppressed: bool,
}

impl WinEStateMachine {
    fn on_key(
        &mut self,
        msg: u32,
        vk_code: u32,
        injected: bool,
        modifiers: Modifiers,
    ) -> HookAction {
        if injected || vk_code != VK_E {
            return HookAction::PassThrough;
        }
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if self.e_suppressed {
                    return HookAction::SwallowOnly;
                }
                if modifiers.win && !modifiers.ctrl && !modifiers.alt && !modifiers.shift {
                    self.e_suppressed = true;
                    HookAction::SwallowAndLaunch
                } else {
                    HookAction::PassThrough
                }
            }
            WM_KEYUP | WM_SYSKEYUP => {
                if self.e_suppressed {
                    self.e_suppressed = false;
                    HookAction::SwallowOnly
                } else {
                    HookAction::PassThrough
                }
            }
            _ => HookAction::PassThrough,
        }
    }
}

fn tracked_win_is_fresh(slot: &AtomicU64, now_ms: u64) -> bool {
    let down_ms = slot.load(Ordering::Relaxed);
    if down_ms == 0 {
        return false;
    }
    if now_ms.saturating_sub(down_ms) <= TRACKED_WIN_GRACE_MS {
        true
    } else {
        slot.store(0, Ordering::Relaxed);
        false
    }
}

fn current_modifiers() -> Modifiers {
    unsafe {
        let now_ms = GetTickCount64();
        let async_lwin = GetAsyncKeyState(i32::from(VK_LWIN)) < 0;
        let async_rwin = GetAsyncKeyState(i32::from(VK_RWIN)) < 0;
        let fresh_lwin = !async_lwin && tracked_win_is_fresh(&TRACKED_LWIN_DOWN_MS, now_ms);
        let fresh_rwin = !async_rwin && tracked_win_is_fresh(&TRACKED_RWIN_DOWN_MS, now_ms);
        Modifiers {
            win: async_lwin || async_rwin || fresh_lwin || fresh_rwin,
            ctrl: GetAsyncKeyState(i32::from(VK_CONTROL)) < 0
                || GetAsyncKeyState(i32::from(VK_LCONTROL)) < 0
                || GetAsyncKeyState(i32::from(VK_RCONTROL)) < 0,
            alt: GetAsyncKeyState(i32::from(VK_MENU)) < 0
                || GetAsyncKeyState(i32::from(VK_LMENU)) < 0
                || GetAsyncKeyState(i32::from(VK_RMENU)) < 0,
            shift: GetAsyncKeyState(i32::from(VK_SHIFT)) < 0
                || GetAsyncKeyState(i32::from(VK_LSHIFT)) < 0
                || GetAsyncKeyState(i32::from(VK_RSHIFT)) < 0,
        }
    }
}

/// Inject an unassigned keystroke (down + up) while Win is still physically held
/// so releasing Win does not open the Start menu.
fn send_win_mask_key() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_WIN_MASK,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: ATLAS_MASK_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_WIN_MASK,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: ATLAS_MASK_EXTRA_INFO,
                },
            },
        },
    ];
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32 && lparam != 0 {
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let injected = (kb.flags & LLKHF_INJECTED) != 0 || kb.dwExtraInfo == ATLAS_MASK_EXTRA_INFO;
        let msg = wparam as u32;
        if !injected {
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if kb.vkCode == u32::from(VK_LWIN) {
                if is_down {
                    TRACKED_LWIN_DOWN_MS
                        .store(unsafe { GetTickCount64() }.max(1), Ordering::Relaxed);
                } else if is_up {
                    TRACKED_LWIN_DOWN_MS.store(0, Ordering::Relaxed);
                }
            } else if kb.vkCode == u32::from(VK_RWIN) {
                if is_down {
                    TRACKED_RWIN_DOWN_MS
                        .store(unsafe { GetTickCount64() }.max(1), Ordering::Relaxed);
                } else if is_up {
                    TRACKED_RWIN_DOWN_MS.store(0, Ordering::Relaxed);
                }
            } else if kb.vkCode == VK_E {
                // If Win was released on a secure desktop (Win+L / UAC) while our hook
                // wasn't called, clear any stale tracked flag when GetAsyncKeyState disagrees
                // only if the last Win press wasn't just received.
                let mut machine = WinEStateMachine {
                    e_suppressed: E_SUPPRESSED.load(Ordering::Relaxed),
                };
                let action = machine.on_key(msg, kb.vkCode, false, current_modifiers());
                E_SUPPRESSED.store(machine.e_suppressed, Ordering::Relaxed);
                match action {
                    HookAction::PassThrough => {}
                    HookAction::SwallowOnly => return 1,
                    HookAction::SwallowAndLaunch => {
                        // NEVER call SendInput synchronously inside WH_KEYBOARD_LL: doing so
                        // re-enters the hook chain and can hit LowLevelHooksTimeout (300 ms),
                        // causing Windows to silently unhook us permanently. Post to our
                        // message window so send_win_mask_key() runs right after we return.
                        let hwnd = HELPER_HWND.load(Ordering::Relaxed);
                        if hwnd != 0 {
                            unsafe {
                                PostMessageW(hwnd, WM_LAUNCH_ATLAS, 0, 0);
                            }
                        }
                        return 1;
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(0, code, wparam, lparam) }
}

fn reinstall_keyboard_hook() {
    TRACKED_LWIN_DOWN_MS.store(0, Ordering::Relaxed);
    TRACKED_RWIN_DOWN_MS.store(0, Ordering::Relaxed);
    E_SUPPRESSED.store(false, Ordering::Relaxed);
    let hinstance = unsafe { GetModuleHandleW(null()) };
    let new_hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hinstance, 0) };
    if new_hook != 0 {
        let prev = HELPER_HOOK.swap(new_hook, Ordering::AcqRel);
        if prev != 0 {
            unsafe {
                UnhookWindowsHookEx(prev);
            }
        }
    }
}

unsafe extern "system" fn helper_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LAUNCH_ATLAS => {
            // Send the Start-menu mask key right outside the LL hook callback while Win is
            // still physically held, then wake the background launcher thread.
            send_win_mask_key();
            if let Some(tx) = LAUNCH_TX.get() {
                let _ = tx.send(());
            }
            0
        }
        WM_POWERBROADCAST => {
            if wparam == PBT_APMRESUMEAUTOMATIC || wparam == PBT_APMRESUMESUSPEND {
                reinstall_keyboard_hook();
            }
            1
        }
        WM_CLOSE => {
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
            0
        }
        WM_DESTROY => {
            HELPER_HWND.store(0, Ordering::Relaxed);
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn launch_atlas_window() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
    }
    if let Ok(child) = Command::new(exe).spawn() {
        unsafe {
            AllowSetForegroundWindow(child.id());
        }
    }
}

/// Entry point for `atlas.exe --atlas-win-e-helper`, invoked either by Windows
/// at logon (packaged: `windows.startupTask`, unpackaged: the per-user Startup
/// shortcut) or by Atlas when the user enables Win+E.
pub(super) fn run_helper(from_session: bool) {
    // When Windows launches the helper at logon, respect Settings / Task Manager
    // if the user disabled the startup task, and exit if Win+E was turned off
    // while a stale unpackaged Startup shortcut still points here. When Atlas just
    // spawned the helper explicitly for the active session (`from_session`),
    // skip the immediate query so we never race a momentarily stale AppModel
    // state cache.
    if !from_session {
        if super::is_packaged() {
            if let Ok(state) = query_startup_task_state() {
                if state == StartupTaskState::Disabled || state == StartupTaskState::DisabledByUser
                {
                    return;
                }
            }
        } else if !super::unpackaged_helper_wanted() {
            return;
        }
    }
    // Never hook from an elevated token, nor when the token cannot be checked.
    if !super::is_packaged() && !matches!(running_elevated_split_token(), Ok(false)) {
        return;
    }
    let mutex_name = wide(mutex_name());
    let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    if mutex == 0 {
        return;
    }
    let _mutex = OwnedHandle(mutex);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    let (tx, rx) = mpsc::channel::<()>();
    let _ = LAUNCH_TX.set(tx);
    let launcher = std::thread::spawn(move || {
        let mut last_launch: Option<Instant> = None;
        while rx.recv().is_ok() {
            // Drain queued duplicates if any arrived together.
            while rx.try_recv().is_ok() {}
            let now = Instant::now();
            if last_launch.is_some_and(|prev| now.duration_since(prev) < LAUNCH_DEBOUNCE) {
                continue;
            }
            last_launch = Some(now);
            launch_atlas_window();
        }
    });

    let hinstance = unsafe { GetModuleHandleW(null()) };
    let class_name = wide(window_class());
    let mut wnd_class: WNDCLASSEXW = unsafe { zeroed() };
    wnd_class.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wnd_class.lpfnWndProc = Some(helper_wnd_proc);
    wnd_class.hInstance = hinstance;
    wnd_class.lpszClassName = class_name.as_ptr();

    if unsafe { RegisterClassExW(&wnd_class) } == 0 {
        return;
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinstance,
            null(),
        )
    };
    if hwnd == 0 {
        unsafe {
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
        return;
    }
    HELPER_HWND.store(hwnd, Ordering::Relaxed);

    let hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hinstance, 0) };
    if hook == 0 {
        unsafe {
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
        HELPER_HWND.store(0, Ordering::Relaxed);
        return;
    }
    HELPER_HOOK.store(hook, Ordering::Release);
    // Publish the window to `find_helper_window()` only now that the hook is live.
    let published = unsafe { SetWindowTextW(hwnd, class_name.as_ptr()) } != 0;
    // Win+E may have been turned off (or the registration rolled back) while this
    // helper was starting, after the caller found no window to close. Re-check
    // now that the window is findable: a later turn-off stops it via the window.
    if !published || (!super::is_packaged() && !super::unpackaged_helper_wanted()) {
        let active_hook = HELPER_HOOK.swap(0, Ordering::AcqRel);
        unsafe {
            if active_hook != 0 {
                UnhookWindowsHookEx(active_hook);
            }
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
        HELPER_HWND.store(0, Ordering::Relaxed);
        return;
    }

    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let active_hook = HELPER_HOOK.swap(0, Ordering::AcqRel);
    if active_hook != 0 {
        unsafe {
            UnhookWindowsHookEx(active_hook);
        }
    }
    HELPER_HWND.store(0, Ordering::Relaxed);
    unsafe {
        UnregisterClassW(class_name.as_ptr(), hinstance);
    }
    // Note: LAUNCH_TX lives in OnceLock, so the helper process exits right after return.
    let _ = launcher;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win_only() -> Modifiers {
        Modifiers {
            win: true,
            ..Default::default()
        }
    }

    #[test]
    fn win_e_press_repeat_and_release_launches_once_and_swallows_cleanly() {
        let mut sm = WinEStateMachine::default();
        assert_eq!(
            sm.on_key(WM_KEYDOWN, VK_E, false, win_only()),
            HookAction::SwallowAndLaunch
        );
        // Key auto-repeat while held must be swallowed without relaunching.
        assert_eq!(
            sm.on_key(WM_KEYDOWN, VK_E, false, win_only()),
            HookAction::SwallowOnly
        );
        // Matching E release is swallowed so the focused app sees no stray key-up.
        assert_eq!(
            sm.on_key(WM_KEYUP, VK_E, false, win_only()),
            HookAction::SwallowOnly
        );
        // Pressing E again while still holding Win launches again.
        assert_eq!(
            sm.on_key(WM_KEYDOWN, VK_E, false, win_only()),
            HookAction::SwallowAndLaunch
        );
        // Releasing Win before E still swallows the orphaned E key-up cleanly.
        assert_eq!(
            sm.on_key(WM_KEYUP, VK_E, false, Modifiers::default()),
            HookAction::SwallowOnly
        );
        // Subsequent plain E passes through untouched.
        assert_eq!(
            sm.on_key(WM_KEYDOWN, VK_E, false, Modifiers::default()),
            HookAction::PassThrough
        );
    }

    #[test]
    fn other_modifiers_other_keys_and_injected_events_pass_through() {
        let mut sm = WinEStateMachine::default();
        // Win+Shift+E, Win+Ctrl+E, Win+Alt+E are untouched.
        assert_eq!(
            sm.on_key(
                WM_KEYDOWN,
                VK_E,
                false,
                Modifiers {
                    win: true,
                    shift: true,
                    ..Default::default()
                }
            ),
            HookAction::PassThrough
        );
        assert_eq!(
            sm.on_key(
                WM_KEYDOWN,
                VK_E,
                false,
                Modifiers {
                    win: true,
                    ctrl: true,
                    ..Default::default()
                }
            ),
            HookAction::PassThrough
        );
        assert_eq!(
            sm.on_key(
                WM_KEYDOWN,
                VK_E,
                false,
                Modifiers {
                    win: true,
                    alt: true,
                    ..Default::default()
                }
            ),
            HookAction::PassThrough
        );
        // Other Win shortcuts (e.g. Win+D) and Win key itself pass through.
        assert_eq!(
            sm.on_key(WM_KEYDOWN, b'D' as u32, false, win_only()),
            HookAction::PassThrough
        );
        assert_eq!(
            sm.on_key(WM_KEYDOWN, u32::from(VK_LWIN), false, win_only()),
            HookAction::PassThrough
        );
        // Injected events are never intercepted.
        assert_eq!(
            sm.on_key(WM_KEYDOWN, VK_E, true, win_only()),
            HookAction::PassThrough
        );
        // Plain E key-up when not suppressed passes through.
        assert_eq!(
            sm.on_key(WM_KEYUP, VK_E, false, Modifiers::default()),
            HookAction::PassThrough
        );
    }

    #[test]
    fn tracked_win_grace_window_covers_fast_chords_and_auto_heals_stale_state() {
        let slot = AtomicU64::new(0);
        assert!(!tracked_win_is_fresh(&slot, 1_000));

        slot.store(1_000, Ordering::Relaxed);
        // Fast Win+E chord within grace window succeeds even before GetAsyncKeyState updates.
        assert!(tracked_win_is_fresh(&slot, 1_050));
        assert!(tracked_win_is_fresh(&slot, 1_200));

        // After Lock Screen (Win+L) or UAC swallows Win key-up, stale state auto-clears.
        assert!(!tracked_win_is_fresh(&slot, 1_500));
        assert_eq!(slot.load(Ordering::Relaxed), 0);
    }
}
