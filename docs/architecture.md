# Architecture

ruxone-us is a userspace (libusb) driver for Microsoft's Xbox Wireless receivers (`045e:02fe`, `02e6`, `02f9`, `091e`; tested on `02fe` and `02e6`; MediaTek MT76x2U-based, Microsoft firmware). Its sister projects [ruxone](https://github.com/ruxone-dev/ruxone) and [ruxone-c](https://github.com/ruxone-dev/ruxone-c) are kernel modules for the same receivers ([comparison](comparison.md)). What was tried on hardware is in [Compatibility](compatibility.md).

## Layers

Each layer is its own crate and does not reach past its neighbour.

```text
Daemon                            ruxone-usd          one thread and session per receiver,
                                                      serves the D-Bus interface
Control interface (D-Bus)         ruxone-ipc          org.ruxone.Manager1: types, server, proxies
Runtime                           ruxone-session      receiver session, firmware load, GIP clients,
                                                      event loop, cleanup (uses every crate below)
Linux input (uinput/evdev)        ruxone-uinput       uinput gamepad with force feedback
                                  ruxone-controller   gamepad report -> input events
GIP session / authentication      ruxone-protocol     packets, chunks, per-client state
                                  ruxone-auth         controller authentication
Wireless clients                  ruxone-radio        802.11 records, client slots
MT76 firmware and radio           ruxone-mt76         firmware, MCU, radio, beacon, pairing
USB transport                     ruxone-transport-usb  libusb claim, control/bulk transfers
                                  ruxone-firmware     firmware container validation (no I/O)
```

