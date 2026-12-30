# Hardware results

The recorded runs of ruxone-us with one real `045e:02fe` receiver. [Compatibility](compatibility.md) has the summary, what is still wanted, and where the runs took place.

## Hardware results (`045e:02fe`)

**Headset volume and mute, 2026-12-08.** Wired headphones with a microphone on the 3.5 mm jack of the Xbox One (`02ea`), daemon and `ruxone-us-audio` with PipeWire 1.6.12 in the Fedora 45 rehearsal guest, channel 165. Three rounds.

- Volume 60 % and 25 %, mute and unmute of the output, set as a desktop does: the tester heard medium, quiet, silence and medium, without crackling. The headset confirmed every change within 20 ms. PipeWire left the level of the samples alone.
- Microphone mute: confirmed by the headset, the recording was silent, and sound came again after it.
- The buttons on the headphones' cable sent nothing to the PC.
- Not tested: the Series S, buttons that a headset reports, the balance between game and chat.

**Headset sound, 2026-12-08.** Wired headphones on the 3.5 mm jack of the Xbox One (`02ea`) and the Series S (`0b12`), both firmware 5.23. Daemon and `ruxone-us-audio` with PipeWire 1.6.12 in the Fedora 45 rehearsal guest, channel 165. Sound 48 kHz stereo, microphone 24 kHz mono.

- One at a time, on both: the output and input devices appeared about half a second after plugging in and went on unplugging, sound was fine, a spoken recording played back well.
- Both at once, the second headset without microphone: sound on both.
- Input worked during sound on both. Rumble during sound was felt on the Xbox One. On the Series S it was not felt, with the headphones unplugged either; its battery was reported low, and the cause is open.
- Channel load: 2 to 3 % without sound, 5 to 6 % with one headset, 8 to 11 % with two. No audio packet was dropped.

**Headset detection, 2026-12-08.** Wired headphones with a microphone on the 3.5 mm jack of the Xbox One (`02ea`) and the Series S (`0b12`), daemon in the Fedora 45 rehearsal guest, channel 165. Plugged in while connected, on both: recognised as a headset (reported as `045e:02f6`), the A button worked meanwhile, and unplugging was noticed. Already plugged in when the Series S was switched on: recognised too. Sound: see the next entry.

**Trigger rumble, 2026-12-08.** Xbox One (`02ea`) and Series S (`0b12`) together, daemon in the Fedora 45 rehearsal guest, channel 165, D-Bus `RumbleTriggers` at level 80. The tester answered each vibration on the controller without knowing the order (two left, two right, one body): 5 of 5 right on each. Both triggers asked for 5 s and stopped after 1 s stopped on both. The other controller never vibrated. Other levels were not compared. In the same run: input on both, Share on the Series S, each controller switched off and on again, `FF_RUMBLE` body rumble after that on both.

**Game rumble on the triggers, 2026-12-08.** Xbox One (`02ea`) and Series S (`0b12`) together, daemon in the Fedora 45 rehearsal guest, channel 165. An SDL 3.4 program rumbled one controller for 8 s at a time (body motors at 50 and 25 of 100). With the option off only the body vibrated. With it on each trigger vibrated more the further it was pulled, and everything stopped with the rumble. The same on both, and the other controller stayed still. One run; no real game, and no other rumble strength.

**USB.** One interface, eight bulk endpoints (`84,85,08,04,05,06,07,09`). Interface 0 claimed over libusb; vendor control register reads and writes work.

**Firmware start from cold, 2026-11-30.** `FCE_DMA_ADDR` read 0 (cold). The cold path wrote the DMA setup registers and sent six chunks (five ILM, one DLM); each completed. After the start request `FCE_DMA_ADDR` read `0x00000001`. The receiver did **not** re-enumerate after the start, unlike a comment in xone.

**Warm marker.** Bit 31 of `FCE_DMA_ADDR` is set by radio initialisation, not by a firmware start or warm restart, and stays latched until power loss. It therefore cannot show that a warm restart completed.

**Warm restart without a power cycle, 2026-11-30.** Stop RX/TX, drain both IN endpoints, reset and power up the WLAN block (`MAC_CSR0 = 0x76623000`), reset the MCU to ROM, then upload the firmware in full. Firmware started and radio init succeeded. Sequence from mainline mt76 via the xonedo fork.

**Confirmed MCU commands, 2026-11-30.** All 32 numbered MCU commands of radio init were answered on the first try. A channel switch with scan enabled is answered after about 340 ms.

**Radio init, 2026-11-30.** The Rust port of xone's radio init completed (chip id `0x7613`).

**Receiver stalls.** An unread WLAN IN queue stops the receiver accepting MCU commands; keep reading both IN endpoints during init and pauses. Registers outside xone's init survive a warm restart; only power loss clears them.

**Association on 2.4 GHz, 2026-11-30.** With pairing channel rotation, an Xbox One controller (`045e:02ea`, firmware 5.23.6.0, previously paired to this receiver under xone) and a Series X|S controller (`045e:0b12`, firmware 5.23.6.0) were associated at the same time, both on channel 6. Each then repeated GIP announce about every 0.5 s and stopped; ruxone has no GIP layer to answer yet. Powering a controller off produced a disassociation and the slot was removed.

