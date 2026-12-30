# Using ruxone-us

`ruxonectl`, `ruxone-tui` and `ruxone-controllers` are the programs from [ruxone-apps](https://github.com/ruxone-dev/ruxone-apps). Everything they change can also be done over [D-Bus](dbus.md). The service keeps the settings, so they work without an app running.

## Battery, power and light

`ruxonectl status` shows the controller's battery level and charging state when available. Live charging transitions are hardware-unverified. `ruxonectl disconnect NAME` sends controller power-off. `ruxonectl identify NAME` shows which controller is which: it rumbles and its Guide light blinks for 3 s. The [D-Bus interface](dbus.md) also offers `SetGuideLed` for the controller's Guide light.

**The battery shows in the ruxone-apps programs and over D-Bus, not in the desktop's own panels.** GNOME, KDE and other panels read batteries through UPower, which finds them as kernel power-supply devices. A userspace driver creates none, so the desktop's power menu and battery widgets do not list the controller. This is deliberate: the kernel modules ruxone and ruxone-c register a power-supply device, and ruxone-us does not imitate one (for example through `/dev/uhid`). If you need the level in the desktop, use xone or xonedo. `ruxone-notify` from ruxone-apps announces a low battery.

## Tuning

Over D-Bus (`SetTuning`, `ResetTuning`; [keys](dbus.md#tuning)) each controller can have its own stick deadzones (inner and outer), response curve and its strength, inverted Y, swapped sticks, trigger range and rumble strength. The daemon applies them before the input device, so they work without an app running. They are kept per controller in `/var/lib/ruxone-us/controller-tuning`, as is the Guide light chosen with `SetGuideLed`, and both come back when the controller reconnects, also after resume (after a sleep a test found the stored deadzone set again and the light was right; whether the stick then used the deadzone was not measured). The defaults change nothing. Deadzones, a response curve, inverted Y, trigger range, rumble strength and the kept Guide light were checked on hardware, the strength of a curve at 0, 50 and 100 %; swapped sticks are hardware-unverified ([compatibility](hardware-results.md#controller-power-and-status)).

## Profiles and button remapping

Each controller can have up to eight named profiles (`AddProfile`, `SelectProfile`, …; [details](dbus.md#profiles-and-button-map)). A profile holds the tuning and a button map: every button or Elite paddle can send another button's key or nothing. A button mapped to one the controller does not have keeps its own key. Switching profiles applies at once, also in a game, and releases any key whose button moved, so none stays stuck. The active profile is kept per controller with the tuning. `Default` changes nothing until you edit it. With `SetProfileButton` a button of your choice selects the next profile while you hold Guide, and the triggers rumble briefly; it is off by default, and [Guide then reaches games a moment later](dbus.md#changing-the-profile-from-the-controller) (hardware-unverified). Remapping and profiles were checked on hardware with one Series S; two controllers with different maps and the Elite paddles are hardware-unverified.

## Trigger rumble

Some games have effects of their own for the triggers, for example Forza. They cannot reach the controller: Linux's rumble interface only has the two body motors.

Instead, a game's normal rumble can also play on the triggers: the further you pull one, the stronger. This works in every game that uses Linux's normal rumble (`FF_RUMBLE`), but it is not the effect the game was made with. It is **off by default**. Turn it on for each controller with `ruxonectl trigger-rumble NAME on`, with `t` in the TUI or with the D-Bus method `SetTriggerRumble`; it is remembered. Tested on the Xbox One and Series S.

Programs can run the trigger motors directly with the D-Bus method [`RumbleTriggers`](dbus.md).

## Controller models, paddles and the Elite profile

| Controller | USB product ID | Extra inputs | Status |
| --- | --- | --- | --- |
| Xbox One (model 1708) | `02ea` |  | Tested |
| Xbox Series X\|S | `0b12` | Share | Tested (one Series S) |
| Other Xbox One models | `02d1`, `02dd` |  | Hardware-unverified |
| Elite | `02e3` | four paddles, profile | Hardware-unverified |
| Elite Series 2 | `0b00` | four paddles, profile | Firmware 5.23: controls, rumble and four separate paddle keys ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)). Which paddle is which, and the profile: hardware-unverified |
| Adaptive Controller | `0b0a` | profile | Hardware-unverified |
| Licensed pads that pair with Microsoft's receiver |  | Share, if announced | Hardware-unverified |

Paddles are `BTN_GRIPL`, `BTN_GRIPR` (upper) and `BTN_GRIPL2`, `BTN_GRIPR2` (lower). They are silent while the controller maps them to other buttons itself. The selected profile is `ABS_PROFILE`.

## Sleep and power-off

Connected controllers are asked to power off when the PC goes to sleep or powers off. They stay on across a service restart and, with systemd 255 or newer, a reboot, and reconnect by themselves. Older systemd does not tell a reboot from a power-off, so they power off there too. This uses logind's delay inhibitor. Without logind, controllers stay on. The daemon waits for receiver replug and reinitializes the receiver after system resume.

## Idle controllers

A controller that nobody has used for 15 minutes is switched off to save its batteries. Switch it on again with its Guide button; it need not be paired again. Each controller has its own time.

- Buttons, D-pad, paddles, Share and Guide count when they change and while they are held.
- Sticks and triggers count when they move by a sixteenth of their range or more, and while they are held past half way. A drifting stick does not count.
- Running rumble, sound to or from its headset, and every key of a Chatpad count too. A headset that is only plugged in does not.
- On wheels, guitars and drums a pedal, lever or tilt counts when it moves, not while it stays.

To change the time, here to half an hour, use `ruxonectl idle 30`, `s` in `ruxone-tui` or the desktop app's **Receiver** page. It takes 1 to 1440 minutes (a day); `ruxonectl idle never` keeps controllers on. Or without the apps, where `0` is never:

```sh
busctl call org.ruxone.Manager1 /org/ruxone/Manager1 org.ruxone.Manager1 SetIdlePowerOff u 30
```

It applies at once, and when the time changes, every controller's time starts again. The setting is kept in `/var/lib/ruxone-us/idle-power-off` across restarts, reboots and upgrades. `ruxone-usd --idle-power-off MINUTES` overrides it, for example in a systemd drop-in.

## Waking the PC

Waking the PC with the Guide button is on by default. Before sleep the daemon prepares the receiver's firmware for it. Turn it off with `sudo ruxonectl wake off`, or without the apps:

```sh
sudo busctl call org.ruxone.Manager1 /org/ruxone/Manager1 org.ruxone.Manager1 SetControllerWake b false
```

The setting is kept in `/var/lib/ruxone-us/controller-wake` across restarts, reboots and upgrades. `ruxone-usd --controller-wake` and `--no-controller-wake` override it, for example in a systemd drop-in. The daemon does not change the host's wake policy. The USB controller that the receiver is plugged into must be allowed to wake the PC. If it is not, controllers keep working and the log (`journalctl -u ruxone-us`) names it: `wake is disabled on USB controller 0000:02:00.0`. Allow it, with the name from your log:

```sh
echo enabled | sudo tee /sys/bus/pci/devices/0000:02:00.0/power/wakeup
```

That lasts until the next restart. To keep it, put this line in `/etc/udev/rules.d/90-usb-wake.rules`:

```text
ACTION=="add", SUBSYSTEM=="pci", KERNEL=="0000:02:00.0", ATTR{power/wakeup}="enabled"
```

Guide wake was verified with an Xbox One and a Series S controller and a 02fe receiver on one Arch PC in deep sleep (`cat /sys/power/mem_sleep` shows `[deep]`), and once by a tester with an Elite Series 2 and a 02e6 receiver ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)). Other receivers and PCs that sleep with `s2idle` are hardware-unverified. See the [compatibility evidence](hardware-results.md#controller-power-and-status).

## Headsets

A headset on a controller shows up as an output and an input device in the sound settings of PipeWire desktops, and goes when it is unplugged. Choose it there. It never becomes the default by itself if the PC has a sound card. The driver allows up to four headsets at a time, two of them in stereo; two at once were tested, more are hardware-unverified.

Volume and mute in the sound settings set the headset's own, and buttons that the headset reports show up there (those on the cable of 3.5 mm headphones did not in our test). A headset that keeps a control to itself has two: its own and the one in the sound settings. If a stereo headset has a balance between game and chat, a second output, "Chat", appears when you first move it: send voices there (hardware-unverified). The volume and mute of the first output are the headset's, so they also affect the chat.

| Headset | Status |
| --- | --- |
| On the 3.5 mm jack | Tested (sound: Xbox One and Series S, also both at once; volume and mute from the sound settings: Xbox One) |
| Wired Xbox chat headset, stereo headset adapter | Hardware-unverified |
| Wireless, paired directly to the receiver | Hardware-unverified |

See the [results](hardware-results.md#hardware-results-045e02fe).

### Wireless headsets without encryption

A wireless headset that pairs with the receiver itself has to authenticate. Only then is its connection encrypted. If that fails three times, ruxone-us uses it all the same, with limits:

- **Sound works,** but it is not encrypted: somebody nearby with the right radio equipment could listen in on what you hear, calls included, or play something to you.
- **The microphone stays off,** so that nobody can listen in on you and your room. There is no input device for it, and the sound settings cannot turn it on. The driver tells the headset to mute its microphone and drops anything it still sends. Whether a headset really stops sending then has not been checked with a real one: if it has a mute button, press it.
- **Four models stay silent** because they play nothing without authentication: Razer Thresher (`1532:0a16`), two versions of the Razer Kaira Pro (`1532:0a25`, `1532:0a27`) and the LucidSound LS35X (`2f12:0023`). The list is xone's.

How to tell: the headset has an output but no input device, and `journalctl -u ruxone-us` says "not authenticated, so its sound is not encrypted and its microphone stays off". Switching the headset off and on makes it try again. All of this is hardware-unverified. It does not concern a headset on a controller's jack: that one uses the controller's connection, and works only if that is encrypted.

## Chatpad

A Chatpad on a controller types like a keyboard. **It is off by default, because it would let somebody nearby type on your PC:** the receiver connects any device that asks, and nothing in Microsoft's protocol as this driver implements it proves that a controller is a real one, or yours. Somebody in radio range who imitates a controller with a Chatpad could open a terminal and run commands as you. Encryption does not help, because they get a key of their own. See [what somebody nearby can do](architecture.md#who-could-attack-what).

If you use a Chatpad, switch it on for that one controller: `ruxonectl chatpad NAME on`, the TUI, the GUI or the D-Bus method `SetChatpad`. It asks for an administrator's password, because it is for every user of the PC and the login screen too. It is remembered. All other controllers stay off, also ones that connect for the first time. `ruxonectl chatpad NAME off` removes the keyboard at once, releases its keys and needs no password.

- The controller is recognised by its serial number, so no keyboard exists before it has told that over the encrypted link. A controller without a serial number, or one that failed authentication, cannot have a Chatpad.
- **What is left:** somebody who knows the controller's serial number can still imitate it, with a keyboard. The number is no secret: every PC or console that the controller connects to can read it. So switch a Chatpad on only for a controller you use one with, and off again when you no longer do.
- Only one Chatpad per controller is used. A new keyboard appears at most once a second, and after eight in a row once a minute, so a loose plug cannot flood the PC.

While it is off, `journalctl -u ruxone-us` says so when a Chatpad is plugged in, and the controller works as without one. Chatpads are hardware-unverified.

## Several receivers

The daemon drives every receiver plugged in, each with its own pinned firmware, session and controllers. The start sequence is the same for all, as in xone. Each receiver takes a channel no other one uses while a quiet one is free. Apps show them as `receiver0`, `receiver1`, … by the USB port they are in: `ruxonectl pair --receiver 1`, Tab in the TUI. Two physical receivers at once are hardware-unverified. If you have a hardware-unverified receiver, or a controller other than the two tested, please [help test it](testing.md). It takes about ten minutes.

## Receiver address

Some counterfeit receivers share one radio address. Two of them in range disturb each other: controllers may connect to the wrong one or drop out. The daemon warns when a receiver has an address known to be shared this way, or the same address as another receiver it drives. The warning never shows the address.

To give a receiver its own address, write its USB port and a new address into `/etc/ruxone-us/receiver-addresses` (one line each; `#` starts a comment), then restart the service:

```text
# USB port  radio address
3-1.2       62:45:bd:xx:xx:xx
```

The status line `receiverN: 045e:… on USB port 3-1.2` (`journalctl -u ruxone-us`) shows the port. Replace each `xx` with a hexadecimal byte of your choice. Controllers only connect to addresses that start with `62:45:b0` to `62:45:bf`, so the daemon refuses any other address, a multicast address, a port or address listed twice, and stops with the line number. The address applies while the daemon drives that receiver; nothing is written to the receiver, and removing the line restores its own address. Only use this if you need it: **controllers must be paired again** after each change, because they remember the receiver by its address. The port is where you plug the receiver in, so keep it in the same port. The file must be readable by the `ruxone-us` user; a receiver whose USB port is not known keeps its own address. `--address-file PATH` reads another file. Like xone's `override_mac`. Tested on a genuine `045e:02fe` with an Xbox One and a Series S; never on a counterfeit receiver.
