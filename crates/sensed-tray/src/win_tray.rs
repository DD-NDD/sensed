//! Apple/SF-Symbols-inspired Win32 notification-area tray indicator for `sensed`.
//!
//! Features:
//! - Per-monitor DPI v2 awareness and exact `SM_CXSMICON` rendering (16/20/24/32px)
//! - Top-down 32-bpp `CreateDIBSection` (`BITMAPV5HEADER`) with padded 1-bpp AND mask
//! - Native Windows 11 dark-mode context menu (`uxtheme.dll` ordinals 135/136)
//! - Taskbar theme adaptation via `SystemUsesLightTheme`
//! - Native `CheckMenuRadioItem(MF_BYPOSITION)` radio bullets and non-blocking restart.

#![allow(unsafe_code)]

use crate::icon::{IconVisualState, render_icon_size_themed};
use crate::ipc::{
    DaemonStatus, INLINE_PROFILE_LIMIT, PolledState, derive_icon_state, format_footer_label,
    format_header, format_profile_submenu_label, format_subtitle, format_tooltip,
    humanize_profile_name,
};
use crate::update::{
    CHECK_INTERVAL, INITIAL_CHECK_DELAY, UpdateInfo, check_latest_release, open_release_page,
};
use std::cell::RefCell;
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, FreeLibrary, GENERIC_READ, GENERIC_WRITE, GetLastError,
    HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BITMAPINFO, BITMAPV5HEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING, ReadFile, WriteFile};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetSystemMetricsForDpi,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuRadioItem, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, HICON, ICONINFO, KillTimer, MF_BYPOSITION, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SM_CXSMICON, SetForegroundWindow, SetTimer, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, TranslateMessage, WM_APP, WM_DESTROY, WM_DPICHANGED, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW,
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
    icon_size: i32,
    dark_panel: bool,
    available_update: Option<UpdateInfo>,
    update_rx: Option<std::sync::mpsc::Receiver<UpdateInfo>>,
    last_visual: Option<IconVisualState>,
    taskbar_created_msg: u32,
}

thread_local! {
    static APP: RefCell<TrayApp> = RefCell::new(TrayApp {
        polled: PolledState::default(),
        hicon: null_mut(),
        icon_size: 16,
        dark_panel: true,
        available_update: None,
        update_rx: None,
        last_visual: None,
        taskbar_created_msg: 0,
    });
}

fn to_wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

/// Reads Windows 11 taskbar theme (`SystemUsesLightTheme`: `0` dark, `1` light).
fn detect_dark_taskbar() -> bool {
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = to_wide("SystemUsesLightTheme");
    let mut data: u32 = 0;
    let mut size: u32 = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut data).cast::<c_void>(),
            &raw mut size,
        )
    };
    if rc == 0 { data == 0 } else { true }
}

fn current_tray_icon_size() -> i32 {
    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let sm = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    sm.clamp(16, 64)
}

/// Enables native Windows 10/11 dark-mode context menus via `uxtheme.dll` ordinals 135/136.
fn enable_dark_mode_menus(flush_only: bool) {
    let lib_name = to_wide("uxtheme.dll");
    let hmod = unsafe { LoadLibraryW(lib_name.as_ptr()) };
    if hmod.is_null() {
        return;
    }
    unsafe {
        if !flush_only && let Some(sym) = GetProcAddress(hmod, 135_usize as *const u8) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(sym);
            // 1 = AllowDark
            let _ = set_mode(1);
        }
        if let Some(sym) = GetProcAddress(hmod, 136_usize as *const u8) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(sym);
            flush();
        }
        let _ = FreeLibrary(hmod);
    }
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

