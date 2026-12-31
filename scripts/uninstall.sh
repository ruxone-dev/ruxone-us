#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Removes what scripts/install.sh installed. Keeps the controller state, the
# service account and the firmware unless asked.
set -euo pipefail

usage() {
  echo "Usage: $0 [--purge] [--firmware] [--dry-run]"
  echo 'Removes ruxone-us installed from source by scripts/install.sh.'
  echo '  --purge     also remove the kept state (/var/lib/ruxone-us: controller ID key,'
  echo '              names, tuning, profiles, wake setting), /etc/ruxone-us and the'
  echo '              ruxone-us service account; the state and the account stay while'
  echo '              ruxoned or ruxone-pads is installed: they use them too'
  echo '  --firmware  also remove the receiver firmware /usr/lib/firmware/xone_dongle_*.bin;'
  echo '              kept while an installed or loaded xone, ruxone or ruxone-c kernel'
  echo '              module or a package still uses it'
  echo '  --dry-run   print the commands that change the system instead of running them'
}

purge=no firmware=no dry_run=no
for arg in "$@"; do
  case $arg in
    --purge) purge=yes ;;
    --firmware) firmware=yes ;;
    --dry-run) dry_run=yes ;;
    --help | -h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
sysfs=/sys firmware_dir=/usr/lib/firmware ruxoned=/usr/bin/ruxoned pads=/usr/bin/ruxone-pads modules_dir=/lib/modules
# The tests point these elsewhere; only a dry run honours that.
if [[ $dry_run == yes ]]; then
  sysfs=${RUXONE_US_TEST_SYSFS:-$sysfs}
  firmware_dir=${RUXONE_US_TEST_FIRMWARE_DIR:-$firmware_dir}
  ruxoned=${RUXONE_US_TEST_RUXONED:-$ruxoned}
  pads=${RUXONE_US_TEST_PADS:-$pads}
  modules_dir=${RUXONE_US_TEST_MODULES_DIR:-$modules_dir}
fi

# Another service of ours that uses the state, the account and /dev/uinput too.
neighbour=
[[ ! -e $pads ]] || neighbour='ruxone-pads, the service for controllers of other drivers,'
[[ ! -e $ruxoned ]] || neighbour='ruxoned, the service of the kernel drivers,'

# Runs a command that changes the system: as root, through sudo when needed.
as_root() {
  if [[ $dry_run == yes ]]; then
    printf '+'; printf ' %q' "$@"; printf '\n'
  elif ((EUID == 0)); then
    "$@"
  else
    sudo "$@"
  fi
}

# Prints the package that owns a path, if a package manager knows one.
package_of() {
  local path=$1
  if command -v pacman >/dev/null && pacman -Qoq -- "$path" 2>/dev/null; then return 0; fi
  if command -v dpkg-query >/dev/null && dpkg-query -S -- "$path" 2>/dev/null | cut -d: -f1; then
    return 0
  fi
  if command -v rpm >/dev/null && rpm -qf --queryformat '%{NAME}\n' -- "$path" 2>/dev/null; then
    return 0
  fi
  return 1
}

if package=$(package_of /usr/bin/ruxone-usd); then
  echo "ruxone-us is installed by the package ${package%%$'\n'*}. Remove it with your package manager." >&2
  echo 'Afterwards this script can still remove the kept state (--purge) and the firmware (--firmware).' >&2
  exit 1
fi

for tool in make systemctl systemd-tmpfiles; do
  command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 2; }
done
if ((EUID != 0)) && [[ $dry_run == no ]]; then
  command -v sudo >/dev/null || { echo 'Missing sudo' >&2; exit 2; }
  sudo -v
fi

# Headset sound runs in each user's session. Stop it for the user running this;
# in other sessions it ends at their next login.
user=${SUDO_USER:-}
if ((EUID != 0)); then
  if [[ $dry_run == yes ]]; then
    echo '+ systemctl --user stop ruxone-us-audio.service'
  else
    systemctl --user stop ruxone-us-audio.service 2>/dev/null || true
  fi
elif [[ -n $user && $user != root ]]; then
  as_root systemctl --user --machine="$user@" stop ruxone-us-audio.service 2>/dev/null || true
fi

# Also when it waits to restart after a failure, which is not "active".
if [[ $(systemctl show --property=LoadState --value ruxone-us.service 2>/dev/null) == loaded ]]; then
  as_root systemctl stop ruxone-us.service
fi
if getent group ruxone-us >/dev/null; then
  as_root systemd-tmpfiles --create - <<'UHID_ACL'
a+ /dev/uhid - - - - g:ruxone-us:---
UHID_ACL
fi
# ruxoned uses it too and then keeps it.
if [[ ! -e $ruxoned && $(systemctl show --property=LoadState --value ruxone-firmware.socket 2>/dev/null) == loaded ]]; then
  as_root systemctl stop ruxone-firmware.socket
fi

as_root make --no-print-directory uninstall DESTDIR=
as_root systemctl daemon-reload
# The headset unit and its link in pipewire.service.wants are gone.
if ((EUID != 0)); then
  if [[ $dry_run == yes ]]; then
    echo '+ systemctl --user daemon-reload'
  else
    systemctl --user daemon-reload 2>/dev/null || true
  fi
elif [[ -n $user && $user != root ]]; then
  as_root systemctl --user --machine="$user@" daemon-reload 2>/dev/null || true
