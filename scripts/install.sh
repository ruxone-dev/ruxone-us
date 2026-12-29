#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
set -euo pipefail

usage() {
  echo "Usage: $0 [--accept-terms]"
  echo 'Builds and installs ruxone-us for one Xbox Wireless receiver on systemd Linux.'
  echo 'It asks before it downloads the receiver firmware from Microsoft.'
  echo '  --accept-terms  do not ask: you accept the Microsoft Terms of Use for the firmware:'
  echo '                  https://www.microsoft.com/en-us/legal/terms-of-use'
}

accept=no
case "$#:${1:-}" in
  0:) ;;
  1:--help|1:-h) usage; exit 0 ;;
  1:--accept-terms) accept=yes ;;
  *) usage >&2; exit 2 ;;
esac

if ((EUID == 0)); then
  echo 'Run this script as your regular user. It calls sudo for system setup.' >&2
  exit 2
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
for tool in cargo make sudo systemctl systemd-sysusers systemd-tmpfiles busctl udevadm sha256sum curl bsdtar; do
  command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 2; }
done
if ! systemctl show --property=Version --value >/dev/null; then
  echo 'The installer needs a running systemd system manager.' >&2
  exit 2
fi

# Ask now, so that the rest runs without the user.
firmware_dir=/usr/lib/firmware
# shellcheck source=scripts/firmware-terms.sh
. scripts/firmware-terms.sh
wanted=$(bash scripts/fetch-firmware.sh --list)
mapfile -t wanted <<<"$wanted"
ask_firmware_terms "$firmware_dir" "${wanted[@]}"

sudo -v
sudo modprobe --dry-run uinput

build_dir=${CARGO_TARGET_DIR:-target}
audio=yes
if ! pkg-config --atleast-version=0.3.49 libpipewire-0.3 2>/dev/null || ! command -v clang >/dev/null; then
  echo 'Continuing without headset sound: it needs clang, pkg-config and the PipeWire development files (0.3.49 or newer).' >&2
  audio=no
fi
CARGO_TARGET_DIR="$build_dir" make build AUDIO=no
if [[ $audio == yes ]] && ! CARGO_TARGET_DIR="$build_dir" make build; then
  echo 'Headset sound could not be built. Continuing without it.' >&2
  audio=no
fi

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
prepare_firmware() {
  local name=xone_dongle_$1.bin
  local firmware="$firmware_dir/$name"
  if [[ -L "$firmware" || ( -e "$firmware" && ! -f "$firmware" ) ]]; then
    echo "Expected a regular firmware file at $firmware." >&2
    return 1
  fi
  if [[ -f "$firmware" ]]; then
    # Only reading needs root; the copy is the user's.
    # shellcheck disable=SC2024
    sudo cat -- "$firmware" > "$stage/$name" || return 1
    chmod 0644 "$stage/$name"
  fi
  if ! bash scripts/fetch-firmware.sh --accept-terms --pid "$1" --output "$stage"; then
    if [[ -f "$firmware" ]]; then
      echo "Restore the correct firmware at $firmware and rerun the installer." >&2
    else
      echo "The firmware for receiver 045e:$1 could not be downloaded." >&2
    fi
    return 1
  fi
}

