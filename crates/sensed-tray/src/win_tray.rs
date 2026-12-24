//! Minimal Win32 notification-area tray indicator for `sensed` on Windows.
//!
//! Reuses the shared procedural SDF icon renderer ([`crate::icon`]) and talks
//! to `sensed.exe` over Named Pipe IPC (`\\.\pipe\sensed`).

#![allow(unsafe_code)]

use crate::icon::{IconVisualState, render_icon_size};
use crate::ipc::{
    DaemonStatus, PolledState, derive_icon_state, format_about_label, format_subtitle,
    format_symbol_header, format_tooltip,
};
use std::cell::RefCell;
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GENERIC_READ, GENERIC_WRITE, GetLastError, HWND,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING, ReadFile, WriteFile};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, HICON, ICONINFO,
    KillTimer, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_APP, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
};

const PIPE_NAME: &str = r"\\.\pipe\sensed";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WM_TRAYICON: u32 = WM_APP + 1;
const TIMER_POLL_ID: usize = 1;
const TRAY_ICON_ID: u32 = 1;

const ID_HEADER: usize = 1;
const ID_SUBTITLE: usize = 2;
const ID_PROFILE_AUTO: usize = 10;
const ID_TEST_VIBRATE: usize = 20;
const ID_START: usize = 30;
const ID_RESTART: usize = 31;
const ID_STOP: usize = 32;
const ID_QUIT: usize = 40;
const ID_ABOUT: usize = 41;
const ID_PROFILE_BASE: usize = 1000;

struct TrayApp {
    polled: PolledState,
    hicon: HICON,
    last_visual: Option<IconVisualState>,
    taskbar_created_msg: u32,
}

thread_local! {
    static APP: RefCell<TrayApp> = RefCell::new(TrayApp {
        polled: PolledState::default(),
        hicon: null_mut(),
        last_visual: None,
        taskbar_created_msg: 0,
    });
}

fn to_wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

fn send_pipe(cmd: &str) -> Option<String> {
    let wide = to_wide(PIPE_NAME);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let payload = format!("{cmd}\n");
    let mut written: u32 = 0;
    let ok = unsafe {
        WriteFile(
            handle,
            payload.as_ptr(),
            u32::try_from(payload.len()).unwrap_or(0),
            &raw mut written,
            null_mut(),
        )
    };
    let mut buf = vec![0_u8; 65_536];
    let mut read_n: u32 = 0;
    if ok != 0 {
        let _ = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                u32::try_from(buf.len()).unwrap_or(65_536),
                &raw mut read_n,
                null_mut(),
            )
        };
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok == 0 {
        None
    } else {
        Some(
            String::from_utf8_lossy(&buf[..read_n as usize])
                .trim()
                .to_owned(),
        )
    }
}

fn poll_state_sync() -> PolledState {
    let Some(raw) = send_pipe("status.get --with-profiles") else {
        return PolledState::default();
    };
    let status = serde_json::from_str::<DaemonStatus>(&raw).ok();
    let profiles = status
        .as_ref()
        .and_then(|s| s.profiles.clone())
        .unwrap_or_default();
    let visual = derive_icon_state(status.as_ref());
    PolledState {
        visual,
        status,
        profiles,
    }
}

fn build_hicon(visual: IconVisualState) -> HICON {
    let size = 32_i32;
    let argb = render_icon_size(visual, size);
    let mut bgra = vec![0_u8; argb.len()];
    for (src, dst) in argb
        .as_chunks::<4>()
        .0
        .iter()
        .zip(bgra.as_chunks_mut::<4>().0.iter_mut())
    {
        // [A, R, G, B] -> [B, G, R, A]
        dst[0] = src[3];
        dst[1] = src[2];
        dst[2] = src[1];
        dst[3] = src[0];
    }
    let mask_bytes = [0_u8; 128];
    let color_bmp = unsafe { CreateBitmap(size, size, 1, 32, bgra.as_ptr().cast::<c_void>()) };
    let mask_bmp = unsafe { CreateBitmap(size, size, 1, 1, mask_bytes.as_ptr().cast::<c_void>()) };
    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let hicon = unsafe { CreateIconIndirect(&raw const info) };
    unsafe {
        if !color_bmp.is_null() {
            let _ = DeleteObject(color_bmp);
        }
        if !mask_bmp.is_null() {
            let _ = DeleteObject(mask_bmp);
        }
    }
    hicon
}