**Fixed 5 GHz channels with xone's init, 2026-11-30.** No association on any of 36–48 and 149–165; the controller sent only occasional probe requests.

**Beacon from cold, 2026-12-01.** With xone's init sequence a cold receiver sends no beacon (0 frames in 30 s on channels 1, 6, 36 and 165, checked with an on-air monitor). Writing the three template frames that Microsoft's Windows driver writes (probe request at 0xd000, a Microsoft management frame at 0xd200, association response at 0xd400) plus the beacon slot offsets makes it beacon: on channel 165, 585 beacons in 60 s at a 102.4 ms interval and 6 Mbps, the same interval and rate as Microsoft's driver. The 0xd000 template was the last write needed; why the templates matter is not known. Only channel 165 has been tested this way from cold. The default remains xone's sequence; the template writes are opt-in.

**Association on 5 GHz, 2026-12-01.** With beacons on channel 165 and pairing enabled, the Xbox One controller (already paired) associated within seconds of power-on, in two runs. GIP again stopped after announce.

**Pair button and both controllers on 5 GHz, 2026-12-01.** Channel 165, Windows-like init, pairing enabled for 60 s per run, on-air monitor on the same channel. One run per case unless stated.

- Pair button: the Xbox One and the Series S each sent a pair request after the button was held; ruxone-dev answered with xone's pair response and the controller associated within half a second, then announced. Both controllers were already known to this receiver from earlier xone use.
- Series S from power-on (no button): it associated only after it had been paired to this receiver by the button. Before that it had last been connected to another computer over Bluetooth and sent nothing on channel 165 (two runs).
- Both together, switched on about 5 s apart: in one run both associated with separate client slots and both announced. In the run before, the Series S associated but the Xbox One kept repeating its association request for the whole minute: ruxone-dev had already given it a slot and does not answer a repeated request (xone does the same). Fixed later the same day, see below.
- GIP still stopped after announce in every run.

**Repeated association requests, 2026-12-01.** Channel 165, Windows-like init, pairing enabled for 90 s, on-air monitor on the same channel. ruxone-dev now answers an association request from a controller that already has a client slot: it removes the client and adds it again with a new association response, the order Microsoft's driver uses after a controller drops out. Four runs, both controllers switched on from power-on (already paired): three with both switched on within about 10 s, one with the Xbox One first and the Series S once the Xbox One was connected. In every run both controllers associated, authenticated and got their own input device. In one run both controllers repeated their request (four repeats in all) because some of our association responses did not appear on air; each repeat was answered and both connected within a second. Why those responses went missing is not yet known. Input and rumble on both controllers at the same time, and reconnecting, were tested later the same day (see below).

**GIP up to authentication, 2026-12-01.** Channel 165, Windows-like init, ruxone-dev with the received-packet length fix. One run per controller, each switched on from power-on (already paired). The controller's chunked identify reply (Xbox One 275 bytes, Series S 291 bytes, in 122-byte pieces) was reassembled and every piece acknowledged; ruxone-dev then sent power on and LED on, and the controller answered with status. Its light stayed solid (tester). Without authentication both controllers then sent an unidentified internal message about once a second and stayed connected until the run ended (150 s).