fn build_hicon(visual: IconVisualState, size: i32, dark_panel: bool) -> HICON {
    let sz = size.clamp(16, 64);
    let argb = render_icon_size_themed(visual, sz, dark_panel);

    let mut hdr: BITMAPV5HEADER = unsafe { std::mem::zeroed() };
    hdr.bV5Size = u32::try_from(std::mem::size_of::<BITMAPV5HEADER>()).unwrap_or(0);
    hdr.bV5Width = sz;
    // Negative height = top-down DIB matching row order of `argb`.
    hdr.bV5Height = -sz;
    hdr.bV5Planes = 1;
    hdr.bV5BitCount = 32;
    hdr.bV5Compression = BI_BITFIELDS;
    hdr.bV5RedMask = 0x00FF_0000;
    hdr.bV5GreenMask = 0x0000_FF00;
    hdr.bV5BlueMask = 0x0000_00FF;
    hdr.bV5AlphaMask = 0xFF00_0000;

    let mut bits: *mut c_void = null_mut();
    let color_bmp = unsafe {
        CreateDIBSection(
            null_mut(),
            (&raw const hdr).cast::<BITMAPINFO>(),
            DIB_RGB_COLORS,
            &raw mut bits,
            null_mut(),
            0,
        )
    };
    if !color_bmp.is_null() && !bits.is_null() {
        let len = argb.len();
        let dst = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), len) };
        for (src_px, dst_px) in argb
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            // Straight [A, R, G, B] -> straight [B, G, R, A] for CreateIconIndirect.
            dst_px[0] = src_px[3];
            dst_px[1] = src_px[2];
            dst_px[2] = src_px[1];
            dst_px[3] = src_px[0];
        }
    }

    // Properly word-aligned 1-bpp AND mask buffer for any icon size.
    let sz_usize = usize::try_from(sz).unwrap_or(32);
    let row_bytes = sz_usize.div_ceil(16) * 2;
    let mask_bytes = vec![0_u8; row_bytes * sz_usize];
    let mask_bmp = unsafe { CreateBitmap(sz, sz, 1, 1, mask_bytes.as_ptr().cast::<c_void>()) };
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

