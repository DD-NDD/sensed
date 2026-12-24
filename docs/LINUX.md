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
  - `sensed status`
  - `sensed profile list | set <slug> | clear | reload`
  - `sensed rgb --max-writes <n>` (`0` = unlimited)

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