**Authentication, 2026-12-01.** Channel 165, Windows-like init, one run with both controllers switched on about 30 s apart from power-on (already paired). Each completed the GIP handshake and the authentication exchange (ECDH key agreement; the controller's Finished value matched ours), ruxone-dev installed the link key, and from then on both directions were encrypted on air (Wi-Fi monitor). Both lights stayed solid. Input reports (buttons, sticks) arrived from both controllers after authentication; they are not yet turned into an input device.

**Input as an evdev device, 2026-12-01.** Channel 165, Windows-like init, one run per controller, each switched on from power-on. About 0.01 s after authentication `ruxone-dev` created a uinput gamepad ("Microsoft Xbox Controller", virtual bus, the controller's vendor/product ID). With the tester pressing each control once, an evdev viewer showed: A, B, X, Y, both bumpers, View (BTN_SELECT), Menu (BTN_START), Guide (BTN_MODE, sent by the controller as a separate message), both stick clicks, the D-pad as a hat (up/left −1, down/right +1), triggers 0–1023 and sticks over the full −32768…32767 range; on the Series S also Share (KEY_RECORD). Every press had a matching release. When the controller was switched off, the device was removed. Xbox One: 1,608 input reports; Series S: 753; no decode errors. Both controllers at the same time were not tested for input.

**Rumble, 2026-12-01.** Channel 165, Windows-like init, one run per controller, each switched on from power-on. The uinput gamepad advertises `FF_RUMBLE` and `FF_GAIN`; a test command uploaded and played one effect at a time, as a game does: strong only, weak only, both at half, 1 s each, three times. `ruxone-dev` sent xone's rumble packet (left = strong, right = weak, 0–100) and a stop when each effect ended; all packets went out after the link was encrypted. On both the Xbox One and the Series S the tester felt the pattern as described, with the motors stopping between steps. The application's effect upload was answered within 2–20 ms. Trigger motors and effects longer than 1 s were not tested.

**Both controllers at once and reconnect, 2026-12-01.** Channel 165, Windows-like init, the Xbox One and the Series S both connected (already paired), each with its own uinput gamepad, found by its product ID. Two runs, each split into four short sessions; every session started with both controllers connecting by themselves.

- Rumble: one effect each on the Xbox One only, the Series S only and both, in random order. The tester, not told the order, named it correctly in both runs; the packets went only to the addressed controller.
- Input: the tester pressed A three times and moved the left stick on the Xbox One, and pressed Y three times and pulled the right trigger on the Series S. Each gamepad showed only its own controller's input, in both runs.
- Reconnect within a run (the Xbox One in run 1, the Series S in run 2): switched off with its Xbox button, the controller's client and gamepad were removed; switched on again, it associated and authenticated within 7–9 s and got a new gamepad, whose input and rumble worked. The other controller kept its gamepad and its input stayed separate.
- Restart: `ruxone-dev` stopped (its cleanup removes both clients) and started again 5 s later; both controllers, left switched on, associated, authenticated and got new working gamepads within 3 s, without any button press.

**Daemon (`ruxone-usd`, 2026-12-02, one run per item).**

- Start: from a cold receiver (firmware upload) and from a warm one (reset to ROM and full upload), radio on 5 GHz channel 165 about 2 s after start; beacon every 102.4 ms on air, gone right after a stop (SIGTERM, SIGINT).
- Both controllers, already paired, connected without a pairing window and got gamepads; rumble in random order to one, the other and both was named correctly by the tester; input stayed on each controller's own gamepad; the Xbox One switched off and on got a new gamepad while the Series S kept its own; after a daemon restart both came back without a button press within 3–8 s.
- Pairing: a press of the receiver's button opened a 60 s window; the Series S and (in a second run) the Xbox One paired with their pair button and got a working gamepad.
- Found on hardware and fixed: a controller's identify reply could stall after its first chunk and the controller then waited forever; the daemon now asks again.
- Once, on a cold receiver, the receiver's control pipe stopped answering after a failed first read until the VM was rebooted (open).

**D-Bus interface `org.ruxone.Manager1` 1.1 (2026-12-02, one run, Linux test VM, both controllers; clients from ruxone-apps).**

- Receiver state `ready` on channel 165 with firmware name and SHA-256 on the bus; reading is open to any user, pairing and renaming from a non-active (SSH) user are refused by polkit, root is allowed.
- `StartPairing` from the bus: the Series S and then the Xbox One paired with their pair button; `Paired` was signalled once each; a window that nobody answered closed at its end.
- Each controller reached `connected` with model, firmware version 5.23, a stable 32-digit ID (the two differ) and its input device node. The ID stayed the same across a reconnect, a daemon restart (both controllers reconnected without a button press) and a re-pair; user names were kept across all three. No ID appeared in the daemon's logs.
- `TestRumble` buzzed only the named controller (tester, both controllers). `Disconnect` turned the Series S off (its light went out) and it came back with its Xbox button.
- Live input read from the reported input device: left stick full right and the left trigger fully pressed showed as such.
- Receiver unplugged during the session: state `absent`, both controllers and their input devices removed; after the replug the receiver came back from a cold start, ready on channel 165, and both controllers reconnected by themselves.

**Native host (2026-12-02, one run, Arch Linux kernel 7.3.6, no VM, both controllers; `ruxone-usd` as root from a terminal, clients from ruxone-apps as the desktop user).**

- `045e:02fe` on the host with no kernel driver bound: warm start (reset to ROM, full upload), ready on channel 165 about 1.9 s after start.
- Both controllers, paired earlier in the VM, connected without a pairing window. The host has its own ID secret, so their IDs and names were new here; both IDs stayed the same across a re-pair, a power-off from the bus, a receiver replug and a daemon restart.
- As the active desktop user (polkit `allow_active`): pairing, renaming, the rumble test and disconnect worked without a password prompt. The gamepads' input device nodes were readable by that user (logind `uaccess`), so the TUI's input test worked without changes.
- Receiver unplugged and replugged into the same port: state `absent` at once; the daemon saw the new device within 1 s of enumeration, cold-started the firmware and was ready 1.9 s later; both controllers were back about 6 s after the replug. No VM-style restart needed.
- Daemon stopped (SIGINT) and started again: warm start, both controllers back without a button press, same IDs and names.
- Desktop notifications through a real notification daemon (swaync): paired, pairing window ended without a controller, receiver removed, driver stopped.

**Load-based selection, 2026-12-02.** A warm `045e:02fe` in the rehearsal guest surveyed all 12 candidates and chose channel 165 at 0.1% busy. With traffic raising channel 165 to 31.6% busy, it chose channel 161 at 0.7% busy. With auto mode preferring channel 48 and then 44, the Xbox One and Series S both associated, authenticated, and sent input on each of the selected channels. Each controller got a separate uinput device. The daemon's default auto mode selected 165 after a cold firmware upload and sent 196 beacons in a 20-second capture (102.4 ms mean interval).

**Not tested:** 5 GHz channels other than 44, 48, and 165 with a controller, pair button on both controllers in one run, long sessions, `mt76x2u` hand-over on a native host.

On a cold `045e:02fe` in the Linux passthrough guest, a first register read failed with I/O error and subsequent reads returned USB overflow, including after a delayed reopen. On a reproduced overflow the daemon reset the claimed receiver once, read the cold marker, uploaded firmware and brought up the radio. On one warm enumeration, 30 read cycles completed without overflow. Native-host recovery is unverified.

**Receiver selection by USB ID, 2026-12-07 (one run).** In the passthrough guest the daemon picked the `045e:02fe` firmware and refused the `02e6` image. From a warm start on channel 165, the Xbox One and the Series S connected, gave separate input and rumbled independently. The Xbox One paired with the receiver's button. Both reconnected after a daemon restart.

**One controller on Bluetooth beside the receiver, 2026-12-23 (one run, no VM, Arch Linux 7.3.9-arch1-1).** A Series S on the PC's Bluetooth with xpadneo and an Xbox One on the receiver. Button A and rumble reached only the right controller each time, and turning off the Xbox One left the Bluetooth one connected. Paired by button afterwards, the Series S was back on the receiver with its name.

## Installed userspace service

For receivers with an unowned interface (tested with one `045e:02fe`), the installer provides a hotplug service running as `ruxone-us`. Removing the last receiver stops the service. When the receiver is absent, Manager1 clients see the service disappear. The [install instructions](install.md) cover firmware and driver ownership. Controller-initiated wake is on by default and was verified with the installed service.

The local Arch package `ruxone-us 0.2.0-1` passed a native two-controller run on Arch Linux 7.3.6-arch1-1 on 2026-12-04. The Xbox One and Series S delivered separate evdev input and independent rumble. Cycling the Xbox One preserved its stable ID and left the Series S connected. Both reconnected on their own with the same IDs after the service restarted. Radio readiness on the warm restart took 3.40 s, with one successful retry after a USB control read failed.

**Native installed run (2026-12-04, Arch Linux 7.3.6-arch1-1).** The installer verified and reused the firmware. A separate fresh fetch matched the pinned SHA-256, and the fetcher rejected and preserved a modified copy. Physical unplug stopped the service. After replug, the cold first read, firmware-ready marker, and radio-ready marker on channel 165 arrived at 0.06 s, 0.65 s, and 3.43 s after service start began. The corresponding warm restart markers arrived at 0.04 s, 0.70 s, and 3.59 s. Both first reads succeeded on the first attempt.

The Xbox One and Series S each delivered their assigned button press and release on separate evdev nodes. The tester identified two individually addressed force-feedback effects in the order sent. Powering the Xbox One off and back on created a fresh connection with the same stable ID while the Series S kept its node. After the warm service restart, both controllers reconnected on their own within 5.15 s of radio readiness, retained their stable IDs, and delivered independent input again.

## Controller power and status

**Verified on earlier builds:** Host-issued power-off and receiver replug on `045e:02fe` with the daemon are recorded above. A physical replug under QEMU requires the host to attach the new USB enumeration to the guest.

**Guest deep suspend (2026-12-03, one run, no controllers):** An RTC alarm woke the Fedora rehearsal guest after about 11 seconds asleep. The same daemon PID recovered a warm, still-enumerated `045e:02fe` receiver and returned to `ready`. Cleanup of the old session hit a stale USB handle. A later ACPI shutdown stalled after the daemon had stopped, so the VM process was terminated. A fresh boot without suspend shut down normally.

**Attended guest run (2026-12-03, one 02fe receiver, Xbox One and Series S):**

- Both AA-powered controllers reported a standard battery, high level and discharging. Both the four-byte and 35-byte GIP STATUS reports began with the same battery fields. Charging telemetry ships with fixture coverage. Live charging transitions are hardware-unverified. Battery categories are available through D-Bus, `ruxonectl status` and `ruxone-tui`. They do not reach the desktop: UPower discovers kernel power-supply devices, and ruxone-us creates none by design (desktop battery stays with the kernel modules). [UPower Device API](https://upower.freedesktop.org/docs/Device.html)
- On the Xbox One, the tester observed Guide LED off, slow blink and two visibly different steady intensities (6 and 47). The Xbox One continued sending STATUS with its light off. The Series S stayed steady during blink and intensity changes. The Xbox One was restored to solid at 20.
- `Disconnect` turned off the Series S and removed its controller object while the Xbox One stayed connected. Turning the Series S back on created a fresh connection.
- A physical unplug removed both controller objects and input devices. After physical replug and live USB reattach by libvirt, the same daemon cold-started the receiver and both pads reconnected on fresh paths.
- A guest RTC alarm woke the machine after about ten seconds of deep suspend. The same daemon warm-reloaded the receiver and both controllers reconnected automatically. The Xbox One sent its A press and release and the Series S sent its B press and release on their respective input devices.

**Native host deep suspend (2026-12-03, Arch Linux 7.3.6-arch1-1, one 02fe receiver):** The tester left both controllers on during an RTC-woken S3 cycle. The same daemon process recovered after the USB device reset. Both controllers reconnected on fresh paths, and an evdev recorder verified the Xbox One A and Series S B press and release on their respective virtual devices. The receiver’s USB wake setting was disabled for this control run.

**Native S3 control with firmware wake off.** With both controllers initially off and USB wake enabled on the receiver, root hub and upstream controller, the tester pressed Guide on the Xbox One. The PC stayed asleep for about 44.5 seconds and resumed around the RTC fallback. Linux recorded zero wake events for the receiver, and the Xbox One connected after resume. This result applies to this host, receiver and sleep state.

**Native stock-firmware probe (2026-12-03, 02fe, channel 165, S3).** With both controllers off at entry, the probe confirmed wake-enable and traffic-to-host routing. One Guide press coincided with wake after 13.648 seconds. An armed no-press control resumed at the RTC fallback after 47.365 seconds. Linux exposed no wake IRQ for either run. The probe reopened the receiver and confirmed normal routing and wake-disable on both runs.

**Power-off on sleep and shutdown.** The daemon holds a logind delay inhibitor and asks every connected controller to power off before sleep and before the PC powers off, whether or not wake is on. A reboot, a service restart and a package upgrade leave controllers on. Up to 0.2.0-1 the installed service left controllers on at suspend. A sleep at the moment the receiver changes its channel powers controllers off without arming wake. A sleep while the receiver is still starting, or a USB error during the request, can leave them on. Before systemd 255 a reboot counts as a power-off.

**Installed service, native deep sleep (2026-12-06, Arch Linux 7.3.6-arch1-2, systemd 262, one 02fe receiver, Xbox One and Series S, local packages 0.2.0-2 and 0.2.0-3, one run each).** The tester saw both controllers' lights go out in every row and used both afterwards. Wake was enabled on the parent xHCI and disabled on the receiver and root hub.

| Guide wake | During sleep | Result |
| --- | --- | --- |
| On | Xbox One Guide press | Woke after 19.0 s, before the 60 s RTC backup |
| On | No input | RTC, 57.5 s asleep |
| Off | Xbox One Guide press | RTC, 58.6 s asleep |
| Off | PC powered off | Both controllers off; the setting was still off after the next boot |

Service restarts sent no power-off, and both controllers reconnected by themselves. Reboot, sleep during a channel move and an upgrade with wake off have fixture coverage or follow from the stored file; they were not run.

**Daemon wake.** On by default since the change above; the runs below used the earlier opt-in flag `--controller-wake`. The daemon prepares the stock firmware on logind-managed sleep requests. It uses the active channel, after requesting power-off from attached controllers. It reopens the receiver after sleep, restores routing, disables firmware wake and rebuilds the session. Logind must grant a delay inhibitor. The host administrator supplies USB remote-wake policy for the receiver and upstream path. The daemon makes no sysfs wake-policy writes, so a temporary test policy can be restored by the caller. Wake itself requires power at the receiver and platform support for the sleep state. The native S3 trials below used this path. [Linux USB power management](https://docs.kernel.org/driver-api/usb/power-management.html)

**Native daemon S3 controls (2026-12-03, Arch Linux 7.3.6-arch1-1, one 02fe receiver, channel 165).** The daemon confirmed both firmware arm commands before sleep and restored normal routing after resume in the four runs below. The tester reported that each Guide press coincided with early resume. Separate press timestamps were unavailable. Linux reported no wake IRQ. The two idle runs resumed near their RTC deadlines.

| Entry and control | USB receiver and root hub wake | Time asleep |
| --- | --- | --- |
| Both pads off, Xbox One Guide press | Enabled | 12.011 s, before the RTC backup |
| Both pads off, no input | Enabled | 47.928 s, near RTC deadline |
| Both pads off, Xbox One Guide press | Disabled | 12.633 s, before the RTC backup |
| Both pads connected, daemon requested power-off, no input | Enabled | 45.555 s, near RTC deadline |

The xHCI controller and upstream bridges remained wake-enabled throughout, including the receiver/root-hub-disabled control. The matched xHCI test below isolates the upstream controller’s wake policy. The same daemon rebuilt the receiver session. Both controllers later supplied verified evdev input on fresh associations after power-on. One earlier attached-at-entry attempt hit a USB control error during preparation. The daemon restored routing and recovered after the RTC woke the host. An accidentally interrupted attempt was excluded from the idle comparison. Separate hardware evidence is needed for other receiver and sleep-state combinations.

**Native wake carry-over comparison (same host and receiver).** With receiver and root hub wake disabled and upstream PCI wake enabled, the tester reported that Guide coincided with resume after **10.824 s** when the daemon armed the firmware. After confirmed firmware wake-disable and a warm restart with wake opt-in off, the next Guide press left the host asleep until near the RTC deadline (**43.937 s**). The receiver stayed plugged in throughout. Ordinary recovery and warm startup were sufficient to avoid observed carry-over in this pair. The direct-command comparison below isolates firmware wake-disable.

**Native wake-disable-only comparison (same host and receiver).** A one-shot probe confirmed both arm commands with stock Microsoft firmware. The tester pressed Guide about 10 seconds after visible sleep and the armed control resumed after **11.061 s**. In the matched run, the probe armed the firmware and then confirmed only the wake-disable command on the same live USB claim before S3. It retained the explicit traffic-to-host routing and MAC configuration, with no firmware reset before sleep after arming. The tester pressed Guide at about the same time and the host resumed near the RTC deadline after **44.951 s**. USB wake policy matched in both runs. The wake-disable command was sufficient to suppress observed Guide wake in this pair. Reset-only behavior remains unverified.

**Native xHCI wake-path comparison (same host and receiver).** Firmware arm and cleanup confirmed in all three trials. The receiver and USB root hub wake policies stayed disabled, upstream PCI bridge wake stayed enabled, and only the receiver’s parent PCI xHCI wake policy changed. The tester timed the first two Guide presses at about 10 seconds and the last at about 12 seconds.

| Parent PCI xHCI wake | Time asleep | Tester observation |
| --- | --- | --- |
| Enabled | 11.927 s | Immediate wake on Guide |
| Disabled | 45.299 s | Guide did not wake the host, resume near RTC |
| Restored to enabled | 17.642 s | Early wake about 5 seconds after Guide |

Early Guide wake depended on the parent xHCI wake policy on this host. Linux exposed no wake IRQ, so the exact electrical signal remains unmeasured. The same daemon returned to ready after each trial and the helper restored the host’s wake policy and cleared the RTC alarm.

**Profiles and button remapping (D-Bus minor version 9; guest run 2026-12-18, one 02fe receiver, one Series S, one run).** With a profile that sends B for A and down for up, A read as `BTN_B` and up as `ABS_HAT0Y` +1. Switching the profile while A was held released `BTN_B` and pressed `BTN_A`, and no key stayed stuck. After the controller was switched off and on, and after a daemon restart, the profile was still active with its map. Different maps on two controllers at once, the Elite paddles and resume from sleep are hardware-unverified. Unit tests cover the map on decoded reports (swap, off, several buttons on one key, Guide, Elite Series 2 paddles, a key the controller lacks) and switching maps with buttons held. D-Bus tests cover the profile methods. Checks for testers: map a button and a paddle with `ruxonectl remap`, hold it while switching profiles with `ruxonectl profile … next`, and watch evdev for a stuck key; reconnect, restart the daemon and suspend, and check that each controller keeps its own active profile.

**Tuning per controller and the kept Guide light (D-Bus minor version 8; guest run 2026-12-09, Fedora guest kernel 7.2.11, one 02fe receiver, Xbox One and Series S, one run).**

- While the tester held the Xbox One's left trigger and stick still, `SetTuning` with a 50 % trigger end and a 50 % inner deadzone changed the evdev values at once. The trigger read about 423 untuned and about 839 tuned, without any new movement. `ResetTuning` brought back the untuned values, and setting it again repeated the change.
- `SetGuideLed` slow blink was stored. The tester turned the Xbox One off and on. Both controllers came back on fresh connections with their slots swapped. The Xbox One showed its slow blink again and kept its tuning. The Series S kept the defaults. On a later half pull, the Xbox One trigger reached 1023 and the Series S trigger peaked at 874.
- A second run (2026-12-18, one Series S): a 25 % deadzone, a 60 % outer edge, the smooth curve, inverted Y, a trigger range of 20 to 80 % and 30 % rumble strength each had the expected effect, and the deadzone was kept after the controller was switched off and on. The terminal app showed the input preview live beside the tuned stick.
- Not run on hardware: resume from sleep, and the 1.5 s input hold at connect. These have unit and D-Bus test coverage only.

## Pairing again, 2026-12-23

One `045e:02fe`, a Series S, with the check that ignores requests to other receivers: paired by button three times. After the first time it was switched off and on and reconnected without the button.

## Session of 2026-12-26 on a PC

ruxone-us 5079c1c on one Arch PC, one `045e:02fe`, an Xbox One and a Series S together. Passed: ten replugs of the receiver, switching both controllers off and on ten times, five minutes without a touch, quick changes of the Guide light (the last one always arrived), each motor alone, and rumble while a headset plays. Also passed: the receiver started while both controllers were already searching for it, 10 times with this version and 5 times with the older c200caf; and no motor ran on after a controller had left during an endless rumble and come back.

**Idle controllers,** one minute, the same day: the one left alone went off after 61 to 62 s while the other, in use, stayed on; it came back without pairing; a held stick kept a controller on for 90 s; both left alone went off.

**Failed: staying connected without authentication** (`--test-auth-fail`). Each got its input device, left 8.8 to 9.4 s after it had associated and came back by itself, 28 times out of 28 in four runs. In between, buttons, stick and rumble of the Xbox One worked; for the Series S the test could not tell. The log cannot tell whether the controllers end the link themselves. Without the option both authenticated and worked. [Tests with simulated controllers](tests-without-controllers.md#fixture-only-evidence) are elsewhere.

**The day before, 2026-12-25, same version and PC:** full versions read over D-Bus: firmware 5.23.6.0 on both, hardware 1284.1.1.1 (Xbox One) and 1032.1.1.1 (Series S). Switched off by command, the Series S left after 1.2 s and its light went out at once.

**Changing a busy channel, the same day, 5079c1c, the Series S alone, one run:** a Wi-Fi card in the PC kept channel 165 at 61% busy. After three such samples the daemon moved to 161, which took 0.24 s. The controller stayed connected and its stick input went on. A second attempt, to lose the controller during the move, gave no result: it was gone before a move started. So a controller that does not follow is untested on hardware.

**Restarts and sleep** on the same PC: five restarts of the PC with the package 0.2.0-5 (163097b); both controllers stayed on and came back each time, without a replug. Four sleeps: 11 s and 12 s and one of 1.1 h with 0.2.0-5, one of 18 s with 5079c1c. Each time the receiver was ready and both controllers connected afterwards, without a replug or pairing.

**Failed once: waking by a controller was not prepared before the long sleep.** A USB transfer failed, the log said `controller wake not armed: firmware arm failed`, and the driver did not try a second time ([it does since](#session-of-2026-12-27-on-a-pc)). The nine earlier times in that PC's log worked.

## Session of 2026-12-27 on a PC

ruxone-us 73975c8 as Arch package on the same PC, one `045e:02fe`, the Series S, with the apps (ruxone-apps ae38da2). It took the place of the kernel module ruxone, and the controller kept its name, profile and Guide light. Passed:

- Pairing from the desktop app, and the end of the pairing window after a minute without a controller.
- A new name, a profile with another deadzone and button A sending B, also after the controller was off and on, and the Guide light.
- Two minutes of use without a break, and two replugs: ready after 4.2 s, with one reset of the USB port because the first read failed, and after 3.7 s.
- A wired headset with its microphone: the tester heard a tone and their own voice.
- Stopping and starting the service.

**Waking the PC by the controller:** in one sleep with 73975c8 the Xbox button did not wake the PC. The log said `controller wake not armed: firmware arm failed`, as once before. Since d4fa74f the driver tries that USB write a second time. With this version the button woke the PC in three short sleeps out of three, and the receiver was ready 4 to 5 s later. The first try worked each time, so the second one has not been needed on hardware yet.

**Replugs with d4fa74f:** five more, ready after 3.7 to 3.9 s each time.

**Failed: the notification of an unplugged receiver.** The two replugs with 73975c8 gave the right one. Of the five with d4fa74f the first said that the driver had stopped and four said nothing: the service stops with its last receiver, often before the apps read its state. With the fixes on both sides (ruxone-us 94b8da5, ruxone-apps 78f1608) five more unplugs on the same day each gave the right one, once. After two of these replugs the first read failed again and the driver reset the USB port once; ready after 3.8 to 4.2 s.

## Session of 2026-12-28 on a PC, with Steam

ruxone-us e1e91e8 as Arch package on the same PC (kernel 7.3.9), one `045e:02fe`, the Series S, with the apps (ruxone-apps 4c0f543). It took the place of the kernel module ruxone-c while the receiver was plugged in. No replug and no restart was needed; the first read failed once and the second try worked.

- **Steam and one game:** Steam listed one controller. Every press counted once, nothing was stuck, the Xbox button and rumble worked. Switched off with its own button and on again, the controller worked on in the same game. Steam's own virtual gamepad was there beside the controller; which of the two the game used was not recorded.
- **The same package installed again while button A was held:** the service ran on and the controller stayed connected. The check that A stays held failed: A was released once and pressed again. The tester had let go of it for a moment, as they said themselves. The log has no times for it, so it does not prove that. A restart of the service afterwards worked: the receiver was ready after about 4 s, the controller connected and A arrived.
- The desktop app started from the menu and showed the controller.

## Session of 2026-12-29 on a PC

The Arch package of ruxone-us 0.2.2 before its release, on the same PC (kernel 7.3.9), one `045e:02fe`, the Series S and then the Xbox One, with the apps 0.1.1. It took the place of the kernel module ruxone-c. The services now may use only the system calls they need.

- **Switched off by the driver and on again, ten times with each controller:** 20 of 20 connected and authenticated with one press of the Xbox button. Rumble and Guide light worked on each.
- **Button A held while the driver switched the controller off:** released after 0.1 s with each.
- **With the Series S:** paired again from the desktop app, the receiver unplugged and plugged in again, and one short sleep, from which the Xbox button woke the PC.
- **One open point:** in a first try the Series S was not seen for the 60 s in which it should have been switched on, while the Xbox One was still connected. The log has no contact and no error from that minute. The tester was probably busy with something else then. The next press worked, and so did the ten starts after it.
- No refused system call and no missing permission in the log. `ruxoned` 0.2.2 ran with both kernel modules in the same session, also without one.

Not part of this session: a headset, and the faults that the other changes of 0.2.2 are for, such as lost messages.

## Session of 2026-12-30 on a PC

The Arch package of ruxone-us 0.3.0 before its release, on the same PC (kernel 7.3.9), one `045e:02fe`, the Series S and the Xbox One, with the apps 0.2.0. It took the place of the kernel module ruxone. No check failed.

- **Stored settings, with both controllers connected:** the Series S got another name, profile, deadzone and a dim Guide light, and the Xbox One kept its own. Both had theirs again after they were off and on, after a restart of the service, and after a sleep from which the Xbox button of the Series S woke the PC. A reset showed the normal light at once, and `Identify` gave back the light from before.
- **Strength of a curve, left stick of the Series S held still at 0.56 to 0.57:** smooth gave 0.32 at 100 %, 0.44 at 50 % and 0.57 at 0 %; aggressive gave 0.75 at 100 % and 0.66 at 50 %. Each is within 0.01 of the calculated value. At the edge each gave 1.0. Curve and strength were still there after the controller was off and on.
- `ruxoned` 0.3.0 with the kernel module ruxone passed the same test of the stored settings on that day ([results](https://github.com/ruxone-dev/ruxone/blob/main/docs/compatibility.md)).

Not part of this session: two services that use the settings files at the same time, the strength of a curve through `ruxoned`, and a headset.

## Channel policy

The daemon measures load at each receiver startup, using non-DFS channels 1, 6, 11, 36, 40, 44, 48, 149, 153, 157, 161, and 165. It keeps its preferred channel (165 by default) if it is at most 10% busy and meets the band rule. Otherwise it chooses the quietest 5 GHz candidate, favoring 149–165 on ties. A quieter 2.4 GHz candidate becomes eligible when every 5 GHz channel exceeds 10%. `--channel N` pins the operating channel for the session. Fixed startup still tunes across the same candidate table during radio initialization.

Auto mode publishes three measured alternates at startup. When all associated controllers are authenticated and protected and pairing is off, the daemon requests one survey of a quiet alternate channel every ten seconds, or every five and only of 5 GHz channels while the current one is busy. It gives precedence to quiet channels with recent empty network lists. A controller survey counts visible networks. The receiver's idle and busy counters supply the load measurements. The daemon rewrites the beacon when a valid survey reply changes the ranked list. This update leaves the operating channel and controller slots in place.

Three consecutive five-second samples at or above 35% busy qualify as sustained load. To move from a 5 GHz channel, the daemon requires an already advertised 5 GHz alternate with measured load at or below 10% and an empty controller survey from the last two minutes. These cutoffs and the 30-second move cooldown are driver policy. If no alternate qualifies, it keeps the current channel and reports why. The daemon sets the beacon's switch flag, notifies each controller of the same target receiver timestamp about 200 ms ahead, then submits a timed switch. After the target it confirms the destination with a synchronous tune to the same channel, clears the flag and logs which controllers it hears there. A step that fails after the first notice is repeated every second. A controller that does not follow is lost and joins again; the others stay connected, and no move starts for 10 minutes. (Until 2026-12-25 such a failure restarted the receiver session and disconnected everybody; the runs below are from that time. Under the new rules a move that works was run on hardware, see the end of the section "Session of 2026-12-26 on a PC"; a failure was tested with a fake receiver only.) A fixed channel disables runtime surveys and moves.

### Installed daemon rehearsal (2026-12-04)

One `045e:02fe` receiver with pinned Microsoft firmware, an Xbox One `045e:02ea` and a Series S `045e:0b12`, in the Fedora 45 rehearsal guest.

- **Startup.** Quiet auto startup selected channel 165 at 1.4% busy. In one isolated load window, two separate service startups measured channel 165 at 58.4% and 58.7% busy. Both chose channel 36 at 1.2% and 1.1% busy, respectively. On the second startup, protected input from each pad showed its assigned button, and the tester confirmed separate rumble on each pad. Both reconnected after individual power cycles. The Series S needed a second association after an authentication timeout.
- **Active move.** The installed daemon moved from 165 to 44 with both pads active. Both acknowledged the same target timestamp. Protected input continued on the original slots and BSSID with no pairing, reassociation or key writes. The USB report gaps spanning the estimated retune time were 26.1 ms for Xbox One and 30.2 ms for Series S. Over the five seconds on either side, the largest gaps were 44.5 and 202.2 ms respectively.
- **Alternate refresh.** Valid controller survey replies led to changed alternate lists on operating channels 44 and 36. Both pads sent protected traffic before and after each beacon update. There was no intervening retune or slot change in the measured windows.

These observations cover the installed userspace daemon on the tested receiver and controllers. Other receiver variants and controller combinations still need qualification for active moves.
