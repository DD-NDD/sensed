# Windows Setup & Architecture (`sensed`)

`sensed` runs on a single unified `main` branch across Linux and Windows, sharing
protocol codecs, DSP pipeline, trigger shaping, profile parsing, and procedural
tray icons.

## How Windows Works
Because Windows has no built-in `/dev/uhid`, `sensed` hosts a clean-room
**USB/IP v1.1.1 server** on `127.0.0.1:3240` exposing a composite virtual wired
**DualSense (`0x054C:0x0CE6`)**:
- **USB Audio Class 1.0 (4-channel 48 kHz `s16le`)** — Windows `usbaudio.sys`
  automatically enumerates the controller's haptics audio endpoint and streams
  PCM straight into `sensed`'s 2 kHz DSP pipeline (no VB-Cable needed).
- **USB HID (`0x84` IN / `0x03` OUT)** — full input reports, adaptive trigger
  effects, rumble, lightbar, and Feature calibration (`0x05`/`0x08`/`0x09`/`0x20`).
- **Physical controller** — vendor HID (`0xFFA0`) via Win32 `SetupAPI` /
  overlapped I/O for 2 kHz haptics, RGB, IMU, and battery, plus `XInput` for
  buttons, sticks, and triggers.
- **IPC & tray** — Named Pipe (`\\.\pipe\sensed`) + native Win32 system tray
  (`sensed-tray.exe`).

## Prerequisites
1. **Required — `usbip-win2` (signed VHCI driver)**: install from the official
   `usbip-win2` releases so Windows can attach the virtual wired DualSense
   without Test Mode or disabling Secure Boot.
2. **Recommended — `HidHide`**: hide your physical Xbox/XInput controller from
   games so they only see the virtual DualSense (no double input).

## Install (1-Click from Release `.zip`)
1. Download `sensed-<version>-x86_64-pc-windows-msvc.zip` from GitHub Releases
   and extract it.
2. **Double-click `install.cmd`** (or run `.\scripts\install-windows.ps1` in
   PowerShell). It automatically:
   - Installs `sensed.exe`, `sensed-run.exe`, and `sensed-tray.exe` to
     `%LOCALAPPDATA%\sensed\bin` (with default config in `%APPDATA%\sensed`).
   - Checks and auto-installs **`usbip-win2`** (required signed virtual USB
     DualSense driver) and **`HidHide`** (recommended to prevent double input)
     via `winget` — with direct GitHub Releases fallback if `winget` is missing.
   - Automatically configures **`HidHide`** via `HidHideCLI.exe` (whitelists
     `sensed.exe`, hides only `Flydigi APEX 6`, keeps virtual `DualSense`
     visible, and enables device hiding — asks UAC once if not elevated).
   - Adds a Startup shortcut and launches `sensed-tray.exe`.
3. *(If a new driver was installed, reboot once if Windows prompts. Unplug/replug
   your controller once so HidHide rules take effect.)*
4. Click the **`sensed`** icon in the system tray (bottom-right) and choose
   **Start**.
5. **In-game tip:** If a game routes phone calls / GPS / radio to the DualSense
   controller speaker, set **Controller speaker → Main output** (since APEX 6 Pro
   has no built-in speaker). Keep the Windows playback volume for **DualSense
   Wireless Controller** at **100%** (sensed now reports `0 dB` unmuted by default).

### Optional Installer Flags
```powershell
.\scripts\install-windows.ps1 -SkipHidHide         # Skip HidHide
.\scripts\install-windows.ps1 -SkipHidHideConfig   # Skip auto HidHideCLI setup
.\scripts\install-windows.ps1 -SkipDrivers         # Binaries only
.\scripts\install-windows.ps1 -NoStartupShortcut   # Do not auto-start on login
.\scripts\install-windows.ps1 -NoLaunch            # Do not launch tray immediately
```

## Manual / Diagnostic Usage
```powershell
# Run daemon with verbose logs
$env:RUST_LOG = "info"
& "$env:LOCALAPPDATA\sensed\bin\sensed.exe" daemon

# HID-only mode (skip composite USB audio endpoint)
& "$env:LOCALAPPDATA\sensed\bin\sensed.exe" daemon --no-audio

# Pin a profile for a game launch
& "$env:LOCALAPPDATA\sensed\bin\sensed-run.exe" --profile action-shooter "C:\Games\MyGame.exe"

# Status / stop / profile control
& "$env:LOCALAPPDATA\sensed\bin\sensed.exe" status
& "$env:LOCALAPPDATA\sensed\bin\sensed.exe" profile list
& "$env:LOCALAPPDATA\sensed\bin\sensed.exe" stop
```

## Uninstall
```powershell
.\scripts\install-windows.ps1 -Uninstall
```

## Building from Source on Windows
```powershell
cargo build --release --workspace
cargo test --workspace
```
CI builds and tests the full workspace on `windows-latest` and publishes the
Windows `.zip` + `.sha256` alongside the Linux tarball on every `v*` tag.
