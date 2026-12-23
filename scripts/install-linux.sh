#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
CFG_DIR="${HOME}/.config/sensed"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
WP_DIR="${HOME}/.config/wireplumber/wireplumber.conf.d"
PW_PULSE_DIR="${HOME}/.config/pipewire/pipewire-pulse.conf.d"
UDEV_RULE="/etc/udev/rules.d/70-sensed.rules"

if [[ "${1:-}" == "--uninstall" ]]; then
  systemctl --user disable --now sensed-tray.service sensed.service 2>/dev/null || true
  rm -f "${BIN_DIR}/sensed" "${BIN_DIR}/sensed-run" "${BIN_DIR}/sensed-tray"
  rm -f "${SYSTEMD_DIR}/sensed.service" "${SYSTEMD_DIR}/sensed-tray.service"
  rm -f "${WP_DIR}/51-sensed-audio.conf"
  rm -f "${PW_PULSE_DIR}/51-sensed-pulse.conf"
  if [[ -f "${UDEV_RULE}" ]]; then
    sudo rm -f "${UDEV_RULE}"
    sudo udevadm control --reload-rules
  fi
  systemctl --user daemon-reload
  systemctl --user restart pipewire-pulse wireplumber || true
  echo "sensed uninstalled."
  exit 0
fi

if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
  echo "Usage: $0 [--uninstall]"
  echo "Builds (if needed) and installs sensed, sensed-run, and sensed-tray for the current user."
  exit 0
fi

# Prefer prebuilt binaries from an extracted release archive, else build from source.
if [[ -x "${ROOT_DIR}/bin/sensed" && -x "${ROOT_DIR}/bin/sensed-run" && -x "${ROOT_DIR}/bin/sensed-tray" ]]; then
  SRC_BIN="${ROOT_DIR}/bin"
else
  TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
  cargo build --release --workspace --manifest-path "${ROOT_DIR}/Cargo.toml"
  SRC_BIN="${TARGET_DIR}/release"
fi

install -Dm755 "${SRC_BIN}/sensed" "${BIN_DIR}/sensed"
install -Dm755 "${SRC_BIN}/sensed-run" "${BIN_DIR}/sensed-run"
install -Dm755 "${SRC_BIN}/sensed-tray" "${BIN_DIR}/sensed-tray"

if [[ ! -f "${CFG_DIR}/config.toml" ]]; then
  install -Dm644 "${ROOT_DIR}/examples/config.toml" "${CFG_DIR}/config.toml"
fi
mkdir -p "${CFG_DIR}/profiles"
if [[ ! -f "${CFG_DIR}/profiles/action-shooter.toml" ]]; then
  install -Dm644 "${ROOT_DIR}/examples/profiles/action-shooter.toml" "${CFG_DIR}/profiles/action-shooter.toml"
fi

install -Dm644 "${ROOT_DIR}/packaging/linux/sensed.service" "${SYSTEMD_DIR}/sensed.service"
install -Dm644 "${ROOT_DIR}/packaging/linux/sensed-tray.service" "${SYSTEMD_DIR}/sensed-tray.service"
install -Dm644 "${ROOT_DIR}/packaging/linux/51-sensed-audio.conf" "${WP_DIR}/51-sensed-audio.conf"
install -Dm644 "${ROOT_DIR}/packaging/linux/51-sensed-pulse.conf" "${PW_PULSE_DIR}/51-sensed-pulse.conf"

sudo install -Dm644 "${ROOT_DIR}/packaging/linux/70-sensed.rules" "${UDEV_RULE}"
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=hidraw --subsystem-match=misc

systemctl --user daemon-reload
systemctl --user restart pipewire-pulse wireplumber
systemctl --user enable --now sensed.service sensed-tray.service

echo "sensed installed and running. Verify with: ${BIN_DIR}/sensed diagnose"
