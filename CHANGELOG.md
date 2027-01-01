# Changelog

## 0.4.0 (2027-01-01)

Restart the PC or the service after the upgrade: until then the old version runs. `ruxone-pads`, for controllers on a USB cable, is a new package that you install beside `ruxone-us` or `ruxoned`; whichever of the two you have must be 0.4.0, and the apps 0.3.0. Before you go back to an older version, switch off swapped sticks in every profile and the profile button of each controller, or the older version drops the tuning, profiles and Guide light of that controller. A Series S on a cable switches itself off when the PC sleeps and stays off when it wakes, without `ruxone-pads` too. Press its Xbox button: in our test it came back that way, over the receiver. If that does not help, or to use it on the cable again, pull the cable and plug it in again. With a profile button set, Steam's combinations of Guide with a trigger or a stick can be missed: games get Guide only once it was held for half a second. In our last test on a cable Steam took no screenshot even so, and the cause is not known. If you need these combinations, set the profile button to Off. Tried on one Arch Linux PC with the slim receiver, a Series S and an Xbox One. What is marked hardware-unverified was tried with simulated devices only.

### Features

- Tune controllers on a USB cable: deadzones, button map, rumble strength, swapped sticks and the profile button (tested on a Series S, beside ruxone) [5d802c8]
- Packages of ruxone-pads [a7b5e52]
- Swap the two sticks of a controller (tested on a Series S, with ruxone-us) [ead57ad]
- Change the profile with Guide and a button of the controller (tested on a Series S, with ruxone-us and ruxone, also with Steam) [faa2f7d]

<!-- commits up to a3dd3a56f0f25ba06ac55e59657c951d12fa8e34 -->

## 0.3.0 (2026-12-30)

Restart the PC or the service after the upgrade: until then the old version runs. Before you go back to an older version, set the curve strength to 100 % in every profile of each controller, or the older version drops the tuning, profiles and Guide light of that controller. The strength of a curve was tried with ruxone-us only, not through `ruxoned`. Tried on one Arch Linux PC with the slim receiver, a Series S and an Xbox One. What is marked hardware-unverified was tried with simulated devices only.

### Features

- Let services share the settings files, and say per controller how it is connected (hardware-unverified) [574f393]
- Strength of a stick's response curve [808b578]

### Fixes

- Keep needrestart from restarting the service on an upgrade [4c5b3a7]

<!-- commits up to 4e554dbc96a31583e7264bbafb7fd2b9e5d66fa7 -->

## 0.2.2 (2026-12-29)

If you come from 0.2.0, restart the PC after the upgrade (see 0.2.1). Tried on one Arch Linux PC with the slim receiver, a Series S and an Xbox One. What is marked hardware-unverified was tried with simulated devices only.

### Fixes

- Keep a controller's input when one message to it could not be sent (hardware-unverified) [fa97237]
- Connect controllers and headsets that lose part of a message or announce themselves twice (hardware-unverified) [38c25e1]
- Start a stalled authentication of arcade sticks, wheels and the PDP Jaguar again after 3 seconds (hardware-unverified) [d65d04a]
- Do not remove a controller that connected again when the receiver reports the end of its old connection (hardware-unverified) [0bd8ea2]
- Give a headset's place to another one if it is not ready within 30 seconds (hardware-unverified) [7cd5e38]
- Let go of held buttons when a controller is switched off [cfbfd36]
- Set the kept Guide light of a controller that authenticates late (hardware-unverified) [4cb7152]
- Limit the services to the system calls they need [9d768e1]
- Do not install the Fedora packages next to an xone package from COPR [724fd55]

<!-- commits up to 2ed4553bc377603e690cef9413902f4cb1a18099 -->

## 0.2.1 (2026-12-29)

After an upgrade from 0.2.0, restart the PC: until then Bluetooth headsets can still lack their media buttons.

### Fixes

- Bluetooth keyboards and mice that use Bluetooth LE work again beside ruxone-us: `/dev/uhid` stays with root (a tester confirmed it with one keyboard) [e7a8581]
- Bluetooth headsets keep their media buttons beside ruxone-us and ruxoned: `/dev/uinput` stays with root (hardware-unverified) [f08b7ac]
- `ruxone-usd` and `ruxoned` answer `--version` [8b73f82]

<!-- commits up to f569048466d2b3c89428bb6f19e130ef761b5dfd -->

## 0.2.0 (2026-12-28)

The first release. It is experimental. "Tested" means with one `045e:02fe` receiver, an Xbox One and a Series S controller, in a virtual machine and on one PC; an entry that names one controller was tried with that one only.

Before you install it, switch off Linux's Wi-Fi driver `mt76x2u`, which otherwise takes the receivers `045e:02fe` and `045e:02e6`, and remove or switch off other drivers for the receiver. No package does this for you; the README has the steps, and the package shows those for `mt76x2u` when you install it. The battery level shows in ruxone-apps, not on the desktop.