fn copy_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (i, u) in text.encode_utf16().take(127).enumerate() {
        dst[i] = u;
    }
}

fn refresh_tray(hwnd: HWND, add: bool) {
    let polled = poll_state_sync();
    let (title, body) = format_tooltip(&polled);
    let tip = format!("{title}\n{body}");

    APP.with(|cell| {
        let mut app = cell.borrow_mut();
        if app.last_visual != Some(polled.visual) || app.hicon.is_null() {
            let new_icon = build_hicon(polled.visual);
            if !app.hicon.is_null() {
                unsafe {
                    let _ = DestroyIcon(app.hicon);
                }
            }
            app.hicon = new_icon;
            app.last_visual = Some(polled.visual);
        }
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = u32::try_from(std::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(0);
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = app.hicon;
        copy_tip(&mut nid.szTip, &tip);
        let msg = if add { NIM_ADD } else { NIM_MODIFY };
        unsafe {
            let _ = Shell_NotifyIconW(msg, &raw const nid);
        }
        app.polled = polled;
    });
}

fn spawn_daemon() {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("sensed.exe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("sensed.exe"));
    let _ = Command::new(exe)
        .arg("daemon")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

fn restart_daemon() {
    let _ = send_pipe("daemon.stop");
    for _ in 0..30 {
        if send_pipe("status.get").is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    spawn_daemon();
}

fn append_header_rows(menu: *mut c_void, st_opt: Option<&DaemonStatus>) {
    let hdr = to_wide(&format_symbol_header(st_opt));
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, ID_HEADER, hdr.as_ptr());
        if let Some(sub) = format_subtitle(st_opt) {
            let sub_w = to_wide(&sub);
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, ID_SUBTITLE, sub_w.as_ptr());
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
}

fn show_context_menu(hwnd: HWND) {
    let snapshot = APP.with(|cell| cell.borrow().polled.clone());
    let st_opt = snapshot.status.as_ref();
    let ipc_up = st_opt.is_some();
    let connected = st_opt.is_some_and(|s| s.phase == "running");
    let is_manual = st_opt.is_some_and(|s| s.profile_source == "manual");

    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }

    append_header_rows(menu, st_opt);
    unsafe {
        let auto_lbl = to_wide("Auto");
        let auto_flags = MF_STRING
            | if ipc_up && !is_manual { MF_CHECKED } else { 0 }
            | if ipc_up { 0 } else { MF_GRAYED };
        let _ = AppendMenuW(menu, auto_flags, ID_PROFILE_AUTO, auto_lbl.as_ptr());

        for (idx, slug) in snapshot.profiles.iter().enumerate() {
            let lbl = to_wide(slug);
            let checked = is_manual && st_opt.is_some_and(|s| s.active_profile == *slug);
            let flags = MF_STRING
                | if checked { MF_CHECKED } else { 0 }
                | if ipc_up { 0 } else { MF_GRAYED };
            let _ = AppendMenuW(menu, flags, ID_PROFILE_BASE + idx, lbl.as_ptr());
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let test_lbl = to_wide("Test Vibration");
        let _ = AppendMenuW(
            menu,
            MF_STRING | if connected { 0 } else { MF_GRAYED },
            ID_TEST_VIBRATE,
            test_lbl.as_ptr(),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
        if ipc_up {
            let r_lbl = to_wide("Restart");
            let s_lbl = to_wide("Stop");
            let _ = AppendMenuW(menu, MF_STRING, ID_RESTART, r_lbl.as_ptr());
            let _ = AppendMenuW(menu, MF_STRING, ID_STOP, s_lbl.as_ptr());
        } else {
            let st_lbl = to_wide("Start");
            let _ = AppendMenuW(menu, MF_STRING, ID_START, st_lbl.as_ptr());
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let a_lbl = to_wide(&format_about_label());
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, ID_ABOUT, a_lbl.as_ptr());
        let q_lbl = to_wide("Quit");
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, q_lbl.as_ptr());
    }

    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        let _ = GetCursorPos(&raw mut pt);
        let _ = SetForegroundWindow(hwnd);
    }
    let cmd = unsafe {
        TrackPopupMenuEx(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            hwnd,
            null(),
        )
    };
    unsafe {
        let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
        let _ = DestroyMenu(menu);
    }
    if cmd <= 0 {
        return;
    }
    let id = usize::try_from(cmd).unwrap_or(0);
    match id {
        ID_PROFILE_AUTO => {
            let _ = send_pipe("profile.clear");
        }
        ID_TEST_VIBRATE => {
            let _ = send_pipe("haptics.test all");
        }
        ID_START => spawn_daemon(),
        ID_STOP => {
            let _ = send_pipe("daemon.stop");
        }
        ID_RESTART => restart_daemon(),
        ID_QUIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        n if n >= ID_PROFILE_BASE => {
            if let Some(slug) = snapshot.profiles.get(n - ID_PROFILE_BASE) {
                let _ = send_pipe(&format!("profile.set {slug}"));
            }
        }
        _ => {}
    }
    refresh_tray(hwnd, false);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = APP.with(|cell| cell.borrow().taskbar_created_msg);
    if taskbar_msg != 0 && msg == taskbar_msg {
        refresh_tray(hwnd, true);
        return 0;
    }
    match msg {
        WM_TRAYICON => {
            let ev = u32::try_from(lparam & 0xFFFF).unwrap_or(0);
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                show_context_menu(hwnd);
            }
            0
        }
        WM_TIMER => {
            refresh_tray(hwnd, false);
            0
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_POLL_ID);
                let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                nid.cbSize = u32::try_from(std::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(0);
                nid.hWnd = hwnd;
                nid.uID = TRAY_ICON_ID;
                let _ = Shell_NotifyIconW(NIM_DELETE, &raw const nid);
                APP.with(|cell| {
                    let mut app = cell.borrow_mut();
                    if !app.hicon.is_null() {
                        let _ = DestroyIcon(app.hicon);
                        app.hicon = null_mut();
                    }
                });
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mutex_name = to_wide(r"Local\sensed-tray-singleton");
    let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    if !mutex.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return Ok(());
    }

    let taskbar_name = to_wide("TaskbarCreated");
    let taskbar_msg = unsafe { RegisterWindowMessageW(taskbar_name.as_ptr()) };
    APP.with(|cell| cell.borrow_mut().taskbar_created_msg = taskbar_msg);

    let class_name = to_wide("SensedTrayWindow");
    let hinstance = unsafe { GetModuleHandleW(null()) };
    let mut wc: WNDCLASSEXW = unsafe { std::mem::zeroed() };
    wc.cbSize = u32::try_from(std::mem::size_of::<WNDCLASSEXW>()).unwrap_or(0);
    wc.lpfnWndProc = Some(wnd_proc);
    wc.hInstance = hinstance;
    wc.lpszClassName = class_name.as_ptr();
    unsafe {
        let _ = RegisterClassExW(&raw const wc);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        if !mutex.is_null() {
            unsafe {
                let _ = CloseHandle(mutex);
            }
        }
        return Err("CreateWindowExW failed".into());
    }

    // Zero-setup UX: automatically start the background daemon once if it isn't running yet.
    if poll_state_sync().status.is_none() {
        spawn_daemon();
    }

    refresh_tray(hwnd, true);
    unsafe {
        let _ = SetTimer(hwnd, TIMER_POLL_ID, 2000, None);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&raw mut msg, null_mut(), 0, 0) } > 0 {
        unsafe {
            let _ = TranslateMessage(&raw const msg);
            let _ = DispatchMessageW(&raw const msg);
        }
    }
    if !mutex.is_null() {
        unsafe {
            let _ = CloseHandle(mutex);
        }
    }
    Ok(())
}
