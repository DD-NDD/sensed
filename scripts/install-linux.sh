#!/usr/bin/env bash
set -euo pipefail

if [[ "${EUID}" -eq 0 ]]; then
  echo "Run this script as your normal user (without sudo); it will prompt for sudo when needed." >&2
  exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_USER="${USER:-$(id -un)}"
BIN_DIR="${HOME}/.local/bin"
CFG_DIR="${HOME}/.config/sensed"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
SYSTEMD_DROPIN_DIR="${SYSTEMD_DIR}/sensed.service.d"
WP_DIR="${HOME}/.config/wireplumber/wireplumber.conf.d"
PW_PULSE_DIR="${HOME}/.config/pipewire/pipewire-pulse.conf.d"
UDEV_RULE="/etc/udev/rules.d/70-sensed.rules"
LEGACY_UDEV_RULE="/etc/udev/rules.d/71-sensed-dualsense.rules"
USBIP_MODULES_FILE="/etc/modules-load.d/vhci-hcd.conf"
USBIP_SUDOERS_FILE="/etc/sudoers.d/sensed-usbip"
USBIP_DROPIN_FILE="${SYSTEMD_DROPIN_DIR}/usbip.conf"

UNINSTALL=0
ENABLE_USBIP=1
for arg in "$@"; do
  case "${arg}" in
    --uninstall) UNINSTALL=1 ;;
    --no-usbip) ENABLE_USBIP=0 ;;
    --usbip) ENABLE_USBIP=1 ;;
    --help|-h)
      echo "Usage: $0 [--no-usbip] [--uninstall]"
      echo "Installs sensed, sensed-run, and sensed-tray for the current user."
      echo "By default configures composite USB/IP (vhci-hcd) for native 4ch HD Audio Haptics."
      echo "Pass --no-usbip to stay on /dev/uhid + PipeWire null sink."
      exit 0
      ;;
    *)
      echo "Unknown option: ${arg}" >&2
      exit 1
      ;;
  esac
done

if [[ "${UNINSTALL}" -eq 1 ]]; then
  systemctl --user disable --now sensed-tray.service sensed.service 2>/dev/null || true
  rm -f "${BIN_DIR}/sensed" "${BIN_DIR}/sensed-run" "${BIN_DIR}/sensed-tray"
  rm -f "${SYSTEMD_DIR}/sensed.service" "${SYSTEMD_DIR}/sensed-tray.service" "${USBIP_DROPIN_FILE}"
  rm -f "${WP_DIR}/51-sensed-audio.conf"
  rm -f "${PW_PULSE_DIR}/51-sensed-pulse.conf"
  if [[ -f "${UDEV_RULE}" || -f "${LEGACY_UDEV_RULE}" || -f "${USBIP_MODULES_FILE}" || -f "${USBIP_SUDOERS_FILE}" ]]; then
    sudo rm -f "${UDEV_RULE}" "${LEGACY_UDEV_RULE}" "${USBIP_MODULES_FILE}" "${USBIP_SUDOERS_FILE}"
    sudo udevadm control --reload-rules
  fi
  systemctl --user daemon-reload
  systemctl --user restart pipewire-pulse wireplumber || true
  echo "sensed uninstalled."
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

if [[ "${ENABLE_USBIP}" -eq 1 ]]; then
  USBIP_BIN="$(command -v usbip || true)"
  if [[ -z "${USBIP_BIN}" ]]; then
    echo "Installing usbip for composite USB 4ch HD Audio Haptics..."
    if command -v dnf >/dev/null 2>&1; then
      sudo dnf install -y usbip
    elif command -v apt-get >/dev/null 2>&1; then
      sudo apt-get install -y linux-tools-generic || sudo apt-get install -y usbip
    elif command -v pacman >/dev/null 2>&1; then
      sudo pacman -S --needed --noconfirm usbip
    else
      echo "Warning: could not auto-install usbip; falling back to /dev/uhid mode." >&2
      ENABLE_USBIP=0
    fi
    USBIP_BIN="$(command -v usbip || true)"
  fi
fi

if [[ "${ENABLE_USBIP}" -eq 1 && -n "${USBIP_BIN}" ]]; then
  sudo modprobe vhci-hcd
  echo "vhci-hcd" | sudo tee "${USBIP_MODULES_FILE}" >/dev/null
  sudo rm -f "${LEGACY_UDEV_RULE}"

  TMP_SUDOERS="$(mktemp)"
  trap 'rm -f "${TMP_SUDOERS}"' EXIT
  cat > "${TMP_SUDOERS}" <<EOF
${TARGET_USER} ALL=(root) NOPASSWD: ${USBIP_BIN} attach -r 127.0.0.1 -b 1-1
${TARGET_USER} ALL=(root) NOPASSWD: ${USBIP_BIN} detach -p *
EOF
  chmod 0440 "${TMP_SUDOERS}"
  sudo visudo -cf "${TMP_SUDOERS}"
  sudo install -m 0440 -o root -g root "${TMP_SUDOERS}" "${USBIP_SUDOERS_FILE}"

  mkdir -p "${SYSTEMD_DROPIN_DIR}"
  cat > "${USBIP_DROPIN_FILE}" <<'EOF'
[Service]
ExecStart=
ExecStart=%h/.local/bin/sensed daemon --usbip --config %h/.config/sensed/config.toml
EOF
else
  rm -f "${USBIP_DROPIN_FILE}"
fi

sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=hidraw --subsystem-match=misc

systemctl --user daemon-reload
systemctl --user restart pipewire-pulse wireplumber
systemctl --user enable --now sensed.service sensed-tray.service

echo "sensed installed and running. Verify with: ${BIN_DIR}/sensed diagnose"
