# Windows Support (`sensed`)

`sensed` keeps a single unified `main` branch across platforms so protocol codecs,
DSP algorithms, trigger shaping, and profile parsing stay in sync everywhere.

## Crate Status

| Crate | Windows Status | Implementation |
|---|---|---|
| `sensed-core` | Supported | Pure Rust domain types and `ControllerDriver` traits |
| `sensed-proto` | Supported | Pure Rust protocol codecs (`flydigi_v3`, `dualsense`, `lighting`, `trigger_effects`, `hid_descriptor`) |
| `sensed-dsp` | Supported | Pure Rust 2 kHz FIR decimator, AGC, RMS limiter, C1 soft-knee, arbiter, transient shaper |
| `sensed-profiles` | Supported | Pure Rust TOML parser/patcher, precedence resolver, and safe `tasklist` process scanner (`#[cfg(windows)]`) |
| `sensed-hid` | Planned | Windows `SetupAPI` / `HidD_*` / `CreateFileW` + `XInputGetState` backend |
| `sensed-uhid` | Planned | Windows virtual DualSense USB/VHCI backend |
| `sensed-audio` | Planned | WASAPI loopback + 4-channel virtual audio endpoint |
| `sensed-cli` | Planned | Named Pipe IPC (`\\.\pipe\sensed`), console signal handler, startup integration |
| `sensed-tray` | Planned | Win32 `Shell_NotifyIconW` tray reusing `icon.rs` |

## Testing Portable Crates on Windows
CI runs `clippy` and `cargo test` automatically on `windows-latest`:

```powershell
cargo clippy -p sensed-core -p sensed-proto -p sensed-dsp -p sensed-profiles --all-targets -- -D warnings
cargo test -p sensed-core -p sensed-proto -p sensed-dsp -p sensed-profiles
```

## Notes for Hardware Testing
- A Windows VM/container can validate CLI, Named Pipe IPC, process matching, and
  system tray UI, but real USB/dongle 2 kHz haptics, adaptive triggers, and
  WASAPI timing should be verified on bare-metal Windows hardware.
