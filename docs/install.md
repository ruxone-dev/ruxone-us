# Installing ruxone-us

The short version is in the [README](../README.md#install).

## From source

You need a Linux system with systemd and a [supported receiver](../README.md#supported-hardware). Building takes Rust 1.89 or newer, Cargo, make and the libusb development files; [Build tools](testing.md#build-tools) has the package names. Headset sound also needs clang, pkg-config and the PipeWire development files (0.3.49 or newer); without them the installer leaves it out. The installer uses `sudo` and the firmware fetcher uses `curl`, `bsdtar` and `sha256sum`. Stop any manually started `ruxone-usd` before installing. If a kernel driver owns the adapter, see [Other drivers](#other-drivers). The installed service passed cold and warm starts, independent input and rumble, and reconnect with an Xbox One and a Series S controller on one native Arch Linux host. See [Hardware results](hardware-results.md#installed-userspace-service).

Run the installer from this checkout as your regular user.

```sh
./scripts/install.sh
```

If the firmware is missing, it asks whether you accept the [Microsoft Terms of Use](https://www.microsoft.com/en-us/legal/terms-of-use). If you say no, or there is no terminal to ask on, it installs everything else and prints the command that accepts the terms and downloads the firmware later: `sudo ruxone-us-fetch-firmware --accept-terms`. The service finds the file by itself. `./scripts/install.sh --accept-terms` accepts the terms without a question.

The script builds the daemon, verifies or downloads the firmware, and uses `sudo` for system setup. It activates the service if the receiver is already plugged in. Otherwise plug in the receiver when convenient. udev starts `ruxone-us.service` when a receiver appears and systemd stops it when the last one is removed. Check it with `systemctl status ruxone-us.service` and `journalctl -u ruxone-us.service`. With `ruxonectl` from ruxone-apps installed, use `ruxonectl status` to see the receiver and `ruxonectl pair` to open a pairing window. The receiver's button also opens a 60-second pairing window.

The system account `ruxone-us` owns the receiver's device node, with mode `0600`. `/dev/uinput`, for the gamepads, and `/dev/uhid`, for the Chatpad ([off by default](usage.md#chatpad)), stay owned by root, so services such as BlueZ that lack `CAP_DAC_OVERRIDE` can still use them: for Bluetooth keyboards and mice, and for the media buttons of headsets. The account's group gets a read/write entry of its own in the access list of both; unlike an entry for a user, logind leaves it alone. The udev rules add it with `systemd-tmpfiles` after udev has set the device's group and mode. The two files are not in `tmpfiles.d`, because at boot that comes first and would leave the owning group without access. Source installation removes the obsolete `/usr/lib/tmpfiles.d/ruxone-us.conf` left by earlier test builds. Other programs keep the access that the distribution gives them, so tools that create virtual devices themselves, such as Steam Input, still can (tried with Steam and one game on one PC). **After an upgrade from 0.2.0, restart the PC:** until then Bluetooth headsets can still lack their media buttons. After adding a udev rule of your own that gives one of the two to a group, restart the PC. Games use the virtual gamepads' normal input device permissions. The service keeps its controller ID key and names in `/var/lib/ruxone-us`. Existing state in that directory moves to the service account when the unit first starts.

`make install DESTDIR=/path/to/staging` stages these files for packaging.

| Installed paths | Purpose |
| --- | --- |
| `/usr/bin/ruxone-usd`, `/usr/bin/ruxone-us-fetch-firmware` | Daemon and firmware fetcher |
| `/usr/bin/ruxone-us-firmware-helper`, `/usr/lib/systemd/system/ruxone-firmware.socket`, `/usr/lib/systemd/system/ruxone-firmware@.service` | Firmware download from the desktop app |
| `/usr/lib/ruxone-us/service-setup` | Makes a plugged-in receiver work right after a package installation, and gives the device nodes back before a removal |
| `/usr/lib/systemd/system/ruxone-us.service` | Hotplug service |
| `/usr/bin/ruxone-us-audio`, `/usr/lib/systemd/user/ruxone-us-audio.service` and a link in `pipewire.service.wants` | Headset sound, started with PipeWire |
| `/usr/lib/udev/rules.d/72-ruxone-us.rules` | Device permissions and activation |
| `/usr/lib/ruxone-us/uhid-access.conf` | Explicitly applied after udev setup to keep UHID root-owned and grant access to the service group |
| `/usr/lib/sysusers.d/ruxone-us.conf` | Dedicated system account |
| `/usr/lib/ruxone-us/uinput-access.conf` | Access of that account to `/dev/uinput` |
| `/usr/lib/modules-load.d/ruxone-us.conf` | Loads `uinput` and `uhid` at boot |
| `/usr/share/dbus-1/system.d/org.ruxone.Manager1.conf` | D-Bus policy |
| `/usr/share/polkit-1/actions/org.ruxone.policy` | Control permissions |

## Packages

The [packaging drafts](../packaging/README.md) define `ruxone-us` and `ruxone-us-git` for Arch, and `ruxone-us` for Fedora COPR, openSUSE OBS, and Debian/Ubuntu. `ruxoned`, the settings service of the kernel drivers ruxone and ruxone-c, is a package of its own and replaces `ruxone-us`: only one of the two packages can be installed. Settings and controller names stay when you change. The local Arch release package passed input, rumble and reconnect with an Xbox One and a Series S on a PC without a VM. Each [release](https://github.com/ruxone-dev/ruxone-us/releases) has the packages for Arch, Fedora 45, openSUSE Tumbleweed, Debian testing and Ubuntu 26.04 as files to download. They are not signed, and most were tried only in containers and virtual machines. No distribution's own repository has them yet, nor the AUR; for Fedora there is [COPR](#fedora-from-copr). The Arch package `ruxone-us` needs `xone-dongle-firmware` from the AUR.

**On Fedora and openSUSE, a package downloaded from a release does not bring the receiver's firmware.** Also download `ruxone-firmware` and install both files with one command: it downloads Microsoft's firmware without asking. Or run `sudo ruxone-us-fetch-firmware --accept-terms` afterwards, which accepts the [Microsoft Terms of Use](https://www.microsoft.com/en-us/legal/terms-of-use).

### Fedora, from COPR

Fedora 44 and 45 (x86-64) can install `ruxone-us` and the apps from [COPR](https://copr.fedorainfracloud.org/coprs/vectorwpl/ruxone/), Fedora's service for packages that are not part of Fedora itself. Updates then come with the others. COPR signs these packages. If another driver for the receiver is installed, read [Other drivers](#other-drivers) first.

```sh
sudo dnf copr enable vectorwpl/ruxone
sudo dnf install ruxone-us ruxone-apps ruxone-controllers
sudo ruxone-us-fetch-firmware --accept-terms
```

The last command accepts the [Microsoft Terms of Use](https://www.microsoft.com/en-us/legal/terms-of-use) and downloads the receiver's firmware from Microsoft. Leave it out if a firmware file is installed already. If you have `ruxone-firmware` from a release, first run `sudo dnf remove --no-autoremove ruxone-firmware`. That removes the firmware too, so the last command is needed.

Linux's Wi-Fi driver `mt76x2u` takes the receivers `045e:02fe` and `045e:02e6` first. For `ruxone-us`, do steps 1 and 2 of the [README](../README.md#install) as well: switch it off, restart, plug the receiver in again.

With the kernel drivers ruxone and ruxone-c, install `ruxoned` in place of `ruxone-us` and leave `mt76x2u` on. Those drivers are in COPR, too, as `ruxone-dkms` and `ruxone-c-dkms`; [ruxone](https://github.com/ruxone-dev/ruxone#fedora-from-copr) and [ruxone-c](https://github.com/ruxone-dev/ruxone-c#fedora-from-copr) have the commands. The packages were installed and updated in clean containers of both Fedora versions, not yet used with a real receiver.

## ruxoned

The apps need this service with the kernel drivers ruxone and ruxone-c. It is experimental. Do not install it for ruxone-us, which needs nothing else. Fedora has it [in COPR](#fedora-from-copr). To build it, get the [build tools](testing.md#build-tools), then:

```sh
git clone https://github.com/ruxone-dev/ruxone-us
cd ruxone-us
make build-ruxoned
sudo make install-ruxoned
sudo /usr/lib/ruxone-us/service-setup install ruxoned
```

Keep this checkout: building ruxone-apps needs it beside its own. [`ruxoned`](dbus.md#ruxoned) says how the service works and how to remove it.

## ruxone-pads

This service gives Xbox controllers on a USB cable names, tuning, profiles and button maps. The kernel's own driver `xpad` goes on running them, and a controller without settings stays as it is. It is experimental, was tried with one Series S only, and needs ruxone-apps 0.3.0 or newer, or none. It can stand beside `ruxone-us` or `ruxoned`; those must not be older. Releases have a package of it from 0.4.0 on. Give your package manager the new files of `ruxone-pads`, of `ruxone-us` or `ruxoned`, and of the apps in one command: with older ones installed, pacman and dnf refuse `ruxone-pads` alone, and apt offers to remove the older package.

A Series S on a cable switched itself off when the PC went to sleep and stayed off after waking, also without this service. Press its Xbox button: in our test it came back that way, over the receiver. If that does not help, or to use it on the cable again, pull the cable and plug it in again.

To build the service from source, get the [build tools](testing.md#build-tools), then:

```sh
git clone https://github.com/ruxone-dev/ruxone-us
cd ruxone-us
make build-pads
sudo make install-pads
sudo /usr/lib/ruxone-pads/service-setup install ruxone-pads
```

To remove it, run `sudo /usr/lib/ruxone-pads/service-setup remove ruxone-pads`, then `sudo make uninstall-pads` and `sudo systemctl daemon-reload`. [`ruxone-pads`](dbus.md#ruxone-pads) says how it works.

## Uninstall

Run the uninstaller from the same checkout as your regular user. It uses `sudo` like the installer.

```sh
./scripts/uninstall.sh
```

It stops the service and the headset sound of your session (other sessions stop theirs at the next login), takes the account's access to `/dev/uhid` back, removes the installed paths above (`make uninstall`; the firmware download, D-Bus, polkit and account files stay while `/usr/bin/ruxoned` is installed, which uses them too), reloads systemd, D-Bus and udev, gives a plugged-in receiver back to root so the distribution's own device rules apply again, and takes the account's access to `/dev/uinput` back (not while `ruxoned` or `ruxone-pads` is installed, which need it). `uinput` and `uhid` stay loaded until the next boot.

By default it keeps the controller state (`/var/lib/ruxone-us`: controller ID key, names, tuning, profiles and the wake setting), `/etc/ruxone-us`, the `ruxone-us` account and the firmware, so a later install picks up where you left off.

| Option | Also removes |
| --- | --- |
| `--purge` | `/var/lib/ruxone-us`, `/etc/ruxone-us` and the `ruxone-us` account and group. While `ruxoned` or `ruxone-pads` is installed, only `/etc/ruxone-us` goes: they use the rest too |
| `--firmware` | `/usr/lib/firmware/xone_dongle_*.bin`, unless an xone, ruxone or ruxone-c kernel module is installed or loaded (they use the same files) or a package owns the file |
| `--dry-run` | Nothing: prints the commands that would change the system |

The uninstaller refuses when a distribution package owns the daemon: remove the package with your package manager, then run `./scripts/uninstall.sh --purge` from a source checkout (it needs `make`) if you want the state gone too. It never touches a module blacklist you added under `/etc/modprobe.d/` (see [Other drivers](#other-drivers)). The status and settings apps from ruxone-apps are removed separately (see that repository's README). The uninstaller is checked with dry runs in CI; a full run on a native host is still owed.

## Firmware

The repository does not include Microsoft's firmware. The opt-in fetcher downloads a Windows driver package on your machine, extracts the matching blob and checks its SHA-256 hash:

```sh
bash scripts/fetch-firmware.sh --help
bash scripts/fetch-firmware.sh --accept-terms --output firmware
```

The desktop app from ruxone-apps can do the same: when the firmware of a connected receiver is missing, it shows Microsoft's terms and, once you accept them and enter an administrator password, a small systemd unit runs this fetcher. [Installing firmware](dbus.md#installing-firmware) describes the steps and their rights.

The package recipes of `ruxone-us` for Arch, Fedora and openSUSE get the firmware without a question, through a second package that downloads it from Microsoft's Windows Update server (`catalog.s.download.windowsupdate.com`): `xone-dongle-firmware` on Arch, which is required, and `ruxone-firmware` on Fedora and openSUSE, which is recommended and can be left out. The recipe for Debian and Ubuntu asks. [Firmware and first start](../packaging/README.md#firmware-and-first-start) has the details. Packages from Fedora COPR leave that second package out and name the command `sudo ruxone-us-fetch-firmware --accept-terms` instead.

The fetcher takes the image of each connected receiver, or all four if none is connected. `--pid 02fe` picks one.

The installed fetcher defaults to `/usr/lib/firmware` and the source script defaults to `firmware/`. Use `--output` for a different directory. The daemon expects the uncompressed image. The fetcher reuses an existing file with the pinned SHA-256 and refuses to replace a different file. Read Microsoft's terms before using `--accept-terms`.

The pinned digests, file names and download URLs have one source, the table in `crates/firmware`, exported as [`crates/firmware/digests.txt`](../crates/firmware/digests.txt). The fetcher embeds that file, and ruxone, ruxone-c and ruxone-tools use copies of it that their checks compare. To change it, edit the table, run `RUXONE_BLESS=1 cargo test -p ruxone-firmware digests`, paste the file into the `DIGESTS` block of `scripts/fetch-firmware.sh`, copy both files to ruxone-tools `firmware/` and update the `DIGESTS` block of the ruxone and ruxone-c fetchers (their `scripts/check.sh` checks it).

For the installed service, keep the firmware readable by `ruxone-us` and writable only by the administrator. The usual mode for administrator-owned firmware is `0644`.

## Other drivers

One driver at a time has the receiver. The daemon never takes it from another driver: it reports a busy receiver and leaves that driver bound.

| Installed too | Who gets the receiver | To use ruxone-us: line in `/etc/modprobe.d/ruxone-us.conf` |
| --- | --- | --- |
| xone, xonedo | That driver. `ruxone-usd` stops and names it in its log | `blacklist xone_dongle` |
| ruxone | The same | `install ruxone /bin/false` |
| ruxone-c | The same | `install ruxone_c /bin/false` |
| `mt76x2u`, Linux's Wi-Fi driver, on most systems | `mt76x2u`, for `045e:02fe` and `045e:02e6`. The apps show the receiver as busy | `blacklist mt76x2u` |
| xow | Whichever program starts first | None: uninstall xow |
| xpad, xpadneo | ruxone-us. They never use this receiver | None |

**To change to ruxone-us,** [install it](../README.md#install) first. Until you restart, the other driver keeps the receiver. Then:

1. Uninstall the other driver (with your package manager, or with `sudo ./uninstall.sh` in its source; ruxone and ruxone-c: `scripts/uninstall.sh`), or keep it and add its line from the table. A `blacklist` line is not enough for ruxone and ruxone-c, because their installation makes `mt76x2u` load them first. If ruxone or ruxone-c is installed beside xone or xonedo, uninstall ruxone or ruxone-c first: the `uninstall.sh` of the other two fails beside them.
2. Add `blacklist mt76x2u` as well, also after you uninstalled another driver: xone's own file switched `mt76x2u` off, and goes with xone. This stops Wi-Fi adapters that need `mt76x2u` from working by themselves.
3. The `uninstall.sh` of xone and xonedo also deletes the receiver firmware. If you ran it, run `sudo ruxone-us-fetch-firmware --accept-terms`, which accepts Microsoft's [terms](https://www.microsoft.com/en-us/legal/terms-of-use).
4. Restart the PC, then unplug the receiver for a few seconds and plug it in again. With a built-in receiver, shut the PC down fully instead.

**To go back,** delete `/etc/modprobe.d/ruxone-us.conf`, install the other driver again if you removed it, and restart. ruxone-us can stay installed beside a kernel module: it steps back by itself. To remove it, see [Uninstall](#uninstall).

- **xow** is no longer developed. Its settings keep kernel modules from loading by themselves for `045e:02fe` and `045e:02e6`, and let every program use the receiver and `/dev/uinput`. `sudo systemctl disable --now xow` and `sudo make uninstall` in its source remove it.
- **xonedo's experimental `xone_mtnet` mode** loads `mt76x2u` in spite of a `blacklist` line. Run its `sudo ./install/mtnet/install.sh --remove` first.

Details: [One driver at a time](dbus.md#one-driver-at-a-time).