- **Transport** knows USB only: claim, register access over the control endpoint, bulk OUT `0x04`, bulk IN `0x85` (commands and events, including encapsulated WLAN) and `0x84` (direct WLAN). It refuses to open when a kernel driver owns interface 0.
- **mt76** speaks the chip: firmware upload and start, warm reset to ROM, numbered MCU commands with confirmation, radio init with clearing the receiver's key tables, channel switch, beacon and template frames, client association and keys. It talks to the transport through small traits (`MtIo`, `MtReset`, `MtPacket`) so every sequence is testable with a fake.
- **radio** decodes what the receiver delivers and tracks controller slots. Slots carry a generation token: queue asynchronous work with the token captured when a WCID was observed, so a reused WCID is never confused with the old controller.
- **protocol** parses GIP with fixed bounds and reassembles chunked messages per adapter-local GIP client. GIP client IDs are independent of radio WCIDs.
- **controller** maps the reports of gamepads, instruments, arcade sticks and wheels to input events; **uinput** creates the Linux input device and answers force-feedback requests (optionally on a thread of its own, so an application's upload never waits for the radio loop).
- **session** is the runtime the daemon and the `ruxone-dev` developer tool share: the logged USB session with confirmed MCU commands, the firmware load (cold, or a warm receiver reset to ROM), xone's event handlers (pairing, association, encryption, loss), one GIP client per controller, one pad per controller, the event loop and the cleanup that leaves the receiver quiet. It is generic over the receiver (`Link`) and the input device (`Pad`), so the loop is tested with fakes.
- **fixtures** (`ruxone-fixtures`, test only) writes the shared protocol fixtures in `crates/fixtures/data/` from the crates above: GIP packets, input reports and their evdev state, rumble, a whole authentication exchange and the mt76 operations at the `MtIo` boundary. A test fails when a crate no longer produces them (`RUXONE_BLESS=1 cargo test -p ruxone-fixtures` rewrites them). ruxone-tools keeps a copy in `fixtures/` for the kernel modules' unit tests; its `docs/fixtures.md` describes the format.
- **Accessories and device classes** (session `gip`): GIP client 0 of a radio link is the device itself, client IDs 1 to 15 are accessories plugged into it. An accessory becomes known with its announce, is attached once its identify reply arrived (an unreadable one counts as an unknown class), and is detached by a status without the connected flag, the announce of a different device, a new announce of a controller that is not authenticated yet, or the loss of the controller. Its packets never reach the controller's state. The class list in the identify reply decides what a device becomes: only a gamepad (or a device that names no class) gets a gamepad input device. Headsets, Chatpads, instruments, arcade sticks and wheels are driven (below). Other classes are recognised but not driven.
- **Headsets** (session `gip::headset`, `audio`): a headset is started as in xone (format, power on), then runs as a stream. Each stream connects to at most one program through a socket ([`dbus.md`](dbus.md)). The receiver loop is the clock: every 8 ms it sends what the program delivered, or silence, and never waits. At most four headsets run at a time, two of them in stereo. A packet the receiver has no room for is dropped. A failure of the sound path ends only the stream. Unlike in xone, sound starts only once the link is encrypted, and the headset keeps the volume it reports. Volume changes go to it one at a time.
- **Chatpads** (session `gip::chatpad`, `ruxone-uinput` `chatpad`): the HID report descriptor from the identify reply and every HID report go to the kernel's HID driver through `/dev/uhid`, as xone gives them to the HID layer. The driver has no key map. The Chatpad's Guide button is a separate key device. Unlike in xone, a Chatpad types only if it was switched on for this controller, by its stable ID, and the link is authenticated and protected, because [anybody nearby could imitate one](#who-could-attack-what). So nothing types before the serial number is known, and never on a controller with a temporary ID. The loop looks at the setting on every pass; switched off, or when the controller starts over, the keyboard is removed at once, which releases its keys (the Chatpad is not told). One Chatpad per controller is used. At most one keyboard a second is created per controller, and after eight one a minute (a loose plug), until none was asked for during a minute, as in the kernel modules. Its HID device is on the virtual bus, so that no driver made for USB devices takes it. What is typed is blanked out of the debug log.
- **Instruments** (controller `instrument`): the Rock Band 4 guitars and drum kit get an input device with their own name, controls and report decoder, without rumble and Guide light. The two Mad Catz ones do not complete the handshake with a host that acknowledges as xone does, so, as in xone, the host sends only the final "complete" message. Such a link has no key and stays unprotected: Chatpads and headset sound are not started on it, no serial number is requested, and the channel is not moved while it is connected.
- **Arcade sticks and wheels** (controller `stick` and `wheel`, session `gip/setup`): what they have comes from the device, so the input device is created later than a gamepad's. Once authenticated and on a protected link, the host asks for the static configuration; a wheel also sends its state. The request is repeated on keep-alives and after some input reports without an answer (10 from a stick, 50 from a wheel). A stick that stays silent after three requests is used as a plain one with six buttons until it answers. Its latest report is kept, so a button held since before shows on the new input device; a wheel has no usable ranges without the answer, so it waits. No rumble, force feedback or Guide light.
- **ruxone-us-audio** is the program at the other end: it runs in each user's session and shows the headsets as PipeWire sinks and sources. The daemon itself has no sound dependency. It buffers a few milliseconds and lets PipeWire resample slightly, because the receiver's clock and PipeWire's differ. It also keeps the volume of the PipeWire device and of the headset the same (`volume.rs`): where the headset lets us, the headset turns its sound up and down, and PipeWire leaves the samples alone.
- **Controller identity** (session `identity`): after authentication the host asks each controller for its serial number (GIP EXTENDED `0x1e`, sub-command `0x04`, as Windows does, once the link to the controller is protected; repeated after a keep-alive interval without an answer, three requests in all; replies that were not asked for are ignored). The ID is `HMAC-SHA256(secret, "ruxone controller id v1\0" || serial)`, first 16 bytes as 32 hex digits, with a 32-byte per-install secret (`controller-id.key`, owner-only, never replaced silently). Without a serial or secret the ID is random and marked unstable. The serial is used only for this, is never stored, and is blanked out of the debug log and `ruxone-dev` output (every EXTENDED chunk, and an EXTENDED packet that does not parse, are blanked whole); the ID is not logged either. `ruxoned`, the service for the kernel modules, uses the same derivation and secret, so a controller keeps its ID when the driver changes.
- **Control surface** (session `control`): a `Control` given to the session receives a `Status` (pairing window, one entry per associated controller with a per-association key, GIP stage, announce, ID, battery status) whenever it changed, and hands over `Request`s (start/stop pairing, power off, rumble test, Guide LED). Both happen once per loop pass and never block. The session knows nothing of D-Bus.
- **ruxone-ipc** is `org.ruxone.Manager1` (spec [`dbus.md`](dbus.md)): transport-neutral snapshot and command types, the zbus server (one bus thread applies snapshots and emits the signals; methods check polkit and queue commands), client proxies for the apps, and the controller name store. It does not depend on USB or the session, so `ruxoned`, the service for the kernel modules, uses it too. `ruxoned` (`crates/kernel-manager`) tunes a kernel gamepad with `ruxone-controller` and offers it through `Mirror` in `ruxone-uinput`, a copy of an evdev node ([`dbus.md`](dbus.md#tuned-gamepads)).
- **ruxone-usd** is the daemon: receiver hotplug by polling sysfs, one thread per receiver (named by USB port, its own logind inhibitor; a shared channel registry keeps them on different channels), session restart when Linux boottime advances during suspend, firmware lookup, signals, status lines without addresses, an optional private debug log, and the D-Bus service (receiver state outside a session, the session's `Control`).

Parsing is bounded everywhere: every length comes from a checked header, oversized input is rejected, not truncated.

## Crates

| Crate | Purpose |
| --- | --- |
| `ruxone-transport-usb` | libusb claim of interface 0, checked control/bulk transfers, cleanup on drop. Fails if a kernel driver owns the interface; never detaches one. |
| `ruxone-firmware` | Validates the MT76 firmware container and plans bounded DMA chunks. No I/O. |
| `ruxone-mt76` | Firmware staging and start, warm reset, numbered MCU commands (`mcu`), radio init, channels and beacon (`radio`), pairing/association/keys (`client`). |
| `ruxone-radio` | Decodes receiver records (802.11 frames, events) and tracks client slots with generation tokens. |
| `ruxone-auth` | GIP controller authentication (auth2: ECDH P-256, SHA-256 transcript, HMAC-SHA256 PRF), no I/O. Known-answer and simulated-controller tests; works on an Xbox One and a Series S. |
| `ruxone-protocol` | Bounded GIP packet parsing, coalesced packets, per-client chunk send/reassembly. |
| `ruxone-controller` | Turns GIP input reports and the Guide key into changed Linux input events; device capabilities as xone; plays Linux rumble effects (memoryless, as the kernel helper xone uses) into GIP rumble levels. Used on hardware with an Xbox One and a Series S. |
| `ruxone-uinput` | The Linux uinput gamepad (force feedback answered on a thread of its own), the Chatpad's keyboard (uhid) and an evdev viewer. |
| `ruxone-session` | The runtime: receiver session with confirmed MCU commands, firmware load (cold, or warm reset to ROM), xone's event handlers, one GIP client and one gamepad per controller, rumble, stable controller IDs from the serial number, event loop and cleanup. Shared by the daemon and `ruxone-dev`; tested with a fake receiver and fake gamepads. |
| `ruxone-usd` | The daemon (binary). See [The daemon](#the-daemon-ruxone-usd). |
| `ruxone-ipc` | The D-Bus interface `org.ruxone.Manager1`: types, server, client proxies, kept settings. |
| `ruxoned` | Experimental: serves the same interface for the kernel modules ruxone and ruxone-c (`crates/kernel-manager`). |
| `ruxone-pads` | Experimental: serves the same interface under a bus name of its own for controllers of the kernel's driver xpad (`crates/pads`, [details](dbus.md#ruxone-pads)). |
| `ruxone-sysfs` | What `ruxoned` and `ruxone-pads` read from sysfs and hear from udev. |
| `ruxone-fixtures` | Test only: the protocol fixtures shared with the kernel modules. |
| `ruxone-us-audio` | Shows headsets as PipeWire devices (binary, one per user session). |

## The daemon: `ruxone-usd`

```sh
cargo build --release -p ruxone-usd
sudo target/release/ruxone-usd --bus none --state-dir /var/lib/ruxone-us-dev
```

**Start.** It waits for a [receiver](../README.md#supported-hardware) and starts its firmware from `/usr/lib/firmware/xone_dongle_PID.bin` (`PID` is the receiver's product ID, the SHA-256 is pinned, see [Firmware](install.md#firmware)). Then it brings the radio up on a quiet channel. A start by hand needs access to the receiver and `/dev/uinput`.

**Controllers.** Each connected one gets a gamepad ("Microsoft Xbox Controller") with rumble. The receiver's button opens a pairing window of 60 s, then press the controller's pair button. `--pair SECONDS` opens a window at the start.

**Several receivers** run side by side, each on its own thread; their status lines start with `receiver0:`, `receiver1:` and so on. When one cannot run because another driver has it, access is missing or its firmware is missing, the others go on. With a bus the daemon checks that one again every 5 s, without a bus only after a replug. After any other error it retries by itself, with growing pauses. The daemon exits with its error only when no other receiver runs.

**No answers:** a command that fails is reported and the session goes on. When six commands in a row (about 5 s) get no answer at all, the receiver's firmware hangs: the daemon ends the session and starts the receiver again, and the controllers connect again.

**No beacons:** after the radio is on, the daemon waits up to two seconds for the receiver's beacon counter to move; normally that takes a tenth of a second. If a `045e:02fe` counts none, the daemon resets its USB port, once until it is unplugged, the PC slept, a shutdown was called off or the daemon is started again, and starts over. If that does not help, the receiver is used all the same, because a counter that never moves does not prove a silent radio: the state is `ready`, and until a controller connects `StateDetail` asks to unplug the receiver and plug it in again. A receiver was seen in this state once: it answered every command, loading the firmware again did not help, and unplugging it did. That a port reset helps is known only for a radio that stopped after its wake function was switched off again. The other models get a line in the log and are used, as their counter was never read on hardware.

**Stop.** `SIGINT` and `SIGTERM` release the controllers and stop the radio. When a receiver is unplugged, its controllers go and the daemon waits for receivers again (`--once`: exit when the last one is gone).

**Log.** Status lines go to stderr and hold no MAC address, serial or controller ID. `--debug-log` writes a raw register and frame log. Keep that private: it holds addresses, only controller serials are blanked out.

**Controller IDs.** After authentication the daemon asks each controller for its serial number and derives a stable ID from it, with a secret of this installation (`controller-id.key` in `--state-dir`, by default `$STATE_DIRECTORY` or `/var/lib/ruxone-us`, created at the first start and readable by its owner only). Without a serial or a usable secret the ID is valid for one connection only.

**Channel.** At startup the daemon measures the load on 12 channels without radar detection (non-DFS). It prefers channel 165 at up to 10 % busy and otherwise takes the quietest 5 GHz channel. If all of those are above 10 %, it can take a quieter 2.4 GHz channel. `--prefer N` changes the preferred channel, `--channel N` pins one. The log has the load every five seconds.

**Channel moves.** Without `--channel` the daemon advertises measured alternatives. While controllers are connected and pairing is off, it asks one controller at a time to survey another channel and refreshes the beacon when the list changes. After three samples at 35 % busy or more it can move to an advertised 5 GHz channel with a quiet load sample and a recent survey that found no network there. If no controller can be told, it stays. Once one was told, it goes to the new channel whatever fails in between, because the controller will be there; a failed step is tried again every second. A controller that does not follow is left to the receiver, which reports it lost, and joins again like after any loss. The others stay connected, and the next move waits 10 minutes instead of 30 s. Two receivers never move to the same channel: one takes its new channel before it tells its controllers, and none moves while another receiver starts. [Channel policy](hardware-results.md#channel-policy) has the rules and what was tried.

**Control interface (D-Bus).** The daemon serves [`org.ruxone.Manager1`](dbus.md) on the system bus: the receivers' state, the pairing window and one object per controller, with methods to pair, rename, tune, test and switch off.

- The installed bus policy lets only the `ruxone-us` account and root own the name. Exactly one service may have it; a second one exits with code 4.
- With a bus connection, missing firmware or a receiver that the Wi-Fi driver has is reported on the bus and waited out. When kernel drivers for Xbox controllers have every receiver, the daemon exits with code 3.
- Without a bus (`--bus none`, or none could be reached) it exits with code 1 for missing firmware and 3 when any kernel driver has the receiver.
- `--bus session` is for development and does not ask polkit.
- If an update of the bus objects fails partway, the next one repairs the controller objects and properties.

**Start of the receiver.** While the firmware starts, a register is read every 10 ms: xone saw a receiver that had kept its power over a warm reboot drop off the bus at the first access after a pause, with USB 2 link power management on. If the receiver is gone meanwhile, the daemon looks for it for up to 10 s, because it may come back after the start. In the first second after the radio start, association requests get no answer: a controller that is answered right after the first beacon can stay silent and join again only 7 to 8 s later, also seen with xone. Pair requests are answered at once.

**Controllers that fail authentication.** The handshake is tried three times: again after an error or when it has not moved between two keep-alives, or for 3 s if the device sends none (sticks, wheels and guitars too). A gamepad that still fails gets its input device all the same, so input, rumble and Guide light work for as long as it stays connected. This is meant for third-party controllers and for ones that know only version 1 of the handshake (RSA), which is not implemented; none was tried. Microsoft's own do not stay, with any of the three drivers: an Xbox One and a Series S whose handshake was made to fail did not stay: each left about 9 s after it connected and came back by itself, over and over ([Compatibility](compatibility.md)). Its link is not encrypted, so somebody nearby could send button presses over it; xone accepts that for every controller. That is why it starts only after the last attempt, only for controllers that name themselves a gamepad, and never on a link that was encrypted before. Such a gamepad gets no stable ID, and no Chatpad or headset works on it. **A headset that pairs with the receiver itself** may play in the same way, once the last exchange is over, but without its microphone, which would put the room on the air for anybody to hear: it gets a volume message with the microphone muted at level 0, again (up to three times in a row) if it reports the microphone as on, its samples are dropped, and `InputChannels` is 0, so `ruxone-us-audio` makes no source. Four products that xone lists as playing nothing without authentication stay off (`SILENT_WITHOUT_AUTH`). No automatic channel move starts while one is connected, as with an instrument that does not authenticate, because a move is checked over encrypted links. If the last exchange still ends well before it has stood still for 3 s, the controller becomes an ordinary one. `ruxone-usd --test-auth-fail` lets every handshake fail, for tests. **Frames in the clear** count only until the link is encrypted: after that every one is dropped, also in the controller's own name, so nobody nearby can press a button, report another serial number or restart it. xone takes them. All data frames of encrypted links in USB captures were protected. A controller without a link key cannot ask for encryption.

**Repeated announcements.** Once a controller is authenticated, or in use without authentication, another announcement of it is ignored, as in xone and the kernel drivers: the receiver keeps the link key, so a new handshake would run under the old one. A controller that really restarts associates again and starts anew. Before that point an announcement starts the handshake over, but not within 100 ms of the last identify request, also for an accessory with the same product: by xone's account a second request makes the LucidSound LS35X start its reply over and then disconnect. If the receiver does not take the link key, the attempt counts as failed and is made again.

**When a message does not get through.** The rules are those of the kernel modules:

- If a part (chunk) of a long message is missing, only what came before the gap is acknowledged, once, and the controller sends the rest again. A message of which nothing arrives for 100 ms gets its last acknowledgement again, up to five times, because a controller waits for it forever (not while the controllers change the channel). The empty chunk at the end counts by what was received, not by its own offset. A new first chunk replaces an unfinished message. All of this is as in xone.
- One failed message leaves out the others of the same step and the link key, but nothing on the PC's side: the input device is still made, and input still arrives.
- A controller that is switched off is told up to three times, 100 ms apart. From the request on, its frames are ignored, what was held on it is let go, its Chatpad keyboard and headset sound are gone, and it is sent nothing else. One that could not be told, or is still there after 3 s, is removed.
- The Guide light an app wants is kept until the controller is ready. A failed message is repeated twice, and only the latest wish counts.
- A controller that leaves while its motors run is told to stop them.
- A controller the receiver fails to remove is gone for apps and games at once; the removal is tried again every second, and so is the receiver's own light.
- A pairing window that cannot be opened completely is closed again. One that cannot be closed is tried again every second.

**Headsets that never get ready.** A receiver carries four headsets, two of them in stereo. One that does not agree on a sound format, or whose link is not encrypted, within 30 s gives its place back, and the journal says why. One plugged into a controller tries again when it announces itself again, one of its own when it connects again.

**Silent controllers.** A controller that sent no GIP message within 30 s after it associated is removed as if the receiver had reported its loss: it would keep its slot and the light on, and no channel move starts while a controller has no protected link. One that has sent anything stays, whatever became of its authentication, since instruments do not authenticate. The slot of such a controller, of one that did not leave after its power-off message, of one that associated again, and of a failed association is not used again for 1 s if another is free, because the receiver may still report the old controller's loss. Frames whose sender (address 2) is not the controller that has the slot are ignored.

If startup register reads still report USB overflow after reopening the receiver, the daemon attempts one USB port reset per firmware startup attempt. It then reads the receiver again before choosing the firmware load path.

## Who could attack what

| Who | What they reach | What stops them | What is left |
| --- | --- | --- | --- |
| Somebody in radio range | Every byte a receiver delivers: association, GIP messages, chunks, identify data, input and sound | Length-checked parsers, fixed limits, tests with random and damaged input | See below |
| A program of a logged-in user | [D-Bus methods](dbus.md), a headset's sound socket, the gamepads | polkit for every method that changes something; the service asks again while a sound socket is open | The person at the screen may do nearly everything without a password, as with other input devices |
| A program of another user or a remote login | The same bus | polkit wants an administrator's password for changes and refuses headset sound | Every local user can read what D-Bus shows: names, IDs, states, battery levels and settings of controllers |
| Somebody on the network | The firmware download only | HTTPS, a fixed address, a pinned SHA-256; it runs under an account that exists only for the download | The download can fail |
| Somebody who took over `ruxone-usd`, `ruxoned` or `ruxone-pads` | Receivers, virtual input devices, the settings in `/var/lib/ruxone-us` | A service account without root rights, no network, a read-only system, no new privileges, only the system calls that services usually need | Whoever can create a keyboard can type as the logged-in user, so this is as good as that user |

**What somebody in radio range can still do.** The handshake makes a key for the link; it does not prove who has the other end. Controllers present a certificate, but the driver does not check it, as xone does not, and there is no list of allowed controllers. So with radio equipment and knowledge of the protocol, somebody nearby can:

- connect a device of their own, also without a pairing window, and press gamepad buttons or move sticks. That matters if a program turns the gamepad into mouse and keyboard, as Steam does on the desktop;
- offer a headset. It shows up as an output and an input device. It gets the PC's sound, or is heard as its microphone, only if it is chosen or the PC has no other;
- pretend to be a connected controller that restarted, which drops the real one, fill all 16 slots, or disturb the radio. The driver is made to recover when they stop (not tried with real attacks);
- type, but only if they know the serial number of a controller that [a Chatpad was switched on for](usage.md#chatpad) and use it. Every PC or console such a controller connected to can know that number. That is why Chatpads are off by default, for each controller.

They cannot read or change what a controller and the receiver send each other over an encrypted link, unless they were between the two when it connected. Not known: whether the receiver drops a recorded packet that somebody sends again. None of the project's three drivers checks for that, so an old button press or, with a Chatpad switched on, old keystrokes might be repeated.

## Goals

The end goal is a driver anyone can install with an easy setup (distribution packages, firmware download handled for the user), supporting every Microsoft receiver firmware that xone supports and all Xbox controllers. ruxone-us is also the reference and research platform for the receiver, its firmware and the GIP protocol.

- **v0.1.0, reached:** one `045e:02fe` slim receiver; one Xbox One and one Xbox Series S controller connected at the same time; pairing, basic input, reconnect and independent rumble. Every behaviour needs a hardware result, not an assumption from xone.
- **v0.2.0, the first one to install:** a daemon, pairing from the receiver button, udev rule, systemd service, firmware download, coexistence with `mt76x2u`, and a test on a PC without a VM are done. Published distribution packages (AUR first) are still missing.
- **v1.0.0:** official receivers `045e:02e6`, `02fe`, `02f9`, `091e` with their firmware; all Xbox controllers (Xbox One models, Series X|S, Elite, Elite Series 2, Adaptive and others); battery, guide LED, suspend/resume and controller-initiated wake; headsets, Chatpad and Rock Band 4 instruments. Most of this is written; [Compatibility](compatibility.md) says what was tried on hardware.
- **Status and settings apps:** [ruxone-apps](https://github.com/ruxone-dev/ruxone-apps) work with the daemon: command line, terminal app, desktop app and notifications.

## Left out on purpose

- The battery in the desktop's own panels. UPower lists kernel power-supply devices, and a userspace driver creates none. The apps get the level over D-Bus. [Battery, power and light](usage.md#battery-power-and-light) has more.
