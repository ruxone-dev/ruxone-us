#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# The parts of an installation that files alone cannot do. The packages run it
# as root, and so can you after "make install", "make install-ruxoned" or
# "make install-pads":
#
#   service-setup install ruxone-us|ruxoned|ruxone-pads   after the files are in place
#   service-setup remove  ruxone-us|ruxoned|ruxone-pads   before the files go
#
# "install" makes a receiver and controllers that are plugged in already work
# without a replug or reboot. It is not for upgrades: it would start a service
# that someone stopped, which takes the gamepad away from a running game. Nothing
# here fails a package installation: what does not work now works after the next
# boot.
usage() { echo "Usage: $0 install|remove ruxone-us|ruxoned|ruxone-pads" >&2; exit 2; }
[ $# = 2 ] || usage
case $2 in
  # The other services: the first one shares the firmware download, both share
  # the access to /dev/uinput.
  ruxone-us) twin=/usr/bin/ruxoned neighbour=/usr/bin/ruxone-pads ;;
  ruxoned) twin=/usr/bin/ruxone-usd neighbour=/usr/bin/ruxone-pads ;;
  ruxone-pads) twin=/usr/bin/ruxone-usd neighbour=/usr/bin/ruxoned ;;
  *) usage ;;
esac
case $1 in install | remove) action=$1 ;; *) usage ;; esac
# Building an image, or a container without systemd: the next boot does it all.
[ -d /run/systemd/system ] || exit 0

try() { "$@" || echo "ruxone: this did not work now: $*" >&2; }

# The class devices of the receivers that a kernel module drives.
class_receivers() {
  for dir in /sys/class/ruxone/* /sys/class/ruxone_c/*; do
    [ -e "$dir/pairing" ] && echo "$dir"
  done
}

# The USB interfaces of the controllers that ruxone-pads serves.
pads() {
  for dir in /sys/bus/usb/drivers/xpad/*:*; do
    [ ! -e "$dir" ] || echo "$dir"
  done
}

# The device directories of all receivers.
usb_receivers() {
  for dir in /sys/bus/usb/devices/*; do
    [ "$(cat "$dir/idVendor" 2>/dev/null)" = 045e ] || continue
    case $(cat "$dir/idProduct" 2>/dev/null) in 02e6 | 02f9 | 02fe | 091e) echo "$dir" ;; esac
  done
}

install_service() {
  ! systemctl --quiet is-active "$1.service" || return 0
  # Some package managers do these only after this script. The account comes
  # first, because udev looks it up when it reads the rules.
  account=ruxone-us
  [ "$1" != ruxone-pads ] || account=ruxone-pads
  try systemd-sysusers "/usr/lib/sysusers.d/$account.conf"
  try systemctl daemon-reload
  try busctl --quiet call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig
  try udevadm control --reload
  try modprobe uinput
  if [ "$1" = ruxone-us ]; then
    try modprobe uhid # for the Chatpad
    try udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput --sysname-match=uhid --settle
    [ -n "$(usb_receivers)" ] || return 0
    for pid in 02e6 02f9 02fe 091e; do
      try udevadm trigger --action=add --subsystem-match=usb --attr-match=idVendor=045e --attr-match=idProduct="$pid" --settle
    done
  elif [ "$1" = ruxone-pads ]; then
    try udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput --settle
    [ -n "$(pads)" ] || return 0
    for dir in $(pads); do
      try udevadm trigger --action=add --parent-match="$dir" --subsystem-match=input --settle
    done
  else
    try udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput --settle
    # A receiver with its controllers, their lights and gamepads. No other
    # input device is announced again, nor a headset's sound card, whose
    # mixer would be set back.
    found=no
    for dir in $(class_receivers); do
      try udevadm trigger --action=add --parent-match="$dir" --subsystem-match=ruxone --subsystem-match=ruxone_c --subsystem-match=leds --subsystem-match=input --settle
      found=yes
    done
    [ "$found" = yes ] || return 0
  fi
  # The rules start the service too, except after a removal: systemd then still
  # knows the wish from before and takes it for an old one.
  try systemctl --no-block start "$1.service"
}

# The daemon never takes a receiver from another driver, so say how to keep
# Linux's Wi-Fi driver away. Not when that is done already.
wifi_driver_hint() {
  ! modprobe --showconfig 2>/dev/null |
    grep -Eq '^(blacklist mt76x2u|install mt76x2u (/usr)?/bin/(false|true))([[:space:]]|$)' || return 0
  cat <<'EOF'
ruxone-us: Linux's Wi-Fi driver mt76x2u takes the USB receivers 045e:02fe and
045e:02e6 before ruxone-us can. Receivers built into a PC are not affected.
To switch it off (this also stops Wi-Fi adapters that need it), run
  echo 'blacklist mt76x2u' | sudo tee -a /etc/modprobe.d/ruxone-us.conf
then restart the PC, unplug the receiver for a few seconds and plug it in again.
EOF
}

# Gives a device node back to root. udev leaves it with the account when the
# rules go. Group and mode only for the node whose rule had set them (MODE).
give_back() {
  [ -c "$1" ] && [ "$(stat -c %U "$1")" = ruxone-us ] || return 0
  if [ -z "${2-}" ]; then
    try chown root "$1"
  else
    try chown root:root "$1"
    try chmod "$2" "$1"
  fi
}

remove_service() {
  try systemctl stop "$1.service"
  if [ "$1" = ruxone-us ]; then
    try systemd-tmpfiles --create - <<'UHID_ACL'
a+ /dev/uhid - - - - g:ruxone-us:---
UHID_ACL
    give_back /dev/uhid
    for dir in $(usb_receivers); do
      give_back "$(printf '/dev/bus/usb/%03d/%03d' "$(cat "$dir/busnum")" "$(cat "$dir/devnum")")" 0664
    done
  fi
  if [ "$1" = ruxone-pads ]; then
    # The service has just had the controllers set up again.
    try udevadm settle --timeout=10
    for dir in $(pads); do
      file=$dir/../bConfigurationValue
      [ "$(stat -c %U "$file" 2>/dev/null)" != ruxone-us ] || try chown root "$file"
    done
    for node in $(pads | while read -r dir; do ls "$dir"/input/input*; done 2>/dev/null); do
      case $node in event* | js*) give_back "/dev/input/$node" ;; esac
    done
  # ruxone-us and ruxoned share this. The other one can be there already when a
  # package manager installs one before it removes the other.
  elif [ ! -e "$twin" ]; then
    try systemctl stop ruxone-firmware.socket
  fi
  # All services use the rest.
  [ ! -e "$twin" ] && [ ! -e "$neighbour" ] || return 0
  # Up to 0.2.0 the account owned it, until the first boot after an upgrade.
  give_back /dev/uinput
  try systemd-tmpfiles --create - <<'ACL'
a+ /dev/uinput - - - - g:ruxone-us:---
ACL
}

case $action in
  install)
    install_service "$2"
    [ "$2" != ruxone-us ] || wifi_driver_hint
    ;;
  remove) remove_service "$2" ;;
esac
exit 0
