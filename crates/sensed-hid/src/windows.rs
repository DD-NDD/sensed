//! Windows HID transport (`SetupAPI` + `HidD_*` + overlapped I/O) and `XInput` reader.
//!
//! Targets the Flydigi APEX 6 Pro vendor HID interface (`UsagePage == 0xFFA0`)
//! and reads standard Xbox-mode buttons/sticks/triggers via `XInputGetState`.

#![allow(unsafe_code)]

use crate::{HidCandidate, HidTransport, UnsupportedDevice};
use sensed_proto::dualsense::{DualSenseInputState, dpad_to_hat};
use sensed_proto::flydigi_v3::{PRODUCT_ID, REPORT_LEN, VENDOR_ID, VENDOR_USAGE_PAGE};
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData, HidD_GetAttributes,
    HidD_GetHidGuid, HidD_GetPreparsedData, HidD_GetProductString, HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER,
    ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, ResetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK, XINPUT_GAMEPAD_DPAD_DOWN,
    XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP,
    XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB, XINPUT_GAMEPAD_RIGHT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
    XINPUT_STATE, XInputGetState,
};

struct OwnedHandle(HANDLE);

// SAFETY: Windows file/event handles are safe to transfer across threads.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: Handle is owned exclusively by this wrapper.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Windows vendor HID transport using persistent heap-allocated overlapped I/O
/// so Reader and Writer actors never deadlock or trigger stack `OVERLAPPED` UAF.
pub struct WindowsHidTransport {
    handle: Arc<OwnedHandle>,
    read_event: OwnedHandle,
    write_event: OwnedHandle,
    read_ov: Box<OVERLAPPED>,
    read_pending: bool,
    read_buf: Box<[u8; 64]>,
}

// SAFETY: `WindowsHidTransport` owns separate overlapped events, heap-allocated
// `OVERLAPPED`, and buffer per instance; the `HANDLE` is shared via `Arc<OwnedHandle>`.
unsafe impl Send for WindowsHidTransport {}

impl WindowsHidTransport {
    /// Opens a Windows HID device interface path (`\\?\hid#...`).
    ///
    /// # Errors
    /// Returns an `io::Error` if opening the device handle or creating events fails.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().collect();
        wide.push(0);
        // SAFETY: `wide` is null-terminated UTF-16 and valid for the duration of the call.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE || raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let read_event = create_manual_event()?;
        let write_event = create_manual_event()?;
        let mut read_ov: Box<OVERLAPPED> = Box::new(unsafe { zeroed() });
        read_ov.hEvent = read_event.0;
        Ok(Self {
            handle: Arc::new(OwnedHandle(raw)),
            read_event,
            write_event,
            read_ov,
            read_pending: false,
            read_buf: Box::new([0_u8; 64]),
        })
    }

    /// Duplicates the transport handle with independent overlapped events for split
    /// Reader/Writer actor threads.
    ///
    /// # Errors
    /// Returns an `io::Error` if `DuplicateHandle` or `CreateEventW` fails.
    pub fn try_clone(&self) -> io::Result<Self> {
        let mut dup: HANDLE = null_mut();
        // SAFETY: Valid current-process handle duplicated with identical access rights.
        let ok = unsafe {
            let proc = GetCurrentProcess();
            DuplicateHandle(
                proc,
                self.handle.0,
                proc,
                &raw mut dup,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let read_event = create_manual_event()?;
        let write_event = create_manual_event()?;
        let mut read_ov: Box<OVERLAPPED> = Box::new(unsafe { zeroed() });
        read_ov.hEvent = read_event.0;
        Ok(Self {
            handle: Arc::new(OwnedHandle(dup)),
            read_event,
            write_event,
            read_ov,
            read_pending: false,
            read_buf: Box::new([0_u8; 64]),
        })
    }
}

impl Drop for WindowsHidTransport {
    fn drop(&mut self) {
        if self.read_pending {
            let mut transferred = 0_u32;
            // SAFETY: Cancel and wait synchronously before dropping `read_ov`/`read_buf`.
            unsafe {
                let _ = CancelIoEx(self.handle.0, &raw const *self.read_ov);
                let _ = GetOverlappedResult(
                    self.handle.0,
                    &raw const *self.read_ov,
                    &raw mut transferred,
                    1,
                );
            }
            self.read_pending = false;
        }
    }
}

fn create_manual_event() -> io::Result<OwnedHandle> {
    // SAFETY: Private manual-reset event (`bManualReset = 1`) as required by Win32 overlapped I/O.
    let ev = unsafe { CreateEventW(null(), 1, 0, null()) };
    if ev.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedHandle(ev))
}

