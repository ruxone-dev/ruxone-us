# shellcheck shell=bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Used by install.sh. The same file is in ruxone-us, ruxone and ruxone-c.

# ask_firmware_terms DIR PID...
# Sets accept=yes when the user accepts Microsoft's terms for the firmware of
# these receivers. Asks nothing when they already did (--accept-terms) or when
# every file is in DIR. Without a terminal nobody can accept them.
ask_firmware_terms() {
  local dir=$1 pid answer missing=no
  shift
  for pid; do
    [[ -e $dir/xone_dongle_$pid.bin || -L $dir/xone_dongle_$pid.bin ]] || missing=yes
  done
  [[ $accept == no && $missing == yes ]] || return 0
  cat >&2 <<'TEXT'

The receiver needs firmware from Microsoft. It is not part of this driver, but
can be downloaded from Microsoft now. Microsoft's Terms of Use apply to it:

  https://www.microsoft.com/en-us/legal/terms-of-use

TEXT
  if [[ ! -t 0 ]]; then
    echo 'Continuing without the firmware: there is no terminal to ask on, and --accept-terms was not given.' >&2
    return 0
  fi
  read -r -p 'Do you accept these terms? [y/N] ' answer || answer=
  if [[ $answer =~ ^[Yy]([Ee][Ss])?$ ]]; then
    accept=yes
  else
    echo 'Continuing without the firmware.' >&2
  fi
}

# firmware_hint COMMAND PID...
# Says how to get the firmware of these receivers later.
firmware_hint() {
  local command=$1
  shift
  (($#)) || return 0
  echo "Firmware is missing for receiver ${*/#/045e:}. It does not work without it."
  echo 'Install the package xone-dongle-firmware if your distribution has it, or accept the terms and download it with'
  echo "  sudo $command --accept-terms"
}