fi
as_root systemctl reset-failed ruxone-us.service 2>/dev/null || true
if command -v busctl >/dev/null; then
  as_root busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig ||
    echo 'Could not reload the D-Bus policy. It is reloaded at the next boot.' >&2
fi

# The removed udev rules gave these device nodes to the service account,
# /dev/uinput and /dev/uhid up to 0.2.0. Give them back to root and let the
# distribution's rules set them up again.
if command -v udevadm >/dev/null; then
  as_root udevadm control --reload
  nodes=()
  for node in /dev/uinput /dev/uhid; do
    [[ -c $node ]] && nodes+=("$node")
  done
  receivers=()
  for dir in "$sysfs"/bus/usb/devices/*; do
    [[ -r $dir/idVendor && -r $dir/idProduct && -r $dir/busnum && -r $dir/devnum ]] || continue
    [[ $(<"$dir/idVendor") == 045e ]] || continue
    case $(<"$dir/idProduct") in
      02e6 | 02f9 | 02fe | 091e)
        node=$(printf '/dev/bus/usb/%03d/%03d' "$((10#$(<"$dir/busnum")))" "$((10#$(<"$dir/devnum")))")
        [[ -c $node ]] && nodes+=("$node") && receivers+=("$(<"$dir/idProduct")") ;;
    esac
  done
  for node in ${nodes[@]+"${nodes[@]}"}; do
    if [[ $(stat -c %U -- "$node") == ruxone-us ]]; then
      as_root chown root:root -- "$node"
    fi
  done
  # Another service keeps its access. Before the account goes: the entry has its name.
  if [[ -z $neighbour ]] && getent group ruxone-us >/dev/null; then
    as_root systemd-tmpfiles --create - <<'ACL'
a+ /dev/uinput - - - - g:ruxone-us:---
ACL
  fi
  as_root udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput --sysname-match=uhid --settle
  for pid in ${receivers[@]+"${receivers[@]}"}; do
    as_root udevadm trigger --action=add --subsystem-match=usb --attr-match=idVendor=045e --attr-match=idProduct="$pid" --settle
  done
fi

kept_state=no
if [[ $purge == yes ]]; then
  if [[ -n $neighbour ]]; then
    echo "Keeping /var/lib/ruxone-us and the ruxone-us account: $neighbour uses them." >&2
    kept_state=yes
    as_root rm -rf -- /etc/ruxone-us
  else
    # The program was deleted by hand, but it still runs as the account.
    for unit in ruxoned.service ruxone-pads.service; do
      if [[ $(systemctl show --property=LoadState --value "$unit" 2>/dev/null) == loaded ]]; then
        as_root systemctl stop "$unit"
      fi
    done
    as_root rm -rf -- /var/lib/ruxone-us /etc/ruxone-us
  fi
  if [[ $kept_state == no ]] && getent passwd ruxone-us >/dev/null; then
    as_root userdel ruxone-us
  fi
  # userdel removes the group too on most systems.
  if [[ $kept_state == no ]] && getent group ruxone-us >/dev/null; then
    as_root groupdel ruxone-us
  fi
fi

kept_firmware=no
if [[ $firmware == yes ]]; then
  firmware_user=
  for module in xone_dongle xone-dongle ruxone ruxone_c; do
    if [[ -d $sysfs/module/${module//-/_} ]] || modinfo "$module" >/dev/null 2>&1; then
      firmware_user=$module
      break
    fi
  done
  # Also one built for another kernel (DKMS).
  if [[ -z $firmware_user && -d $modules_dir ]]; then
    found=$(find "$modules_dir" -name 'xone[-_]dongle.ko*' -o -name 'ruxone.ko*' -o -name 'ruxone_c.ko*' 2>/dev/null | head -n 1)
    [[ -n $found ]] && firmware_user=${found##*/}
  fi
  if [[ -n $firmware_user ]]; then
    echo "Keeping the firmware: the kernel module $firmware_user uses the same files." >&2
    kept_firmware=yes
  else
    for pid in 02e6 02f9 02fe 091e; do
      file=$firmware_dir/xone_dongle_$pid.bin
      [[ -f $file && ! -L $file ]] || continue
      if package=$(package_of "$file"); then
        echo "Keeping $file: it belongs to the package ${package%%$'\n'*}." >&2
        kept_firmware=yes
        continue
      fi
      as_root rm -f -- "$file"
    done
  fi
fi

if [[ $dry_run == yes ]]; then
  echo 'Dry run: nothing was changed.'
  exit 0
fi
echo 'ruxone-us removed.'
if [[ $purge == no ]]; then
  echo 'Kept: controller state in /var/lib/ruxone-us, /etc/ruxone-us and the ruxone-us account (remove them with --purge, unless ruxoned or ruxone-pads uses them).'
elif [[ $kept_state == yes ]]; then
  echo 'Kept: controller state in /var/lib/ruxone-us and the ruxone-us account, for our other service.'
fi
if [[ $firmware == no ]]; then
  echo 'Kept: the receiver firmware in /usr/lib/firmware (remove it with --firmware).'
elif [[ $kept_firmware == yes ]]; then
  echo 'Kept: some receiver firmware, see above.'
fi
echo 'uinput and uhid stay loaded until the next boot. A module blacklist you added (mt76x2u) stays in /etc/modprobe.d.'