- Drive Microsoft's Xbox Wireless receivers from a userspace systemd service: `045e:02fe` (tested), or `02e6`, `02f9`, `091e` (hardware-unverified). Several receivers side by side, and more than two controllers at once, are hardware-unverified. The source installer verifies the firmware and starts the service when the adapter is present. It also supports later hotplug.
- Pair within 60 seconds from the receiver button or the apps. An Xbox One and a Series S controller gave separate input and rumble at once and reconnected after a restart of the service (tested).
- While pairing, ignore controllers that call another receiver nearby, as the kernel drivers do (simulated only, hardware-unverified).
- Select the startup channel using measured load. Expose status, stable controller IDs, pairing, rumble, power-off and Guide LED control via D-Bus.
- Install missing receiver firmware from the desktop app: `InstallFirmware` on D-Bus (minor version 12), after Microsoft's terms were accepted and an administrator password was given. A separate unit downloads it without rights and installs only the file with the pinned hash (tested on one PC, and with ruxone-c on one laptop).
- Switch controllers off when the PC sleeps or powers off (tested), and when nobody used them for 15 minutes (tested with one minute).
- Let a controller's Guide button wake the PC. On by default, with a stored opt-out (`SetControllerWake` on D-Bus). Tested on one PC with either controller.
- Show headsets on controllers as PipeWire devices. Tested on the 3.5 mm jack; other headsets are hardware-unverified. A wireless headset whose authentication fails plays without encryption, with its microphone off: somebody nearby could listen in.
- Keep the volume and mute of a headset and of the sound settings the same, and follow a headset's balance between game and chat. Volume and mute from the sound settings are tested on the Xbox One's 3.5 mm jack; the rest is hardware-unverified.
- Use a Chatpad on a controller as a keyboard (hardware-unverified). It is off until you switch it on for one controller, because somebody nearby could imitate a Chatpad and type.
- Play the Rock Band 4 Stratocaster, Jaguar and drum kit that connect to Microsoft's receiver (hardware-unverified).
- Use arcade sticks and racing wheels that connect to Microsoft's receiver; wheels without force feedback (hardware-unverified, and no such device is known).
- Optionally play a game's rumble on the triggers too (off by default). Tested on the Xbox One and Series S.
- Give a chosen receiver another radio address (`/etc/ruxone-us/receiver-addresses`), for counterfeit receivers that share one, and warn about a known shared address (tested on a genuine receiver, hardware-unverified on counterfeit ones).
- Offer tuning, profiles and button remapping for the kernel drivers' gamepads through `ruxoned` (tested with ruxone and ruxone-c and a Series S, in a VM, on one laptop and on one PC), and the input preview (hardware-unverified with ruxone-c).
- Step back when a kernel driver for Xbox controllers (ruxone, ruxone-c, xone) has the receiver, and name the driver that has it (tested with ruxone and ruxone-c in a VM; hardware-unverified with xone).
- Play periodic force-feedback effects (sine, square, triangle) as rumble, as the kernel drivers do, so games that use them rumble too (a sine tested on a Series S; square and triangle hardware-unverified).
- List what the running driver supports on D-Bus (`Features`, minor version 10), so apps can hide what is missing.
- Show which controller is which: `Identify` on D-Bus (minor version 11) rumbles one and blinks its Guide light for 3 s, then its light is as before (tested).
- Keep controller IDs, names and settings when changing between ruxone-us and a kernel driver (tested in a VM and on one PC).
- Run `ruxoned` without root rights, as the `ruxone-us` account (tested with ruxone and ruxone-c).
- Packages for Arch, Fedora, openSUSE and Debian/Ubuntu. They are not signed.
- Fedora and openSUSE: the package `ruxone-firmware`, which `ruxone-us` and `ruxoned` recommend, downloads the firmware for a plugged-in receiver without a question, as `xone-dongle-firmware` does on Arch. Microsoft's Terms of Use apply; to leave it out, install without recommended packages (tested with a real receiver on one laptop with Fedora; on openSUSE only the installation was tried, not the download).
- Add packages for `ruxoned`, the settings service of the kernel drivers. Both service packages make a receiver that is plugged in already work without a reboot, never restart the service in an upgrade, and stop it when they are removed. Tested with a real receiver: the Arch packages on one PC, and on one laptop the packages of `ruxoned` for Fedora (SELinux enforcing), Arch and Ubuntu 26.10. The rest only in virtual machines with a simulated receiver, Debian only in a container.
- Leave other programs, such as Steam Input, their access to `/dev/uinput` (tried with Steam and one game on one PC).
- Ask during installation whether the user accepts Microsoft's terms and download the firmware then (source installer, and the Debian and Ubuntu package). `--accept-terms` is no longer required; without an answer the driver is installed without the firmware.
- Add `scripts/uninstall.sh` for source installs: it keeps controller state and firmware unless asked (`--purge`, `--firmware`).
- Move connected controllers to a quieter channel when theirs gets crowded (tested on a really busy channel).
- Change stick and trigger tuning, rumble strength and buttons, and keep several profiles for each controller (tuning tested with both controllers, the rest with a Series S).
- Show the full firmware and hardware version of a controller (tested).

Known limit: a controller whose authentication fails gets its gamepad, but an Xbox One and a Series S left after about 9 seconds and came back.

<!-- commits up to 4b8c1f0086e569f24bcd1f723b4ee38c8480ddf4 -->
