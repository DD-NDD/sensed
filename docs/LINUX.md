# Linux Setup Guide (`sensed`)

## Requirements
- Linux kernel with `uhid` and `hid-playstation` modules
- PipeWire + WirePlumber (`libpulse-simple.so.0` and `pactl`)
- Rust toolchain (`1.85+`, `edition = "2024"`) if building from source (zero C `-devel` headers needed)

## One-Command Install (Source or Release Archive)
```bash
./scripts/install-linux.sh
```
The script installs `sensed`, `sensed-run`, and `sensed-tray` to `~/.local/bin/`,
copies default configs (without overwriting existing `~/.config/sensed/config.toml`),
installs systemd user units, PipeWire/WirePlumber rules, and the udev rule, then
enables and starts `sensed.service` and `sensed-tray.service`.

## Verify
```bash
~/.local/bin/sensed diagnose
~/.local/bin/sensed list
~/.local/bin/sensed status
```

## Multi-Game Profiles
- Drop `<slug>.toml` into `~/.config/sensed/profiles/` with `exe_names` or `steam_app_ids`.
- For explicit profile pinning on Steam/Proton games (with Steam Input disabled):
  ```
  sensed-run --profile <slug> -- %command%
  ```
- Live IPC controls:
  - `sensed status` (includes `audio_channels`, `audio_haptics_active`, `audio_mode`: `hd_4ch` | `hid_only` | `idle` | `off`)
  - `sensed profile list | set <slug> | clear | reload`
  - `sensed rgb --max-writes <n>` (`0` = unlimited)
  - `sensed calibrate --diagnose-only` (summarizes recent DSP telemetry from `journalctl`)
  - `sensed calibrate` (runs a hardware IMU VCM resonance sweep while `sensed.service` is stopped)

## Optional: Composite USB/IP Mode (`--usbip`) for True 4ch HD Haptics under Wine/Proton
By default `sensed` uses `/dev/uhid` plus a separate PipeWire 4ch null sink (zero root setup).
Some Wine/Proton games only stream 4-channel DualSense HD Audio Haptics when HID and USB Audio
share one composite USB device (`054c:0ce6`).

1. Install `usbip`, load `vhci-hcd`, and grant user `hidraw` access to the virtual DualSense (once):
   ```bash
   sudo dnf install -y usbip
   sudo modprobe vhci-hcd
   echo 'KERNEL=="hidraw*", ATTRS{idVendor}=="054c", ATTRS{idProduct}=="0ce6", MODE="0660", TAG+="uaccess"' | \
     sudo tee /etc/udev/rules.d/71-sensed-dualsense.rules
   sudo udevadm control --reload-rules && sudo udevadm trigger -s hidraw
   ```
2. Stop the default service and launch `--usbip`, then attach from a second terminal:
   ```bash
   systemctl --user stop sensed.service
   sensed daemon --usbip --config ~/.config/sensed/config.toml
   ```
   ```bash
   sudo usbip attach -r 127.0.0.1 -b 1-1
   ```
3. `sensed` paces USB/IP isochronous OUT completions to real-time `48 kHz` (`384 B/ms`) so `vhci-hcd`
   delivers zero-loss 4-channel HD Haptics. Stop with `Ctrl+C` and run `systemctl --user start sensed.service`
   to return to default `/dev/uhid` mode.

## Game Audio Tip
- If a game defaults to routing phone calls, GPS, or police radio to the
  DualSense built-in speaker (`FL`/`FR`), set **Controller speaker → Main output**
  in the game settings (APEX 6 Pro has no built-in speaker; `sensed` consumes
  `RL`/`RR` for haptics).

## Release Packaging
Pushing a `v*` tag (e.g. `git tag v0.1.0 && git push origin v0.1.0`) triggers
`.github/workflows/release.yml` to build and publish
`sensed-<tag>-x86_64-unknown-linux-gnu.tar.gz` and its `.sha256` checksum.

## Uninstall
```bash
./scripts/install-linux.sh --uninstall
```
