# Compatibility evidence

Status is **unverified** until a named physical receiver and controller pass a recorded run. Unit-test fixtures and behaviour seen in xone are separate evidence and never imply support. Raw captures and logs are kept privately; this page holds redacted results only.

This page is about the userspace driver `ruxone-usd`. [`ruxone-pads`](dbus.md#ruxone-pads), for controllers on a cable, was tried with one Series S; the results are there. The two exceptions are at the end: [the kernel service `ruxoned`](#kernel-service-ruxoned) and [one driver at a time](#one-driver-at-a-time).

**Where the runs took place:** unless a run says "native", in a Fedora virtual machine (QEMU) with one `045e:02fe` receiver passed through and the host's `mt76x2u` blacklisted. The driver was the developer tool `ruxone-dev` or, from 2026-12-02, the daemon `ruxone-usd`, which has the same runtime code.

[Hardware results](hardware-results.md) has the runs one by one, and [tests without a real controller](tests-without-controllers.md) what was only simulated.

## Summary

"Hardware" means a recorded run on the `045e:02fe` receiver. The table is mostly from the first runs in the VM; later results, native ones too, are in [Hardware results](hardware-results.md).

| Step | Status | Evidence |
| --- | --- | --- |
| Claim interface 0 over libusb, register access over the control endpoint | Works | Hardware |
| Firmware upload (ILM/DLM) and start, from cold | Works | Hardware |
| Warm restart without a power cycle (ROM reset + full upload) | Works | Hardware, one sequence from mainline mt76 via xonedo |
| Numbered, confirmed MCU commands | Works | Hardware |
| Radio initialisation (xone port) | Works | Hardware |
| Beacon from a cold receiver | Works only with the Windows-like template writes, tested on 5 GHz channel 165 | Hardware |
| Controller association | Xbox One and Series S together on 2.4 GHz ch 6 and on 5 GHz ch 165; on ch 165 both associated, authenticated and got an input device in four runs, including one where both had to repeat their association request (now answered); pair-button pairing on ch 165 for both | Hardware |
| GIP handshake before authentication | Identify (chunked), power and LED, status: Xbox One and Series S on 5 GHz ch 165, one run each | Hardware |
| GIP authentication | Works: Xbox One and Series S authenticated on 5 GHz ch 165, link key installed, encrypted traffic, input reports received (one run, both controllers) | Hardware |
| Input to evdev | Works through a uinput gamepad created by the `ruxone-dev` tool: all buttons incl. Guide (and Share on the Series S), D-pad, triggers and sticks seen as evdev events on the Xbox One and the Series S; device removed when the controller switches off (one run each, one controller at a time) | Hardware |
| Rumble | Works through the same uinput gamepad: Linux `FF_RUMBLE` effects (strong → left motor, weak → right motor, as xone) are sent to the controller; a fixed pattern of strong, weak and both was felt as expected on the Xbox One and the Series S (one run each, one controller at a time). Games reach the two body motors. Periodic effects (`FF_PERIODIC` with sine, square or triangle) play as rumble on both motors, as with a kernel driver that uses `ff-memless`; a sine was felt evenly on both sides of a Series S and stopped (2026-12-22), square and triangle were checked with a simulated gamepad only. The trigger motors have a [D-Bus method](dbus.md): left, right and stop were felt as expected on both controllers | Hardware |
| Both controllers at once, reconnect | Works with the `ruxone-dev` tool: with the Xbox One and the Series S connected together, input from each reached only its own gamepad and rumble sent to one gamepad was felt only on that controller (both at once on both); a controller switched off and on again got a new working gamepad while the other kept its own; after a full `ruxone-dev` restart both reconnected by themselves within 3 s. Two runs | Hardware |
| Daemon (`ruxone-usd`) | Works: from a cold and a warm receiver, the Xbox One and the Series S connected without a pairing window, independent input and rumble, a controller switched off and on got a new gamepad, after a daemon restart both reconnected by themselves; pairing from the receiver's own button for both controllers. Beacon stops on exit. One run per item, in a VM | Hardware |
| GIP chunk reassembly and sending | Used for identify and authentication on both controllers | Hardware |
| GIP chunk resend after a lost ACK or a missing chunk (reported for the LucidSound LS35X in xone), gamepad mapping, client slots | Fixture tests only | Unit tests from xone-derived layouts |

Native runs cover a manually started daemon and the source-installed service on Arch Linux. See [Installed userspace service](hardware-results.md#installed-userspace-service). A tester has tried one more receiver model and an Elite Series 2, see [Community reports](#community-reports). The other receivers, the first Elite and the Adaptive Controller remain untested.

## Coexistence with Bluetooth input

[Issue #3](https://github.com/ruxone-dev/ruxone-us/issues/3) records an AnnePro2 keyboard that connected but had no input device on CachyOS, kernel 7.4.0-6-cachyos, BlueZ 5.88. The UHID ownership rule left a capability-restricted `bluetoothd` without device access. Adding an explicit root read/write ACL and restarting Bluetooth restored keyboard registration; on 2026-12-29 the reporter confirmed that typing worked after this workaround. The permanent rule instead keeps root ownership and grants access to the Ruxone service group, because logind may remove named user ACLs during session changes. Automated tests use temporary files only ([fixture evidence](tests-without-controllers.md#uhid-permissions)). With the permanent rule the reporter's keyboard [works after a reboot](https://github.com/ruxone-dev/ruxone-us/issues/3) of their PC (2026-12-29). A real Chatpad at the same time was not verified.

**Maintainer VM report, 2026-12-29:** [VectorWpl's review of PR #4](https://github.com/ruxone-dev/ruxone-us/pull/4#pullrequestreview-6543477576) reproduced the original failure with a simulated Bluetooth LE keyboard on Arch with BlueZ 5.88. The group ACL restored typing, but reboots of Arch and Fedora virtual machines (systemd 262) exposed an empty ACL mask after boot-time static-node setup reset the mode to `0600`. With an explicit `m::rw` in the ACL rule, typing and the `kernel_keyboard` Chatpad keyboard-creation test as the service account passed after reboots of both VMs, with SELinux enforcing on Fedora. Upgrade from the old rule without reboot and revocation of service access on removal also passed in the Fedora VM. These are maintainer-reported VM and simulated-keyboard results, not physical controller or Chatpad validation.

**Maintainer VM follow-up, 2026-12-29:** [further testing in Arch](https://github.com/ruxone-dev/ruxone-us/pull/4#issuecomment-8183669536) found that automatic `tmpfiles.d` processing created `group::---` before udev applied an `input` group and mode `0660`. The mode changed the ACL mask, not the owning group's entry, so the owning group still could not open UHID. With the configuration moved to `/usr/lib/ruxone-us/uhid-access.conf` and applied after udev setup, the maintainer reported that `bluetoothd`, the Ruxone service and members of `input` could open the device after reboot, while other users could not. The explicit `m::rw` correction is retained.

## Matrix

| Receiver | Xbox One | Series S | Elite | Adaptive | Controller wake |
| --- | --- | --- | --- | --- | --- |
| `045e:02fe` slim | Associates on 2.4 GHz ch 6 (2026-11-30) and on 5 GHz ch 165 with the Windows-like init (2026-12-01), from power-on and by pair button; GIP handshake and authentication on ch 165 (2026-12-01); input as an evdev gamepad (2026-12-01); rumble (2026-12-01); together with the Series S: independent input and rumble, reconnect within a run and after a restart (2026-12-01); the same through the daemon, plus receiver-button pairing (2026-12-02) | Associates on ch 6 (2026-11-30) and on 5 GHz ch 165 (2026-12-01), by pair button and from power-on; GIP handshake and authentication on ch 165 (2026-12-01); input as an evdev gamepad incl. Share (2026-12-01); rumble (2026-12-01); together with the Xbox One: independent input and rumble, reconnect within a run and after a restart (2026-12-01); the same through the daemon, plus receiver-button pairing (2026-12-02) | Hardware-unverified | Hardware-unverified | Xbox One and Series S, native S3 on one Arch host at channel 165. Requires stock firmware arming and the receiver’s xHCI wake path on the tested host. |
| `045e:02e6` | Hardware-unverified | Hardware-unverified | Elite Series 2: [community report](#community-reports) | Hardware-unverified | Elite Series 2, S3, once: [community report](#community-reports) |
| `045e:02f9` | Hardware-unverified | Hardware-unverified | Hardware-unverified | Hardware-unverified | Hardware-unverified |
| `045e:091e` | Hardware-unverified | Hardware-unverified | Hardware-unverified | Hardware-unverified | Hardware-unverified |

For each physical run, record pairing time, input mappings, independent rumble, controller reconnect, receiver replug, disconnect cleanup, USB errors and host stability, plus receiver and controller firmware versions when known. A fixture result may be listed beside a physical result, never instead of it.

## Community reports

**`045e:02e6` with an Elite Series 2 (`045e:0b00`, firmware 5.23.5.0), by safetyp1, 2026-12-28 ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)).** ruxone-us 0.2.0 from source on CachyOS, kernel 7.4.0, one receiver and one controller, channel 165.

- **Worked:** firmware start of a warm receiver taken over from xone, pairing, authentication, the 24 checks of the standard controls, both triggers over their full range, four separate paddle keys, rumble of the body and of each trigger, switching off by command and coming back without pairing, a restart of the service.
- **Worked once:** Guide woke the PC from deep sleep (S3), and the controller connected again and sent input.
- **Open:** a replug, because xone was installed and took the receiver, and a cold start. The driver logged a Chatpad although nothing was attached. xone showed one with this controller, too; the cause is not known.
- **Not tried:** which paddle sends which key, the profile switch, the Guide button as input, rumble in games, headset sound, charging and the accuracy of the battery level.

## Receiver checks wanted

`045e:02e6`, `02f9` and `091e` are implemented from xone's source (commit `30317da`), which drives all four receivers alike apart from the firmware image. The pinned images parse and fit the loader. For `02e6` there is one [community report](#community-reports), without a cold start or a replug; no run on the other two is recorded. The steps beyond xone were tested in full only on `02fe`: the warm restart through ROM, numbered MCU commands, the Windows-like beacon templates, channel surveys and moves, and Guide wake.

Have one of these? [Help test it](testing.md): a guided script checks it and writes a report to post as an issue.

## Several receivers

The daemon drives every receiver plugged in, each on its own thread with its own firmware, radio and controllers; apps see one `receiverN` object each (named by USB port). A channel another receiver uses counts as busy at startup and is never the target of a channel move, also not when two receivers want to move there at the same moment. Tested only with fake receivers in unit tests (start, removal, failure, index per port, separate sleep inhibitors) and with one physical `045e:02fe`. **Two physical receivers at once are hardware-unverified.** Checks wanted: both start on different channels, each pairs with its own button and with `ruxonectl pair --receiver N`, unplugging one leaves the other's controllers working, sleep and resume with both plugged in.

## Receiver address

A radio address set per USB port in `/etc/ruxone-us/receiver-addresses` replaces the receiver's own while the daemon drives it, as xone's `override_mac`. Nothing is written to the receiver. Tested with synthetic data in unit tests. On hardware (2026-12-09, one genuine `045e:02fe` in the guest, Xbox One and Series S): with a test address set, both controllers paired by button and gave input; back on the receiver's own address, neither connected by itself, and both paired again and gave input. The address was in no status line. A counterfeit receiver was not available. Checks wanted from owners of counterfeit receivers: does the daemon warn about a shared address, and do two such receivers work side by side after one gets its own address?

## Controller checks wanted

Implemented from xone, xpad and xbox_gip sources, with unit tests only. No run is recorded, except one [community report](#community-reports) for the Elite Series 2.

- **Elite (`02e3`) and Elite Series 2 (`0b00`; one with firmware 5.23 sent four separate paddle keys, not checked which is which):** each paddle alone in the default profile, then in a stored profile with a paddle mapped to a button (only that button should show); the value of `ABS_PROFILE` for each profile. Say the firmware version: Series 2 has three report formats (before 5.0, 5.0 to 5.10, from 5.11). The sources disagree for Elite 1 (when paddles count as mapped), Series 2 5.0 to 5.10 (paddle byte) and Series 2 from 5.17 (report type). ruxone-us follows xpad, which xone matches on the bytes. xbox_gip sends Series 2 an extra start-up message for old firmware; ruxone-us does not.
- **Adaptive Controller (`0b0a`):** built-in buttons, a switch on a jack, and `ABS_PROFILE` on the profile button.
- **Licensed pads:** all controls, after a connect with no other action. If authentication fails, input should start about 5 to 15 s after the connect; the log then says "used without it".
- **Headset sound:** every headset kind, see [Headsets](usage.md#headsets). Left and right, microphone, plugging in and out while playing.
- **Headset controls:** volume and mute buttons and the balance between game and chat, on the headset or its adapter. Does the sound setting move along, and back? The wired chat headset's volume report (from xone) and the balance are tested with synthetic data only.
- **Chatpad:** implemented from xone, tested with synthetic data and a synthetic keyboard on a real kernel only. Off unless [switched on for this controller](usage.md#chatpad); with it off, does the controller go on as before and does the log say so? Switched off with a key held: does the key stop? With it on: plugged in while the controller is connected, and before it is switched on: does a keyboard "Microsoft Xbox Chatpad" appear? Letters, Shift, the green and orange keys, the Chatpad's Guide button, holding a key. Unplugged with a key held: does the key stop, and does the controller go on?
- **Rock Band 4 Stratocaster, Jaguar and drum kit:** implemented from xone, tested with synthetic data only. Only those that pair with Microsoft's receiver itself, not through their own USB receiver. Does an input device with the instrument's name appear (`evtest` lists it)? Guitars: each upper fret is `BTN_TRIGGER_HAPPY1` to `5` (green, red, yellow, blue, orange), each lower fret `6` to `10`; the strum bar is the D-pad (`ABS_HAT0Y`), the whammy bar `ABS_Y`, tilt `ABS_Z`, the Stratocaster's pickup switch `ABS_X`. Drums: pedals `BTN_TRIGGER_HAPPY1` and `2`; pads red, yellow, blue, green `3` to `6`; cymbals yellow, blue, green `7` to `9`. Menu, View and Guide. Switched off and on again: does it come back? As in xone, the Stratocaster and the drum kit are not authenticated and their radio link is not encrypted, so they get no stable ID (a name is not kept), and while one is connected the receiver stays on its channel.
- **Arcade sticks, racing wheels and pedals:** implemented from xbox_gip, tested with synthetic data only. No source shows one that connects to Microsoft's receiver: those known use a cable or their own USB receiver, which this driver does not serve. If yours does pair: does "Xbox Arcade Stick" or "Xbox Racing Wheel" appear in `evtest`? Stick: the lever as D-pad (`ABS_HAT0X`, `ABS_HAT0Y`; an analogue one also as `ABS_X`, `ABS_Y`), every button, several at once, with which codes. Wheel: steering `ABS_WHEEL`, pedals `ABS_GAS` and `ABS_BRAKE`, clutch, handbrake and gear as axis codes 11, 12 and 13 (they have no name in released kernels; reverse is -1), paddles `BTN_TL` and `BTN_TR`; pedals unplugged while pressed. Switched off and on again: does it come back? There is no force feedback, and a Logitech TrueForce wheel's dial and plus, minus and enter keys are not read.
- **Eight controllers at once:** own input, own rumble, one leaving and coming back.

## Kernel service `ruxoned`

The experimental service for the kernel modules ruxone and ruxone-c. The runs were in a VM, except those on a laptop and on a PC.

**On a PC, 2026-12-26 and 27,** with `ruxone` 4905679: Arch Linux, kernel 7.3.9, `ruxoned` f20d6b2 from the Arch package in place of `ruxone-us`, an Xbox One and a Series S. The wake setting and the idle time were kept. Both controllers connected, button A and rumble worked on each alone, both were switched off by command and came back, and again after the module was unloaded and loaded. With the Series S, `ruxone-tui` (ruxone-apps 6a370d1) showed live input, and the dot in Tune followed the stick; whether it drew the preview or the input device was not noted. On the 27th the same PC, module and Series S, first with this `ruxoned`: pairing, a name, profiles, the Guide light, replugs, a headset and a short sleep passed, but on some replugs and after the sleep the service told of an error or a removed receiver for a moment. With `ruxoned` 73975c8 this did not come back in five replugs and one sleep. The same session with `ruxone-c` 53053c3 and `ruxoned` 94b8da5 passed as a whole, with five replugs and a short sleep.

**Sleep on a laptop, 2026-12-25 and 26,** Fedora 45, `ruxoned` e78d6bf, with each module: the wake switch was set through the service, off and on, and held; after each wake both controllers were back with their names, button map and rumble strength. The runs are in the pages of [ruxone](https://github.com/ruxone-dev/ruxone/blob/main/docs/compatibility.md#sleep-and-waking-a-real-pc-on-hardware) and [ruxone-c](https://github.com/ruxone-dev/ruxone-c/blob/main/docs/compatibility.md#sleep-and-waking-a-real-pc-on-hardware).

**Installed on a laptop, 2026-12-26,** one run with each module: Fedora 45, SELinux enforcing, an Xbox One and a Series S, `ruxoned` from a test build of the RPM package (e7762c1). The name, Guide light, button map and rumble strength of the Series S were kept after it was switched off and on, and after a restart of the service. SELinux stopped nothing of the service. With `ruxone_c` the desktop app downloaded the receiver firmware through it. Everything was removed again; the saved settings stayed.

**From the packages on the same laptop,** with each module, an Xbox One and a Series S, `ruxoned` b6dc6be: Arch Linux on 2026-12-27 and Xubuntu 26.10 on 2026-12-28. The service was installed while both controllers were on, and the same version was installed again while button A was held, both on Xubuntu only with `ruxone`: no controller had to connect again, and A stayed held. On Arch the name of the Series S was kept when `ruxone-c` replaced `ruxone`. On Xubuntu each controller also rumbled alone, and names, button map and rumble strength were back after one sleep with each module.

**First check, 2026-12-21,** one Series S on a `045e:02fe` in an x86_64 Fedora VM, separately for each module. This build had no tuning, button map or profiles yet.

- The service took the bus name and named the module as `Backend`. The check of the module's status files passed; remote wake (not offered by the VM), headset and two destructive checks were skipped.
- Unchanged apps showed the receiver and the battery, opened and closed pairing, renamed the controller and kept its ID.
- The tester confirmed rumble on the grips and on each trigger, and changes of the Guide light.
- After a restart of the service, and after the controller was switched off and on, the tester saw the Guide light setting return. The service and sysfs reported the name and the trigger rumble setting back.
- ID and settings carried over from one module to the other.
- The desktop app and the notifier were only started on a headless display, where they read the controller list.

**Tuning, profiles and button map, 2026-12-22,** an Xbox One and a Series S together in the same VM, one run with `ruxone`:

- A 50 % deadzone held back the inner half of the stick, and a full push stayed full.
- A turned into B while it was held, with nothing stuck. A new profile and the first one applied at once.
- Rumble at strength 30 was clearly weaker.
- The Series S got its map and strength back after it was switched off and on.
- After a crash of the service both gamepads were back within 0.5 s, and a stick held to the side still read so. With the service stopped a game had the two kernel gamepads and no others.
- With `ruxone_c` the 50 % deadzone, two profiles and a crash with the stick held gave the same result.

**Without root rights, and changing the driver, 2026-12-22,** same VM and controllers, SELinux off:

- `ruxoned` ran as the `ruxone-us` account without a capability, and nothing was refused in the journal, with either module. The service offered every feature the module reports.
- From `ruxone-usd` to `ruxone` and to `ruxone_c`, one run each: both controllers kept their ID and name, and the Series S its button map and rumble strength. From `ruxone_c` back to `ruxone-usd` a controller kept its ID, name and button map.
- With `ruxone` the Series S was switched off and on three times and came back with its settings and Guide light each time. After a crash of the service both gamepads came back. With the service stopped the game had the two kernel gamepads. After the start the settings and the light were back too.
- The copies of the gamepads added 0.03 ms (median), at most 0.11 ms with `ruxone` and 1.22 ms with `ruxone_c`.

**With simulated controllers only,** in a Fedora guest (kernel 7.2, both modules):

- Receiver hotplug, pairing window, battery, Guide light and settings coming back.
- An SDL 3 program and `evtest`, run as the desktop user, saw exactly one gamepad for each controller, before, during and after setting and profile changes, a service restart, a crash, a stop and a receiver replug.
- Tuning when `/dev/uinput` appears after the start, and a receiver whose settings stay closed to the service.
- SELinux enforcing, with `ruxone_c` and a simulated receiver, see [packaging](../packaging/README.md#ruxoned).

**Hardware-unverified through the service:** pairing a new controller, headsets, charging, a curve strength other than 100 %, swapped sticks. Steam was tried with [ruxone-us](hardware-results.md#session-of-2026-12-28-on-a-pc-with-steam), and with `ruxone` for the profile button below.

**Swapped sticks and the profile button, 2026-12-31,** one Series S on a PC with Arch Linux and Steam, development versions from before the release: swapped sticks with `ruxone-us`, with a deadzone and after switching the controller off and on. Changing the profile with Guide and View, with `ruxone-us` and with `ruxone`, also in a game with Steam. Pressed at the same moment, View can come first, and then Steam opened its keyboard; with the correction, tried with `ruxone` only, the profile changed at 18 of 18 presses and Steam opened nothing. Guide alone still opened Steam's overlay, and with `ruxone-us` it woke the PC. On 2027-01-01, with the packages of 0.4.0 before the release: both buttons at the same moment with `ruxone-us`, 8 of 8 presses, and Guide woke the PC.

## One driver at a time

With ruxone-us and a kernel module installed together (x86_64 Fedora VM, 2026-12-22):

- **Simulated receiver,** ten plugs each with `ruxone` and with `ruxone_c`: every time the module was bound, `ruxoned` was on the bus and `ruxone-usd` had stopped. Loading, unloading, starting by hand and stopping by hand were checked too.
- **Real receiver,** three plugs each with `ruxone` (with a trial build of `ruxoned`) and with `ruxone_c`: the same result, and `ruxone-usd` started by hand stepped back.
- **Wi-Fi driver:** when `mt76x2u` had the receiver, `ruxone-usd` left it alone, said why, and took it once `mt76x2u` was removed.
- **xone** is hardware-unverified.
