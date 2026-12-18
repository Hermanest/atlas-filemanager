//! Native Windows system tray (notification area) icon for Atlas.
//!
//! Runs a lightweight hidden Win32 message window on a dedicated background
//! thread so Atlas can stay resident without a taskbar button and open
//! instantly on click or via the tray context menu.

#![allow(unsafe_code)]

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
    IDI_APPLICATION, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WNDCLASSW,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const TRAY_ICON_UID: u32 = 1;

const CMD_OPEN: usize = 1001;
const CMD_NEW_WINDOW: usize = 1002;
const CMD_SETTINGS: usize = 1003;
const CMD_QUIT: usize = 1004;

/// Actions emitted when the user interacts with the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Open,
    NewWindow,
    OpenSettings,
    Quit,
}

/// Localized labels for the tray icon context menu.
#[derive(Debug, Clone)]
pub struct TrayLabels {
    pub open: String,
    pub new_window: String,
    pub settings: String,
    pub quit: String,
}

impl Default for TrayLabels {
    fn default() -> Self {
        Self {
            open: "Open Atlas".to_string(),
            new_window: "New Window".to_string(),
            settings: "Settings".to_string(),
            quit: "Quit Atlas".to_string(),
        }
    }
}

struct TrayState {
    labels: TrayLabels,
    callback: Arc<dyn Fn(TrayCommand) + Send + Sync>,
}

static STATE: OnceLock<Mutex<Option<TrayState>>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn state_lock() -> &'static Mutex<Option<TrayState>> {
    STATE.get_or_init(|| Mutex::new(None))
}

/// Register the tray menu labels and command callback. Safe to call once at startup.
pub fn init(labels: TrayLabels, on_command: impl Fn(TrayCommand) + Send + Sync + 'static) {
    if let Ok(mut guard) = state_lock().lock() {
        *guard = Some(TrayState {
            labels,
            callback: Arc::new(on_command),
        });
    }
}

/// Show or hide the Windows system tray icon immediately.
pub fn set_enabled(enabled: bool) {
    if enabled {
        if RUNNING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = std::thread::Builder::new()
                .name("atlas-tray".into())
                .spawn(run_tray_thread);
        }
    } else if RUNNING.swap(false, Ordering::AcqRel) {
        let hwnd = TRAY_HWND.load(Ordering::Acquire) as HWND;
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
}

/// Remove the tray icon cleanly before process exit.
pub fn shutdown() {
    set_enabled(false);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn emit(cmd: TrayCommand) {
    let cb = state_lock()
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|s| Arc::clone(&s.callback)));
    if let Some(cb) = cb {
        cb(cmd);
    }
}

fn current_labels() -> TrayLabels {
    state_lock()
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|s| s.labels.clone()))
        .unwrap_or_default()
}

unsafe fn make_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let hinstance = GetModuleHandleW(null());
    // Resource ID 1 is the application icon embedded by `winres` / `build.rs`.
    let mut hicon = LoadIconW(hinstance, 1usize as *const u16);
    if hicon == 0 {
        hicon = LoadIconW(0, IDI_APPLICATION);
    }
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = hicon;
    let tip = wide("Atlas");
    let len = tip.len().min(nid.szTip.len());
    nid.szTip[..len].copy_from_slice(&tip[..len]);
    nid
}

unsafe fn add_icon(hwnd: HWND) {
    let nid = make_nid(hwnd);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn remove_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_UID;
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn show_context_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu == 0 {
        return;
    }
    let labels = current_labels();
    let open_w = wide(&labels.open);
    let new_win_w = wide(&labels.new_window);
    let settings_w = wide(&labels.settings);
    let quit_w = wide(&labels.quit);

    let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, open_w.as_ptr());
    let _ = AppendMenuW(menu, MF_STRING, CMD_NEW_WINDOW, new_win_w.as_ptr());
    let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, settings_w.as_ptr());
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_w.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    let _ = GetCursorPos(&mut pt);
    // Required by Win32 so clicking outside the popup menu dismisses it.
    let _ = SetForegroundWindow(hwnd);
    let selected = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    );
    let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
    let _ = DestroyMenu(menu);

    match selected as usize {
        CMD_OPEN => emit(TrayCommand::Open),
        CMD_NEW_WINDOW => emit(TrayCommand::NewWindow),
        CMD_SETTINGS => emit(TrayCommand::OpenSettings),
        CMD_QUIT => emit(TrayCommand::Quit),
        _ => {}
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if taskbar_msg != 0 && msg == taskbar_msg {
        add_icon(hwnd);
        return 0;
    }
    match msg {
        WM_TRAY_CALLBACK => {
            let event = (lparam & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => emit(TrayCommand::Open),
                WM_RBUTTONUP => show_context_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            remove_icon(hwnd);
            let _ = DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            TRAY_HWND.store(0, Ordering::Release);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_tray_thread() {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = wide("AtlasTrayWindowClass");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        let _ = RegisterClassW(&wc);

        let tb_msg = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED_MSG.store(tb_msg, Ordering::Relaxed);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide("AtlasTray").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinstance,
            null_mut(),
        );
        if hwnd == 0 {
            RUNNING.store(false, Ordering::Release);
            return;
        }
        TRAY_HWND.store(hwnd as isize, Ordering::Release);
        add_icon(hwnd);

        // If `set_enabled(false)` raced before `hwnd` was stored, exit immediately.
        if !RUNNING.load(Ordering::Acquire) {
            let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        remove_icon(hwnd);
        TRAY_HWND.store(0, Ordering::Release);
        RUNNING.store(false, Ordering::Release);
    }
}
