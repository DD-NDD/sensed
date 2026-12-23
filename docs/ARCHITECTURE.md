# Architecture & Technical Overview (`sensed`)

`sensed` is a pure-Rust workspace (`edition = "2024"`, `MIT`) with zero C
development headers required. Hardware-specific drivers sit behind the
`ControllerDriver` trait so future controllers can be added without modifying
DSP, emulation, or profile logic.

## Workspace Layout

| Crate | Purpose |
|---|---|
| `sensed-core` | Shared domain types, `ControllerDriver`, `MotionProcessor`, and `StickMapper` traits |
| `sensed-proto` | Wire protocol codecs, DualSense USB report `0x01`/`0x02` codecs, HID report descriptor, feature reports (`0x05`, `0x08`, `0x09`, `0x20`), RGB RAM-4 codec, and trigger effect decoder/renderer |
| `sensed-dsp` | 2-stage 48 kHz → 2 kHz Blackman-sinc FIR decimator, floating-point Slow Makeup AGC, C1 `tanh` soft-knee limiter, RMS thermal limiter, dual-harmonic transient shaper, and multi-policy trigger arbiter |
| `sensed-profiles` | Zero-dependency TOML parser/comment-preserving patcher, precedence resolver (`manual > wrapper_pin > auto > default`), and Linux/Windows process scanners |
| `sensed-audio` | 4-channel virtual audio sink & capture watchdog (`libpulse-simple.so.0` via dynamic loading + `PULSE_PROP` reconnect guard) |
| `sensed-hid` | HID descriptor filtering, USB ↔ dongle hot-swap selection, `evdev` input reader (`EVIOCGRAB`), dual-actor reader/writer runtime (non-blocking RGB RAM-4 backup/restore), dongle wake re-arm, and unsupported-gamepad detection |
| `sensed-uhid` | Clean-room Linux `/dev/uhid` virtual DualSense backend with mockable `UhidBackend` trait |
| `sensed-cli` | `sensed` daemon/CLI (dedicated IPC worker thread, `4 ms`/`8 ms` non-blocking motor scheduler, `status.json` `0600`) and `sensed-run` launch wrapper |
| `sensed-tray` | Minimal freedesktop/KDE `StatusNotifierItem` tray indicator with multi-resolution SDF icons (`22/32/48/64`), stable FNV-1a menu IDs, and debounced notifications |

## Realtime Data Flow

```text
4ch Virtual Sink ──► sensed-audio (4 ms capture) ──► FIR 2 kHz ──┐
                                                                ├──► sensed-dsp ──► HID Writer (0x57, 250 pkt/s)
Virtual DualSense ◄──► evdev input + IMU ◄── HID Reader (0xEF) ─┘        ▲
       │                                                                 │
       └── Output 0x02 (rumble / triggers / RGB) ────────────────────────┘
```

- **Decoupled IPC:** `sensed-ipc` runs on a dedicated worker thread; the
  realtime loop uses `try_lock()` so diagnostics, file saves, and sysfs scans
  never stall `4 ms` / `8 ms` motor pacing.
- **Non-blocking RGB:** RAM-4 lighting transactions execute asynchronously at
  lower priority than `0x57` / `0x53`, with persistent backup and restore on
  exit.

## Development Checks

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI runs Linux checks (`ubuntu-latest`) and portable crate checks
(`windows-latest`) via `.github/workflows/ci.yml`.