pids=() missing=()
for pid in "${wanted[@]}"; do
  # Without the user's yes only a file that is already there is used.
  if [[ $accept == no && ! -e $firmware_dir/xone_dongle_$pid.bin && ! -L $firmware_dir/xone_dongle_$pid.bin ]]; then
    missing+=("$pid")
  elif prepare_firmware "$pid"; then
    pids+=("$pid")
  elif ((${#wanted[@]} == 4)) && [[ $pid != 02fe ]]; then
    # No receiver is connected: the rarer ones are optional.
    echo "Continuing without firmware for receiver 045e:$pid." >&2
  else
    exit 1
  fi
done
# No receiver is connected and at least one can be used: no fault to report.
if ((${#wanted[@]} == 4 && ${#pids[@]} && ${#missing[@]})); then
  echo "Continuing without firmware for receiver ${missing[*]/#/045e:}. Only these need it; sudo ruxone-us-fetch-firmware --accept-terms downloads it." >&2
  missing=()
fi

if systemctl is-active --quiet ruxone-us.service; then
  sudo systemctl stop ruxone-us.service
fi
for pid in "${pids[@]}"; do
  name=xone_dongle_$pid.bin
  if [[ $(stat -c '%u:%g:%a' -- "$firmware_dir/$name" 2>/dev/null) != 0:0:644 ]]; then
    sudo mkdir -p -- "$firmware_dir"
    sudo install -o root -g root -m 0644 -T "$stage/$name" "$firmware_dir/$name"
  fi
done
sudo make install DESTDIR= "DAEMON=$build_dir/release/ruxone-usd" \
  "AUDIO=$audio" "AUDIO_PROGRAM=$build_dir/release/ruxone-us-audio"
sudo systemd-sysusers /usr/lib/sysusers.d/ruxone-us.conf
sudo systemctl daemon-reload
sudo busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig
sudo udevadm control --reload
sudo modprobe uinput
sudo modprobe uhid || echo 'Continuing without Chatpads: the kernel module uhid is missing.' >&2
sudo udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput --sysname-match=uhid --settle
if [[ $audio == yes ]]; then
  systemctl --user daemon-reload && systemctl --user restart ruxone-us-audio.service ||
    echo 'Headset sound starts with your next login.' >&2
fi
for pid in 02e6 02f9 02fe 091e; do
  sudo udevadm trigger --action=add --subsystem-match=usb --attr-match=idVendor=045e --attr-match=idProduct="$pid" --settle
done

# Every receiver, and the driver that has it: ruxone-usd steps back for these
# kernel drivers and never detaches one.
receiver='' free='' holder=''
for dir in /sys/bus/usb/devices/*; do
  [[ -r $dir/idVendor && -r $dir/idProduct && $(<"$dir/idVendor") == 045e ]] || continue
  case $(<"$dir/idProduct") in 02e6 | 02f9 | 02fe | 091e) receiver=yes ;; *) continue ;; esac
  driver=
  for interface in "$dir/${dir##*/}":*.0; do
    [[ -e $interface/driver ]] && driver=$(basename -- "$(readlink -- "$interface/driver")")
  done
  case $driver in ruxone | ruxone_c | xone-dongle) holder=$driver ;; *) free=yes ;; esac
done
switch='To use ruxone-us instead, uninstall that driver or switch it off (docs/install.md "Other drivers"), reboot and replug the receiver.'
if [[ -n $receiver && -z $free ]]; then
  echo "ruxone-us was installed, but the kernel driver $holder has the receiver. $switch" >&2
  firmware_hint ruxone-us-fetch-firmware "${missing[@]}" >&2
  exit 1
fi
for module in ruxone ruxone_c xone_dongle; do
  if modinfo "$module" >/dev/null 2>&1; then
    echo "The kernel driver $module is installed too and takes the receiver when it is plugged in next, unless it is switched off. $switch" >&2
  fi
done
if [[ -z $receiver ]]; then
  echo 'ruxone-us installed. Plug in your receiver to start the service.'
  firmware_hint ruxone-us-fetch-firmware "${missing[@]}"
  exit 0
fi

sudo systemctl start ruxone-us.service
if ((${#missing[@]})); then
  echo 'ruxone-us installed.'
  firmware_hint ruxone-us-fetch-firmware "${missing[@]}"
  exit 0
fi
for ((attempt = 0; attempt < 30; attempt++)); do
  pid=$(systemctl show --property=MainPID --value ruxone-us.service)
  owner=$(busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus \
    GetConnectionUnixProcessID s org.ruxone.Manager1 2>/dev/null) || owner=
  if [[ $pid != 0 && $owner == "u $pid" ]]; then
    # Ready when any receiver is; busy when every receiver is.
    states=
    for path in $(busctl get-property org.ruxone.Manager1 /org/ruxone/Manager1 \
      org.ruxone.Manager1 Receivers 2>/dev/null | grep -o '"/[^"]*"' | tr -d '"'); do
      states+=" $(busctl get-property org.ruxone.Manager1 "$path" \
        org.ruxone.Manager1.Receiver State 2>/dev/null | sed -n 's/^s "\(.*\)"$/\1/p')"
    done
    case " $states " in
      *' ready '*) echo 'ruxone-us installed. Receiver is ready.'; exit 0 ;;
    esac
    others=${states//busy/}
    if [[ -n ${states// /} && -z ${others// /} ]]; then
      echo 'Another driver owns the receiver. See "Problems" in README.md.' >&2; exit 1
    fi
  fi
  sleep 1
done
echo 'ruxone-us was installed, but the receiver did not become ready. See journalctl -u ruxone-us.service.' >&2
exit 1