fn refresh_tray(hwnd: HWND, add: bool, force_icon: bool) {
    let polled = poll_state_sync();
    let (title, body) = format_tooltip(&polled);
    let tip = format!("{title}\n{body}");
    let dark_panel = detect_dark_taskbar();
    let icon_size = current_tray_icon_size();

    APP.with(|cell| {
        let mut app = cell.borrow_mut();
        let need_icon = force_icon
            || app.hicon.is_null()
            || app.last_visual != Some(polled.visual)
            || app.dark_panel != dark_panel
            || app.icon_size != icon_size;
        if need_icon {
            let new_icon = build_hicon(polled.visual, icon_size, dark_panel);
            if !app.hicon.is_null() {
                unsafe {
                    let _ = DestroyIcon(app.hicon);
                }
            }
            app.hicon = new_icon;
            app.icon_size = icon_size;
            app.dark_panel = dark_panel;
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

fn restart_daemon_async() {
    std::thread::spawn(|| {
        let _ = send_pipe("daemon.stop");
        for _ in 0..30 {
            if send_pipe("status.get").is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        spawn_daemon();
    });
}

fn append_profile_radios(target: *mut c_void, first_pos: u32, snapshot: &PolledState) {
    let st_opt = snapshot.status.as_ref();
    let ipc_up = st_opt.is_some();
    let is_manual = st_opt.is_some_and(|s| s.profile_source == "manual");
    let gray_if_down = if ipc_up { 0 } else { MF_GRAYED };
    let auto_lbl = to_wide(&crate::ipc::format_auto_profile_label(st_opt));
    let mut checked_pos = first_pos;
    unsafe {
        let _ = AppendMenuW(
            target,
            MF_STRING | gray_if_down,
            ID_PROFILE_AUTO,
            auto_lbl.as_ptr(),
        );
        for (idx, slug) in snapshot.profiles.iter().enumerate() {
            let lbl = to_wide(&humanize_profile_name(slug));
            let pos = first_pos + u32::try_from(idx + 1).unwrap_or(0);
            if is_manual && st_opt.is_some_and(|s| s.active_profile == *slug) {
                checked_pos = pos;
            }
            let _ = AppendMenuW(
                target,
                MF_STRING | gray_if_down,
                ID_PROFILE_BASE + idx,
                lbl.as_ptr(),
            );
        }
        if ipc_up {
            let last_pos = first_pos + u32::try_from(snapshot.profiles.len()).unwrap_or(0);
            let _ = CheckMenuRadioItem(target, first_pos, last_pos, checked_pos, MF_BYPOSITION);
        }
    }
}

fn poll_pending_update() {
    APP.with(|cell| {
        let mut app = cell.borrow_mut();
        let mut latest = None;
        if let Some(ref rx) = app.update_rx {
            while let Ok(upd) = rx.try_recv() {
                latest = Some(upd);
            }
        }
        if let Some(upd) = latest {
            app.available_update = Some(upd);
        }
    });
}

fn spawn_update_checker() {
    let (upd_tx, upd_rx) = std::sync::mpsc::channel::<UpdateInfo>();
    APP.with(|cell| cell.borrow_mut().update_rx = Some(upd_rx));
    let _ = std::thread::Builder::new()
        .name("sensed-tray-update".to_owned())
        .spawn(move || {
            std::thread::sleep(INITIAL_CHECK_DELAY);
            loop {
                if let Some(info) = check_latest_release()
                    && upd_tx.send(info).is_err()
                {
                    break;
                }
                std::thread::sleep(CHECK_INTERVAL);
            }
        });
}

fn populate_menu(menu: *mut c_void, snapshot: &PolledState, available_update: Option<&UpdateInfo>) {
    let st_opt = snapshot.status.as_ref();
    let ipc_up = st_opt.is_some();
    let connected = st_opt.is_some_and(|s| s.phase == "running");
    let gray_if_down = if ipc_up { 0 } else { MF_GRAYED };

    let hdr = to_wide(&format_header(st_opt));
    let sub = to_wide(&format_subtitle(st_opt));
    let test_lbl = to_wide("Test Vibration");
    let upd_ver = available_update.map(|u| u.version.as_str());
    let about_lbl = to_wide(&format_footer_label(upd_ver));
    let about_flags = MF_STRING | if upd_ver.is_some() { 0 } else { MF_GRAYED };
    let quit_lbl = to_wide("Quit Tray");

    unsafe {
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, ID_HEADER, hdr.as_ptr());
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, ID_SUBTITLE, sub.as_ptr());
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());

        if snapshot.profiles.len() > INLINE_PROFILE_LIMIT {
            let sub_menu = CreatePopupMenu();
            if !sub_menu.is_null() {
                append_profile_radios(sub_menu, 0, snapshot);
                let sub_lbl = to_wide(&format_profile_submenu_label(st_opt));
                let _ = AppendMenuW(
                    menu,
                    MF_POPUP | gray_if_down,
                    sub_menu as usize,
                    sub_lbl.as_ptr(),
                );
            }
        } else {
            append_profile_radios(menu, 3, snapshot);
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let _ = AppendMenuW(
            menu,
            MF_STRING | if connected { 0 } else { MF_GRAYED },
            ID_TEST_VIBRATE,
            test_lbl.as_ptr(),
        );
        if ipc_up {
            let r_lbl = to_wide("Restart Service");
            let s_lbl = to_wide("Stop Service");
            let _ = AppendMenuW(menu, MF_STRING, ID_RESTART, r_lbl.as_ptr());
            let _ = AppendMenuW(menu, MF_STRING, ID_STOP, s_lbl.as_ptr());
        } else {
            let st_lbl = to_wide("Start Service");
            let _ = AppendMenuW(menu, MF_STRING, ID_START, st_lbl.as_ptr());
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let _ = AppendMenuW(menu, about_flags, ID_ABOUT, about_lbl.as_ptr());
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, quit_lbl.as_ptr());
    }
}

fn show_context_menu(hwnd: HWND) {
    // Refresh live state immediately before opening (matches Linux about_to_show).
    poll_pending_update();
    refresh_tray(hwnd, false, false);
    let (snapshot, avail_upd) = APP.with(|cell| {
        let app = cell.borrow();
        (app.polled.clone(), app.available_update.clone())
    });
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    populate_menu(menu, &snapshot, avail_upd.as_ref());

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
        ID_RESTART => restart_daemon_async(),
        ID_ABOUT => {
            if let Some(upd) = avail_upd {
                open_release_page(&upd.url);
            }
        }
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
    refresh_tray(hwnd, false, false);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = APP.with(|cell| cell.borrow().taskbar_created_msg);
    if taskbar_msg != 0 && msg == taskbar_msg {
        let (upd_tx, upd_rx) = std::sync::mpsc::channel::<UpdateInfo>();
        APP.with(|cell| cell.borrow_mut().update_rx = Some(upd_rx));
        let _ = std::thread::Builder::new()
            .name("sensed-tray-update".to_owned())
            .spawn(move || {
                std::thread::sleep(INITIAL_CHECK_DELAY);
                loop {
                    if let Some(info) = check_latest_release()
                        && upd_tx.send(info).is_err()
                    {
                        break;
                    }
                    std::thread::sleep(CHECK_INTERVAL);
                }
            });

        refresh_tray(hwnd, true, true);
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
        WM_SETTINGCHANGE => {
            enable_dark_mode_menus(true);
            refresh_tray(hwnd, false, true);
            0
        }
        WM_DPICHANGED => {
            refresh_tray(hwnd, false, true);
            0
        }
        WM_TIMER => {
            poll_pending_update();
            refresh_tray(hwnd, false, false);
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
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let mutex_name = to_wide(r"Local\sensed-tray-singleton");
    let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    if !mutex.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return Ok(());
    }

    enable_dark_mode_menus(false);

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

    spawn_update_checker();

    refresh_tray(hwnd, true, true);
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
