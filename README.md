# sensed

A lightweight **MIT-licensed** Rust bridge that lets compatible third-party
controllers experience native **DualSense** feedback (audio haptics, adaptive
triggers, lightbar, battery, and motion) in games.

Currently supports **Flydigi APEX 6 Pro** (USB wired and 2.4 GHz wireless
dongle).

## How It Works

```text
Game (DualSense output: rumble, triggers, LED, 4ch audio haptics)
        │
        ▼
   sensed daemon  ──►  DSP (2 kHz haptics, AGC, soft-knee limiter, trigger shaping)
        │
        ▼
Physical controller  (plus optional tray icon showing status & game profiles)
```

1. Creates a virtual DualSense controller and a 4-channel virtual audio sink.
2. Reads inputs from your physical controller and forwards them to the game.
3. Translates game rumble, adaptive trigger effects, lightbar, and haptics audio
   into realtime commands for your controller.
4. Optionally switches per-game profiles automatically while you play.

## Install

### Linux
See [docs/LINUX.md](docs/LINUX.md) for full details. One-command install (from
source or an extracted release archive):

```bash
./scripts/install-linux.sh
```

### Windows
Extract the release `.zip`, plug in your controller, and **double-click
`install.cmd`** — it installs `sensed`, auto-installs & configures `usbip-win2`
and `HidHide`, and starts the tray icon & daemon automatically. Replug once and
play. See [docs/WINDOWS.md](docs/WINDOWS.md) for details.

## Documentation
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — technical architecture, crates, DSP pipeline, and dev checks
- [docs/LINUX.md](docs/LINUX.md) — full Linux setup, profiles, CLI usage, and uninstall
- [docs/WINDOWS.md](docs/WINDOWS.md) — Windows support status and roadmap

## License
[MIT License](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