impl HidTransport for WindowsHidTransport {
    fn write_report(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
        let mut ov: OVERLAPPED = unsafe { zeroed() };
        ov.hEvent = self.write_event.0;
        unsafe {
            let _ = ResetEvent(self.write_event.0);
        }
        let mut written: u32 = 0;
        let len = u32::try_from(report.len()).unwrap_or(33);
        // SAFETY: `report` and `ov` stay valid until `GetOverlappedResult` completes.
        let ok = unsafe {
            WriteFile(
                self.handle.0,
                report.as_ptr(),
                len,
                &raw mut written,
                &raw mut ov,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(
                i32::try_from(err).unwrap_or(5),
            ));
        }
        let wait = unsafe { WaitForSingleObject(self.write_event.0, 100) };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: Wait synchronously for cancelled I/O before `ov` leaves stack.
            unsafe {
                let _ = CancelIoEx(self.handle.0, &raw const ov);
                let _ = GetOverlappedResult(self.handle.0, &raw const ov, &raw mut written, 1);
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, "HID write timeout"));
        }
        let ok = unsafe { GetOverlappedResult(self.handle.0, &raw const ov, &raw mut written, 0) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn try_read_report(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read_len: u32 = 0;
        if !self.read_pending {
            unsafe {
                let _ = ResetEvent(self.read_event.0);
            }
            *self.read_ov = unsafe { zeroed() };
            self.read_ov.hEvent = self.read_event.0;
            let cap = u32::try_from(self.read_buf.len()).unwrap_or(64);
            // SAFETY: `read_buf` and `read_ov` are heap-allocated and kept alive until completed/cancelled.
            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    self.read_buf.as_mut_ptr(),
                    cap,
                    &raw mut read_len,
                    &raw mut *self.read_ov,
                )
            };
            if ok != 0 {
                let n = (read_len as usize).min(buf.len()).min(self.read_buf.len());
                buf[..n].copy_from_slice(&self.read_buf[..n]);
                return Ok(n);
            }
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(
                    i32::try_from(err).unwrap_or(5),
                ));
            }
            self.read_pending = true;
        }
        let wait = unsafe { WaitForSingleObject(self.read_event.0, 1) };
        if wait != WAIT_OBJECT_0 {
            return Ok(0);
        }
        let done = unsafe {
            GetOverlappedResult(
                self.handle.0,
                &raw const *self.read_ov,
                &raw mut read_len,
                0,
            )
        };
        self.read_pending = false;
        if done == 0 {
            return Ok(0);
        }
        let n = (read_len as usize).min(buf.len()).min(self.read_buf.len());
        buf[..n].copy_from_slice(&self.read_buf[..n]);
        Ok(n)
    }
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn query_hid_info(path_wide: &[u16]) -> Option<(u16, u16, u16, u16, String)> {
    // SAFETY: Read-only zero-access handle queries VID/PID/UsagePage without grabbing.
    let h = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        return None;
    }
    let _guard = OwnedHandle(h);
    let mut attrs = HIDD_ATTRIBUTES {
        Size: u32::try_from(size_of::<HIDD_ATTRIBUTES>()).unwrap_or(0),
        VendorID: 0,
        ProductID: 0,
        VersionNumber: 0,
    };
    if !unsafe { HidD_GetAttributes(h, &raw mut attrs) } {
        return None;
    }
    let mut preparsed = 0_isize;
    let mut usage_page = 0_u16;
    let mut usage = 0_u16;
    if unsafe { HidD_GetPreparsedData(h, &raw mut preparsed) } {
        let mut caps: HIDP_CAPS = unsafe { zeroed() };
        if unsafe { HidP_GetCaps(preparsed, &raw mut caps) } == HIDP_STATUS_SUCCESS {
            usage_page = caps.UsagePage;
            usage = caps.Usage;
        }
        unsafe {
            let _ = HidD_FreePreparsedData(preparsed);
        }
    }
    let mut name_buf = [0_u16; 128];
    let name = if unsafe {
        HidD_GetProductString(
            h,
            name_buf.as_mut_ptr().cast::<c_void>(),
            u32::try_from(name_buf.len() * 2).unwrap_or(256),
        )
    } {
        wide_to_string(&name_buf)
    } else {
        String::new()
    };
    Some((attrs.VendorID, attrs.ProductID, usage_page, usage, name))
}

