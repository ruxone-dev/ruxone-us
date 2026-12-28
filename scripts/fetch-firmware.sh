#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Firmware package URLs, member names, and hashes are derived from xone's
# install/firmware.sh (Copyright 2021 Severin von Wnuck-Lipinski and contributors).
#
# The same script lives in ruxone-us, ruxone and ruxone-c; only the settings
# below differ. The DIGESTS block is ruxone-us crates/firmware/digests.txt,
# checked against ruxone-tools firmware/digests.txt. Never edit it here.
set -euo pipefail

# --- settings: the only lines that differ between the repositories
project=ruxone-us
default_output=/usr/lib/firmware
if [[ ${0##*/} == fetch-firmware.sh ]]; then
  default_output=firmware
fi
# --- end of settings

digests() {
  cat <<'DIGESTS'
# Receiver firmware digests (USB vendor 045e). Generated from
# ruxone-us crates/firmware; never edit a copy by hand.
# pid file cab-member sha256 source-url
02e6 xone_dongle_02e6.bin FW_ACC_00U.bin 080ce4091e53a4ef3e5fe29939f51fd91f46d6a88be6d67eb6e99a5723b3a223 https://catalog.s.download.windowsupdate.com/d/msdownload/update/driver/drvs/2017/03/2ea9591b-f751-442c-80ce-8f4692cdc67b_6b555a3a288153cf04aec6e03cba360afe2fce34.cab
02f9 xone_dongle_02f9.bin FW_ACC_CL.bin 0023a7bae02974834500c665a281e25b1ba52c9226c84989f9084fa5ce591d9b https://catalog.s.download.windowsupdate.com/c/msdownload/update/driver/drvs/2017/06/1dbd7cb4-53bc-4857-a5b0-5955c8acaf71_9081931e7d664429a93ffda0db41b7545b7ac257.cab
02fe xone_dongle_02fe.bin FW_ACC_00U.bin 48084d9fa53b9bb04358f3bb127b7495dc8f7bb0b3ca1437bd24ef2b6eabdf66 https://catalog.s.download.windowsupdate.com/c/msdownload/update/driver/drvs/2017/07/1cd6a87c-623f-4407-a52d-c31be49e925c_e19f60808bdcbfbd3c3df6be3e71ffc52e43261e.cab
091e xone_dongle_091e.bin FW_ACC_BR.bin e2710daf81e7b36d35985348f68a81d18bc537a2b0c508ffdfde6ac3eae1bad7 https://catalog.s.download.windowsupdate.com/d/msdownload/update/driver/drvs/2017/08/aeff215c-3bc4-4d36-a3ea-e14bfa8fa9d2_e58550c4f74a27e51e5cb6868b10ff633fa77164.cab
DIGESTS
}

supported_pids() {
  digests | awk '$1 !~ /^#/ { print $1 }'
}

usage() {
  local pids
  pids=$(supported_pids | paste -sd '|')
  echo "Usage: ${0##*/} --accept-terms [--pid $pids] [--output DIR]"
  echo "       ${0##*/} --list"
  echo "Downloads and verifies Microsoft firmware for $project. No firmware is shipped with $project."
  echo "Default output: $default_output."
  echo 'Without --pid: for each connected receiver, or for every supported one if none is connected.'
  echo '--list prints the product IDs that would be fetched.'
}

# Product IDs of the connected receivers, else every supported one.
wanted_pids() {
  local dev vendor product found=() supported
  supported=$(supported_pids)
  for dev in /sys/bus/usb/devices/*; do
    vendor=$(cat -- "$dev/idVendor" 2>/dev/null) || continue
    product=$(cat -- "$dev/idProduct" 2>/dev/null) || continue
    if [[ $vendor == 045e ]] && grep -qxF -- "$product" <<<"$supported"; then
      found+=("$product")
    fi
  done
  if ((${#found[@]} == 0)); then
    mapfile -t found <<<"$supported"
  fi
  printf '%s\n' "${found[@]}" | sort -u
}

accept=0
pid=
output=$default_output
while (($#)); do
  case "$1" in
    --accept-terms) accept=1; shift ;;
    --pid) pid="${2:?missing PID}"; shift 2 ;;
    --output) output="${2:?missing directory}"; shift 2 ;;
    --list) wanted_pids; exit 0 ;;
    --help|-h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done
if ((accept == 0)); then
  echo 'Read and accept Microsoft Terms of Use before downloading: https://www.microsoft.com/en-us/legal/terms-of-use' >&2
  exit 2
fi
if [[ -z "$pid" ]]; then
  status=0
  for pid in $(wanted_pids); do
    bash -- "${BASH_SOURCE[0]}" --accept-terms --pid "$pid" --output "$output" || status=1
  done
  exit "$status"
fi
entry=
if [[ $pid =~ ^[0-9a-f]{4}$ ]]; then
  entry=$(digests | awk -v pid="$pid" '$1 == pid')
fi
if [[ -z "$entry" ]]; then
  echo "Unsupported PID: $pid" >&2
  exit 2
fi
read -r _ name member expected url extra <<<"$entry"
if [[ $entry == *$'\n'* || -n "$extra" || $name != "xone_dongle_$pid.bin" ||
      ! $member =~ ^FW_ACC_[A-Z0-9]+\.bin$ || ! $expected =~ ^[0-9a-f]{64}$ ||
      $url != https://* ]]; then
  echo "Malformed digest entry for $pid" >&2
  exit 2
fi

command -v sha256sum >/dev/null || { echo 'Missing sha256sum' >&2; exit 2; }
dest="$output/$name"
matches_checksum() {
  local actual
  [[ -f "$1" && ! -L "$1" ]] || return 1
  actual=$(sha256sum < "$1") || return 1
  [[ "${actual%% *}" == "$expected" ]]
}

reuse_existing() {
  if [[ -L "$dest" ]]; then
    echo "Destination is a symlink: $dest" >&2
    return 1
  fi
  if ! matches_checksum "$dest"; then
    echo "Destination exists and is not the expected firmware: $dest" >&2
    return 1
  fi
  local mode
  mode=$(stat -c '%a' -- "$dest") || return 1
  # A system-wide image should be world-readable and writable only by its owner.
  if (( (8#$mode & 0004) == 0 || (8#$mode & 0022) != 0 )); then
    echo "Check permissions for $dest. The installed service needs read access. Use mode 0644 for administrator-owned firmware." >&2
  fi
  echo "Verified existing firmware: $dest"
}

if [[ -e "$dest" || -L "$dest" ]]; then
  reuse_existing
  exit
fi
for tool in curl bsdtar; do
  command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 2; }
done

mkdir -p -- "$output"
work=$(mktemp -d -- "$output/.$project-firmware.XXXXXXXX")
# timeout and a closed terminal send their signal twice. The second one would
# end the shell or rm before the folder is gone.
trap 'trap "" HUP INT TERM; rm -rf -- "$work"' EXIT
trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
curl --fail --location --silent --show-error --proto '=https' --proto-redir '=https' --output "$work/driver.cab" "$url"
bsdtar -xOf "$work/driver.cab" "$member" > "$work/firmware.bin"
if ! matches_checksum "$work/firmware.bin"; then
  echo "Firmware checksum mismatch for $pid" >&2
  exit 1
fi
chmod 0644 "$work/firmware.bin"
if ln -T -- "$work/firmware.bin" "$dest"; then
  echo "Verified firmware: $dest"
elif [[ -e "$dest" || -L "$dest" ]]; then
  reuse_existing
else
  exit 1
fi
