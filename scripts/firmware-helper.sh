#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Downloads and installs Microsoft's firmware for one receiver, for
# InstallFirmware of org.ruxone.Manager1 (docs/dbus.md "Installing firmware").
# ruxone-firmware@.service runs it, one step after the other. The RPM package
# ruxone-firmware has a second unit, ruxone-firmware-download@.service, that
# runs the same steps without a socket: the product ID comes from the unit
# (StandardInputText=) and the answer goes to the journal.
#
#   fetch    without any rights: reads the receiver's product ID from its
#            input, downloads into $RUNTIME_DIRECTORY and checks the hash
#   install  as root: takes that file only if its hash is the pinned one
#
# The driver service asks polkit and checks that the terms were accepted. It is
# the only one that may connect, and all it can say is a product ID. One line
# goes back on the socket: "ok" or "error WORD".
set -euo pipefail

fetcher=/usr/bin/ruxone-us-fetch-firmware
firmware_dir=/usr/lib/firmware
# Far above every known image (about 70 kB); the driver refuses more than this.
max_size=2097152
# Seconds for one run of the fetcher; TimeoutStartSec= of the unit is longer.
limit=150

fail() {
  echo "ruxone-us-firmware-helper: $2" >&2
  echo "error $1"
  exit 1
}

# The fetcher's own messages go to the journal, never to the socket.
fetch_to() {
  # Before the unit's own limit, so that a stalled network gets its answer.
  timeout "$limit" "$fetcher" --accept-terms --pid "$pid" --output "$1" >&2
}

exists() {
  [[ -e $1 || -L $1 ]]
}

stage=${RUNTIME_DIRECTORY:?}
case "${1:-}" in
  fetch)
    pid=
    read -r -t 10 -n 5 pid || true
    [[ $pid =~ ^[0-9a-f]{4}$ ]] || fail request 'expected a product ID'
    # A file that is there is checked by the install step, which never
    # replaces it: no download.
    if ! exists "$firmware_dir/xone_dongle_$pid.bin"; then
      status=0
      fetch_to "$stage" || status=$?
      case $status in
        0) ;;
        1) fail mismatch 'the download is not the expected firmware' ;;
        2 | 126 | 127) fail setup 'the fetcher cannot run or does not know this receiver' ;;
        *) fail download "the download failed ($status)" ;;
      esac
    fi
    printf '%s\n' "$pid" >"$stage/pid"
    ;;
  install)
    # Written by the step without rights: trust nothing in it.
    # In a program of its own: opening a planted FIFO would wait forever.
    pid=$(timeout 10 head -c 4 -- "$stage/pid" | tr -d '\0') || true
    [[ $pid =~ ^[0-9a-f]{4}$ ]] || fail request 'no product ID from the fetch step'
    name=xone_dongle_$pid.bin
    dest=$firmware_dir/$name
    # The fetcher only checks a file that is there and downloads a missing one.
    # Root must not download, so it only gets copies in folders of root's own,
    # where no file can disappear.
    work=''
    check=$(mktemp -d) || fail write 'cannot create a temporary folder'
    # A second signal must not end the cleaning up, as in the fetcher.
    trap 'trap "" HUP INT TERM; rm -rf -- "$check" ${work:+"$work"}' EXIT
    trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
    if ! exists "$dest"; then
      work=$(mktemp -d -- "$firmware_dir/.ruxone-firmware.XXXXXXXX") ||
        fail write "cannot write to $firmware_dir"
      # A private copy first, so that what is checked is what is installed.
      timeout 10 head -c "$max_size" -- "$stage/$name" >"$work/$name" ||
        fail write 'cannot copy the firmware'
      fetch_to "$work" || fail mismatch 'the fetched file is not the expected firmware'
      chmod 0644 -- "$work/$name"
      # Written out before it gets its name: a power cut leaves no half file.
      sync -- "$work/$name" || fail write 'cannot store the firmware'
      # Never over a file that appeared meanwhile; the check below decides.
      ln -T -- "$work/$name" "$dest" || exists "$dest" || fail write "cannot create $dest"
    fi
    exists "$dest" || fail write "$dest disappeared"
    other="$dest is another file; remove it to install the firmware"
    [[ -f $dest && ! -L $dest ]] || fail exists "$other"
    if ! timeout 10 head -c "$max_size" -- "$dest" >"$check/$name"; then
      exists "$dest" || fail write "$dest disappeared"
      # Root without capabilities cannot read every file of another account.
      fail exists "cannot read $dest; remove it to install the firmware"
    fi
    fetch_to "$check" || fail exists "$other"
    # The right file, but the driver service could not read it.
    mode=$(stat -c %a -- "$dest") || fail write "$dest disappeared"
    if ((!(8#$mode & 4))); then
      chmod 0644 -- "$dest" || fail write "cannot make $dest readable"
    fi
    echo ok || true
    ;;
  *)
    echo 'ruxone-firmware@.service or ruxone-firmware-download@.service runs this.' >&2
    echo 'To install firmware yourself:' >&2
    echo "  sudo ${fetcher##*/} --accept-terms" >&2
    exit 2
    ;;
esac