fn enumerate_hid_paths() -> Vec<Vec<u16>> {
    let mut guid = unsafe { zeroed() };
    unsafe { HidD_GetHidGuid(&raw mut guid) };
    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            &raw const guid,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if dev_info == -1 || dev_info == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut idx = 0_u32;
    loop {
        let mut if_data: SP_DEVICE_INTERFACE_DATA = unsafe { zeroed() };
        if_data.cbSize = u32::try_from(size_of::<SP_DEVICE_INTERFACE_DATA>()).unwrap_or(0);
        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(dev_info, null(), &raw const guid, idx, &raw mut if_data)
        };
        if ok == 0 {
            let _ = unsafe { GetLastError() == ERROR_NO_MORE_ITEMS };
            break;
        }
        idx += 1;
        let mut needed: u32 = 0;
        unsafe {
            let _ = SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &raw const if_data,
                null_mut(),
                0,
                &raw mut needed,
                null_mut(),
            );
        }
        if needed == 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        let words = (needed as usize).div_ceil(size_of::<u32>()).max(2);
        let mut buf = vec![0_u32; words];
        let detail_ptr = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail_ptr).cbSize = if cfg!(target_pointer_width = "64") {
                8
            } else {
                6
            };
        }
        let ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &raw const if_data,
                detail_ptr,
                needed,
                null_mut(),
                null_mut(),
            )
        };
        if ok != 0 {
            let path_ptr = unsafe { &raw const (*detail_ptr).DevicePath }.cast::<u16>();
            let max_chars = (needed as usize).saturating_sub(4) / 2;
            let slice = unsafe { std::slice::from_raw_parts(path_ptr, max_chars) };
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let mut w = slice[..end].to_vec();
            w.push(0);
            out.push(w);
        }
    }
    unsafe {
        let _ = SetupDiDestroyDeviceInfoList(dev_info);
    }
    out
}

