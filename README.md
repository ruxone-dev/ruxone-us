# ruxone-us

Use Xbox controllers wirelessly on Linux with Microsoft's Xbox Wireless Adapter. ruxone-us is a driver that runs as a system service instead of a kernel module, so there is nothing to rebuild after a kernel update.

- Each controller is a normal gamepad for games, with rumble. Several work at once.
- Set deadzones, response curves, button maps, profiles and the Guide light for each controller.
- Headsets on a controller appear in the PipeWire sound settings.
- Controllers switch off when nobody uses them for 15 minutes (adjustable) or the PC sleeps, and the Guide button can wake it.
- The status and settings programs are in [ruxone-apps](https://github.com/ruxone-dev/ruxone-apps).

**Written with AI.** The code, tests and documentation of this project were written with Claude and Codex. A person decides what is built and tries it with real controllers. [What was tested](docs/compatibility.md) lists what has run on real hardware and what has not.

**Status: experimental.** We test it with one receiver model and two controllers; a tester reported a second receiver and an Elite Series 2. The [releases](https://github.com/ruxone-dev/ruxone-us/releases) have packages for some distributions, and Fedora 44 and 45 get them [from COPR](docs/install.md#fedora-from-copr); below is the installation from source. It is the driver of this project for people who do not want a kernel module, or whose system cannot build one. If you do want one, start with [ruxone](https://github.com/ruxone-dev/ruxone).

It does not handle cables or Bluetooth: the kernel's xpad and xpadneo do that and can stay installed. [Which driver to use](docs/comparison.md) compares it with xone and others, and with the project's kernel modules, `ruxone` in Rust and its backup `ruxone-c` in C. Those two are shaped like [`xbox_gip`](https://lore.kernel.org/linux-input/20260912030426.2997003-1-vi@endrift.com/), a proposed kernel driver that does not support Microsoft's receiver yet, which would make a later move to it easier; none is decided. ruxone-us stays a driver of its own.

## Why ruxone-us?

**If your controllers work well with the driver you have, keep it.** [xone](https://github.com/dlundqvist/xone) is proven on far more hardware and also drives cables. For Bluetooth use [xpadneo](https://github.com/atar-axis/xpadneo).

I started this project because my own PC restarted unexpectedly while I used xone 0.5.8, the newest version at that time. The restarts stopped when I unplugged the receiver or uninstalled xone. I never found the cause, and it may have been only my machine. I also had connection problems with the small Xbox Wireless Adapter (`045e:02fe`). I first added a workaround to xone that steps through the radio channels while pairing; it is part of xone since 0.5.6. I wanted a driver that keeps Microsoft's original firmware, as xone does, and picks a good channel by itself, as the Windows driver does. I also wanted to see and control my controllers from a desktop app, a terminal app and the command line, and to get notifications, for example when a battery is low.

Reasons to try ruxone-us:

- **It looks for a quiet radio channel.** It measures how busy the channels are when it starts, and can move connected controllers when theirs gets crowded. That was tried on a really busy channel, and the controller stayed connected. What happens when a controller does not follow was not tried.
- **You can set up each controller:** stick and trigger tuning, button remapping, profiles and names, in a desktop app, a terminal app or on the command line, with [ruxone-apps](https://github.com/ruxone-dev/ruxone-apps).
- **No kernel module.** A kernel update needs no rebuild, no kernel headers and no matching compiler.
- **No root for everyday things** such as pairing or switching a controller off.
- **Trigger motors in games,** if you switch them on.

It is tested with two receiver models and three controllers, one of each by a tester. [Which driver to use](docs/comparison.md) has the full comparison, also where xone is better.

## Supported hardware

**Hardware-unverified** means: written from the source of other drivers, but never tried on that hardware. If you have some, [ten minutes of testing](docs/testing.md) help a lot.

| Receiver | USB ID | Status |
| --- | --- | --- |
| Slim Xbox Wireless Adapter | `045e:02fe` | Tested |
| Original Xbox Wireless Adapter | `045e:02e6` | Works with an Elite Series 2 ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)); replug and cold start not verified |
| Built in (some ASUS and Lenovo PCs) | `045e:02f9` | Hardware-unverified |
| Built in (Surface Book 2) | `045e:091e` | Hardware-unverified |

| Controller or accessory | Status |
| --- | --- |
| Xbox One (model 1708) | Tested |
| Xbox Series X\|S | Tested (one Series S) |
| Xbox Elite Series 2 | Works, firmware 5.23 ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)); which paddle is which, and the profile switch, not checked |
| Other Xbox One models, Elite, Adaptive Controller | Hardware-unverified |
| Licensed pads that pair with Microsoft's receiver | Hardware-unverified |
| Headset on the controller's 3.5 mm jack | Tested |
| Other headsets, Rock Band 4 guitars and drums | Hardware-unverified |
| Chatpad | Hardware-unverified, [off by default](docs/usage.md#chatpad) because somebody nearby could imitate one and type; switched on for one controller at a time |
| Xbox One and Series X\|S controllers on a cable | With the kernel's own driver. The experimental service [`ruxone-pads`](docs/install.md#ruxone-pads) adds names, tuning and profiles; tried with one Series S |
| Arcade sticks and wheels that pair with the receiver (none is known) | Hardware-unverified |

Not every function was tried on the tested hardware. [Compatibility](docs/compatibility.md) has each result.

## Install

You need a Linux system with systemd, Rust 1.89 or newer and the [build tools](docs/testing.md#build-tools): one command each for Arch, Fedora, Debian and Ubuntu.

If xone or another driver for the receiver is installed, read [Other drivers](docs/install.md#other-drivers) first.

1. Linux's Wi-Fi driver `mt76x2u` takes the receivers `045e:02fe` and `045e:02e6` before ruxone-us can. Switch it off (this also stops Wi-Fi adapters that need it). Built-in receivers don't need this step.

   ```sh
   echo 'blacklist mt76x2u' | sudo tee -a /etc/modprobe.d/ruxone-us.conf
   ```

2. Restart the PC, then unplug the receiver for a few seconds and plug it in again. With a built-in receiver, shut the PC down fully instead.
3. Get the source and run the installer as your normal user (it asks for `sudo`):

   ```sh
   git clone https://github.com/ruxone-dev/ruxone-us
   cd ruxone-us
   ./scripts/install.sh
   ```

4. The receiver needs Microsoft's firmware. The installer asks whether you accept the [Microsoft Terms of Use](https://www.microsoft.com/en-us/legal/terms-of-use), then downloads it from Microsoft. The service starts by itself whenever a receiver is plugged in.
5. Check it: `systemctl status ruxone-us.service` says `active (running)` while the receiver is plugged in. To see the battery and change settings, also install [ruxone-apps](https://github.com/ruxone-dev/ruxone-apps#install).

[Installing](docs/install.md) explains every installed file, the firmware and the package drafts.

The device rules keep `/dev/uhid` owned by root for Bluetooth keyboards and mice, including when BlueZ runs without permission-bypass capabilities. The Ruxone service gets access through its own group ACL, applied by `systemd-tmpfiles`, not world-writable device permissions. Its configuration runs explicitly after udev sets the group and mode, not during automatic boot setup, so the owning group's access is retained. The rule also restores the ACL mask after mode resets.

## Daily use

**Pair:** press the receiver's button, then hold the controller's pair button (the small one beside the USB port) until the Guide light blinks fast. You have 60 seconds. A paired controller reconnects when you switch it on. A controller remembers one receiver, so it may have to be paired again with your console afterwards.

With [ruxone-apps](https://github.com/ruxone-dev/ruxone-apps) installed:

```sh
ruxonectl status              # receiver, controllers, battery
ruxonectl pair                # the same as the receiver's button
ruxonectl disconnect NAME     # switch a controller off
sudo ruxonectl wake off       # the Guide button no longer wakes the PC
ruxone-tui                    # terminal app with status and settings
ruxone-controllers            # desktop app with status and settings
```

The battery level shows in these programs, not in the desktop's own battery menu. [Using ruxone-us](docs/usage.md) covers tuning, profiles, trigger rumble, headsets, the idle time, waking the PC and several receivers.

## Problems

Start with the log: `journalctl -u ruxone-us.service`.

| What you see | What to do |
| --- | --- |
| The log says another driver has the receiver, or the apps show it as busy | Only one driver can have it, and the log names the one that does. If it is `mt76x2u`, do steps 1 and 2 of [Install](#install). If it is xone, xonedo, `ruxone` or `ruxone-c`, [Other drivers](docs/install.md#other-drivers) has the steps |
| The apps show that firmware is missing | Use **Download firmware** in the desktop app, or read the [terms](https://www.microsoft.com/en-us/legal/terms-of-use) and run `sudo ruxone-us-fetch-firmware --accept-terms` |
| The receiver stopped answering | The driver starts it again by itself after a few seconds, and the controllers reconnect. If that does not help, unplug it for five seconds. With a built-in receiver, shut the PC down fully. |
| The Guide button does not wake the PC | The USB controller that the receiver is plugged into must be allowed to wake it. See [Waking the PC](docs/usage.md#waking-the-pc) |
| Two receivers disturb each other | Counterfeit ones can share a radio address. [Give one its own](docs/usage.md#receiver-address) |

For anything else, open an issue. Never post a file made with `--debug-log`: it holds radio addresses.

## Uninstall

From the same checkout, as your normal user:

```sh
./scripts/uninstall.sh
```

This keeps your controller names and settings and the firmware. `--purge` also removes the settings and the service account (not while `ruxoned` or `ruxone-pads` is installed, which use them too), `--firmware` the firmware, and `--dry-run` only shows what would happen. Delete `/etc/modprobe.d/ruxone-us.conf` yourself. [Uninstall](docs/install.md#uninstall) lists the details.

## More

- [Architecture](docs/architecture.md), the [D-Bus interface](docs/dbus.md) and [packaging](packaging/README.md)
- [Contributing](CONTRIBUTING.md), with the build checks
- [Changes](CHANGELOG.md)

## Credits

**ruxone-us exists because of [xone](https://github.com/dlundqvist/xone).** Much of it is xone's code ported to Rust or written after it. Thank you to Severin von Wnuck-Lipinski (Medusalix), who created xow and xone, to Daniel Lundqvist, Tomasz Pakuła and Pierre Schmitz, and to all xone contributors. It also builds on xonedo and Linux's mt76, and learned from xpad, xpadneo and xbox_gip. [Credits](docs/credits.md) names every source and author, and [NOTICE.md](NOTICE.md) the commits and licences. None of these projects, nor Microsoft, endorses ruxone-us.

## License

GPL-2.0-or-later. See [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md).

This is an independent project. Microsoft has no part in it and does not endorse it. Microsoft, Xbox and Windows are trademarks of the Microsoft group of companies.