/// Scans Windows HID interfaces for the Flydigi APEX 6 Pro (`0x37D7:0x2502`, `0xFFA0`).
#[must_use]
pub fn discover_apex6_candidates() -> Vec<HidCandidate> {
    let mut out = Vec::new();
    for path_w in enumerate_hid_paths() {
        let Some((vid, pid, usage_page, _usage, _name)) = query_hid_info(&path_w) else {
            continue;
        };
        if vid != VENDOR_ID || pid != PRODUCT_ID || usage_page != VENDOR_USAGE_PAGE {
            continue;
        }
        let path_str = wide_to_string(&path_w);
        let iface = path_str
            .split('&')
            .find_map(|seg| seg.strip_prefix("mi_").or_else(|| seg.strip_prefix("MI_")))
            .unwrap_or("")
            .to_owned();
        out.push(HidCandidate {
            path: PathBuf::from(&path_str),
            vendor_id: vid,
            product_id: pid,
            interface_number: iface,
            serial: String::new(),
            container_id: path_str,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Scans Windows HID interfaces for unsupported Gamepad/Joystick devices (`0x01:0x04/0x05`).
#[must_use]
pub fn discover_unsupported_gamepads(bound_container: Option<&str>) -> Vec<UnsupportedDevice> {
    let mut out = Vec::new();
    for path_w in enumerate_hid_paths() {
        let Some((vid, pid, usage_page, usage, name)) = query_hid_info(&path_w) else {
            continue;
        };
        if usage_page != 0x0001 || !matches!(usage, 0x0004 | 0x0005) {
            continue;
        }
        if (vid == VENDOR_ID && pid == PRODUCT_ID) || (vid == 0x054C && pid == 0x0CE6) {
            continue;
        }
        let path_str = wide_to_string(&path_w);
        if bound_container.is_some_and(|b| b == path_str) {
            continue;
        }
        if out
            .iter()
            .any(|d: &UnsupportedDevice| d.vid == vid && d.pid == pid && d.name == name)
        {
            continue;
        }
        out.push(UnsupportedDevice {
            vid,
            pid,
            name,
            hidraw_path: path_str,
        });
        if out.len() >= 16 {
            break;
        }
    }
    out
}

/// Converts a signed 16-bit `XInput` thumbstick axis into `0..=255` (`128` = center).
#[must_use]
pub fn xinput_axis_to_u8(raw: i16, invert: bool) -> u8 {
    if raw == 0 {
        return 128;
    }
    let val = if invert {
        (-i32::from(raw)).clamp(-32_768, 32_767)
    } else {
        i32::from(raw)
    };
    let scaled = ((val + 32_768) * 255 + 32_767) / 65_535;
    u8::try_from(scaled.clamp(0, 255)).unwrap_or(128)
}

/// Lightweight `XInput` gamepad reader polling slots `0..4`.
#[derive(Debug, Default)]
pub struct WindowsXInputReader {
    state: DualSenseInputState,
    active_slot: Option<u32>,
    last_packet: u32,
}

impl WindowsXInputReader {
    /// Returns the latest normalized [`DualSenseInputState`].
    #[must_use]
    pub const fn state(&self) -> &DualSenseInputState {
        &self.state
    }

    /// Returns `true` if any `XInput` controller slot is connected.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.active_slot.is_some()
    }

    /// Polls `XInput` slots `0..4`; returns `Ok(true)` when button/axis state changed.
    ///
    /// # Errors
    /// Infallible on Windows (`Ok(false)` when no controller is connected).
    pub fn poll(&mut self) -> io::Result<bool> {
        let mut xi: XINPUT_STATE = unsafe { zeroed() };
        let order: [u32; 4] = self
            .active_slot
            .map_or([0, 1, 2, 3], |s| [s, (s + 1) % 4, (s + 2) % 4, (s + 3) % 4]);
        for slot in order {
            let rc = unsafe { XInputGetState(slot, &raw mut xi) };
            if rc == 0 {
                let slot_changed = self.active_slot != Some(slot);
                self.active_slot = Some(slot);
                let changed = slot_changed || xi.dwPacketNumber != self.last_packet;
                self.last_packet = xi.dwPacketNumber;
                let g = xi.Gamepad;
                let mut next = DualSenseInputState {
                    lx: xinput_axis_to_u8(g.sThumbLX, false),
                    ly: xinput_axis_to_u8(g.sThumbLY, true),
                    rx: xinput_axis_to_u8(g.sThumbRX, false),
                    ry: xinput_axis_to_u8(g.sThumbRY, true),
                    l2: g.bLeftTrigger,
                    r2: g.bRightTrigger,
                    ..DualSenseInputState::default()
                };
                let b = g.wButtons;
                next.cross = (b & XINPUT_GAMEPAD_A) != 0;
                next.circle = (b & XINPUT_GAMEPAD_B) != 0;
                next.square = (b & XINPUT_GAMEPAD_X) != 0;
                next.triangle = (b & XINPUT_GAMEPAD_Y) != 0;
                next.l1 = (b & XINPUT_GAMEPAD_LEFT_SHOULDER) != 0;
                next.r1 = (b & XINPUT_GAMEPAD_RIGHT_SHOULDER) != 0;
                next.l2_btn = next.l2 > 32;
                next.r2_btn = next.r2 > 32;
                next.create = (b & XINPUT_GAMEPAD_BACK) != 0;
                next.options = (b & XINPUT_GAMEPAD_START) != 0;
                next.l3 = (b & XINPUT_GAMEPAD_LEFT_THUMB) != 0;
                next.r3 = (b & XINPUT_GAMEPAD_RIGHT_THUMB) != 0;
                let dx = i32::from((b & XINPUT_GAMEPAD_DPAD_RIGHT) != 0)
                    - i32::from((b & XINPUT_GAMEPAD_DPAD_LEFT) != 0);
                let dy = i32::from((b & XINPUT_GAMEPAD_DPAD_DOWN) != 0)
                    - i32::from((b & XINPUT_GAMEPAD_DPAD_UP) != 0);
                next.hat = dpad_to_hat(dx, dy);
                self.state = next;
                return Ok(changed);
            }
        }
        if self.active_slot.is_some() {
            self.active_slot = None;
            self.last_packet = 0;
            self.state = DualSenseInputState::default();
            return Ok(true);
        }
        Ok(false)
    }
}
