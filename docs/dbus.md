# D-Bus interface `org.ruxone.Manager1`

The one control interface for status and settings apps (`ruxonectl`, TUI, GUI, `ruxone-notify`). Version 1.19. The userspace driver `ruxone-usd` and the experimental kernel service `ruxoned` implement this interface. A third service, [`ruxone-pads`](#ruxone-pads), offers the same interfaces under a bus name of its own, for controllers that another driver runs. Apps speak only this interface.

Machine-readable form: [`dbus/org.ruxone.Manager1.xml`](dbus/org.ruxone.Manager1.xml). The `ruxone-ipc` crate implements it (`crates/ipc`), and a unit test checks that the XML matches the served introspection.

## Service and objects

- Bus: the **system bus**. Well-known name **`org.ruxone.Manager1`**. Exactly one service may own it. A second service does not queue: `ruxone-usd` exits with code 4 and a clear message, `ruxoned` waits until the name is free. With a kernel driver and ruxone-us both installed, see [One driver at a time](#one-driver-at-a-time).
- Objects:

| Path | Interfaces |
| --- | --- |
| `/org/ruxone/Manager1` | `org.ruxone.Manager1`, `org.freedesktop.DBus.ObjectManager` |
| `/org/ruxone/Manager1/receiver<N>` | `org.ruxone.Manager1.Receiver` |
| `/org/ruxone/Manager1/controller<N>` | `org.ruxone.Manager1.Controller` |
| `/org/ruxone/Manager1/headset<N>` | `org.ruxone.Manager1.Headset` |

- One object per receiver. `receiver0` always exists, also while no receiver is plugged in (`absent`). Since minor version 7 a service may drive several receivers: each further one gets its own object while it is plugged in, in any state, and the object goes when it is removed. `ruxone-usd` names a receiver by the USB port it is in: on a port it was in before it gets that number again if it is free, else the lowest free one. So `receiver0` may stay `absent` while `receiver1` runs. Apps list `Receivers`, show the receivers that are not `absent`, and address each by its object.
- One object per controller connection. `<N>` is a decimal number unique for the life of the service and never reused. A controller that leaves and comes back gets a new object. Its stable `Id` tells apps it is the same controller.
- Since minor version 5, one object per headset that is ready for sound, numbered in the same way. It goes when the headset is unplugged or its controller leaves.
- Apps find objects with `GetManagedObjects` and follow `InterfacesAdded` / `InterfacesRemoved` on `/org/ruxone/Manager1`.
- Every property change is signalled with `org.freedesktop.DBus.Properties.PropertiesChanged`, which carries the new value.

## Versioning

- The interface names carry the **major** version (`Manager1`). An incompatible change gets new names (`org.ruxone.Manager2`). A client that does not know a service's major version refuses to run (exit code 8). It never guesses.
- `org.ruxone.Manager1.Version` is the **minor** version. Additions (new properties, methods, signals, state strings) raise it. Clients ignore what they do not know. A state string a client does not know is shown as "unknown".

## `org.ruxone.Manager1` on `/org/ruxone/Manager1`

| Property | Type | Meaning |
| --- | --- | --- |
| `Version` | `u` | Minor version, `19` for this document. |
| `Backend` | `s` | `ruxone-us` (userspace daemon) or the active kernel class `ruxone` or `ruxone_c` (through `ruxoned`), or `ruxone-pads`. |
| `BackendVersion` | `s` | Version of the serving program, e.g. `0.1.0`. |
| `SupportedProducts` | `aq` | USB product IDs (vendor `045e`) of the receivers this driver drives. From the driver, never hard-coded in apps. `ruxone-us`: `[0x02fe, 0x02e6, 0x02f9, 0x091e]`. |
| `Receivers` | `ao` | Receiver objects, in number order. Changes are signalled since minor version 7 (before it was constant with only `receiver0`). A path is listed only once its object is exported, and leaves the list just before the object is removed. |
| `Controllers` | `ao` | Since minor version 19. The controllers without a receiver, in number order: those of [`ruxone-pads`](#ruxone-pads). Changes are signalled, and a path is listed only while its object is exported. Empty from `ruxone-usd` and `ruxoned`, whose receivers list theirs. |
| `Features` | `as` | Since minor version 10. What this service offers with the driver it serves, see [Features](#features). Constant while the service has the bus name. |
| `ControllerWake` | `s` | Since minor version 3. Whether the Guide button of a controller may wake the PC: `on` (default), `off`, or `unsupported` by this driver. Whether the PC then wakes also depends on the host. |
| `IdlePowerOff` | `u` | Since minor version 13. After how many minutes without use a controller is switched off; `0`: never. 15 by default. Also `0` when the driver cannot do it: see `Features`. [What counts as use](usage.md#idle-controllers) is the same in every driver. With a kernel module it is the time the module uses, also after someone changed its parameter; if the module does not take a chosen time yet, it goes back to that and `ruxoned` keeps trying. |

| Method | Effect | polkit action |
| --- | --- | --- |
| `SetControllerWake(b enabled)` | Since minor version 3. Change `ControllerWake`. The service stores it (`ruxone-usd`: `controller-wake` in its state directory), and it applies from the next sleep. Works without a receiver. Fails with `NotSupported` when the driver cannot do it or the choice was made on its command line, and with `Failed` when it cannot be stored. | `org.ruxone.wake` |
| `SetIdlePowerOff(u minutes)` | Since minor version 13. Change `IdlePowerOff`: 0 (never) to 1440 (a day), else `InvalidArgs`. One time for all controllers. It applies at once (with a kernel module within a second or so) and, when the time changes, every controller's time starts again. The service stores it as `idle-power-off` in its state directory. Works without a receiver. `NotSupported` and `Failed` as for `SetControllerWake`. | `org.ruxone.tune` |

### Features

Drivers differ in what they support, and a kernel driver may be at an early stage. An app reads `Features` once per service start and hides or disables what is missing. It does not find out by calling a method and showing the error.

| Feature | What it stands for |
| --- | --- |
| `pairing` | `StartPairing`, `StopPairing`, `Pairing`, `PairingEndsAt`, `Paired` |
| `input` | `InputDevice` |
| `rumble` | `TestRumble`; the rumble of `Identify` |
| `rumble-strength` | The key `rumble` of `SetTuning` |
| `trigger-rumble` | `RumbleTriggers`, `TriggerRumble`; with `serial` also `SetTriggerRumble` |
| `battery` | `BatteryType`, `BatteryLevel`, `ChargingState` |
| `guide-led` | `SetGuideLed`; with `serial` the light is also kept. The blinking of `Identify` |
| `power-off` | `Disconnect` |
| `wake` | `SetControllerWake`. Without it, `ControllerWake` can still read `on` or `off`: the choice was made on the command line and can only be shown. |
| `serial` | A stable `Id` |
| `headset` | Headset sound: `Headset` objects from `ruxone-usd`, an ALSA card from a kernel driver |
| `idle-power-off` | Since minor version 13: `SetIdlePowerOff`. Without it, the driver cannot do it (`IdlePowerOff` is 0), or the time was chosen on the command line (`IdlePowerOff` shows it, also 0 for never) and cannot be changed. |
| `names` | `Rename` |
| `tuning` | `Tuning`, `SetTuning`, `ResetTuning` |
| `profiles` | `Profiles`, `ActiveProfile`, `AddProfile`, `RemoveProfile`, `RenameProfile`, `SelectProfile`; since minor version 19 `ProfileButton`, `SetProfileButton` |
| `button-map` | `ButtonMap`, `SetButtonMap`, `ResetButtonMap` |
| `preview` | `PreviewInput`, `InputPreview` |
| `firmware-install` | Since minor version 12: `InstallFirmware` |
| `chatpad` | Since minor version 16: `Chatpad`, `SetChatpad`. Only with `serial` |

- A listed feature can still fail for one controller or at one moment, for example `Rename` without a stable `Id`. The errors of each method stay as described below.
- What is missing is also reported in the older way: methods return `NotSupported`, switches read `unsupported`, `Tuning`, `Profiles` and `ButtonMap` are empty (or the defaults when only a stable `Id` is missing) and battery values are `unknown`.
- A service older than minor version 10 has no `Features`. An app then treats every feature as offered and relies on the older way; methods newer than the service fail with `UnknownMethod`. An empty list is different: that service offers nothing.
- Since minor version 17 each controller also has a list of its own, `Features` of [`org.ruxone.Manager1.Controller`](#orgruxonemanager1controller).
- Later versions may add words. Clients ignore those they do not know.
- Both services list `firmware-install` when they start on the system bus and find the socket of the [firmware installer](#installing-firmware), whatever the driver.
- `ruxone-usd` lists all others, without `wake` or `idle-power-off` when that was set on its command line. `ruxoned` lists what the module reports and this version can serve, plus its own: `names` with `serial`, and `preview` when it offers [tuned gamepads](#tuned-gamepads). With both, it lists `tuning`, `profiles` and `button-map`.

## `org.ruxone.Manager1.Receiver`

| Property | Type | Meaning |
| --- | --- | --- |
| `State` | `s` | See below. |
| `StateDetail` | `s` | Short English text for `error`, `no-firmware`, `busy` and `no-access`, without addresses or serials. With `ready` it can hold a warning, for example that the radio seems to send no beacons; that one goes when a controller connects. Else empty. |
| `VendorId`, `ProductId` | `q`, `q` | USB IDs of the receiver; `0` while absent. |
| `Channel` | `q` | Radio channel in use (e.g. `165`); `0` unless `ready`. Comes from the driver, which may change it (channel selection). |
| `Pairing` | `b` | Pairing window open. |
| `PairingEndsAt` | `t` | When the window closes, microseconds since the Unix epoch (wall clock); `0` when closed. Apps count down from it. |
| `FirmwareName` | `s` | File name of the receiver firmware in use (no directory), empty if none. |
| `FirmwareSha256` | `s` | Its SHA-256, 64 lower-case hex digits, empty if none. |
| `Controllers` | `ao` | Controller objects on this receiver. A path is listed only once its object is exported, and leaves the list just before the object is removed; a call can still fail with `Gone` or `UnknownObject` if the controller leaves after the read. |

`State`:

| Value | Meaning | `ruxone-usd` |
| --- | --- | --- |
| `absent` | No receiver on the bus (only `receiver0`; another receiver's object goes instead). | waits for one when run directly. The installed service stops when the last one is removed. |
| `starting` | Firmware load and radio start. With a kernel module also up to 3 seconds after a plug or a sleep, until the driver has the receiver and its files can be used. |  |
| `ready` | Radio on; controllers can connect and pair. |  |
| `busy` | Another driver has the receiver; `StateDetail` names it, for example `receiver bound to mt76x2u`. | waits until it is free, polling every 5 s; stops for `ruxone`, `ruxone_c` and `xone-dongle` when they have every receiver ([One driver at a time](#one-driver-at-a-time)) |
| `no-firmware` | The firmware file for the connected receiver is missing or not the expected image. | re-reads it every 5 s |
| `no-access` | The receiver cannot be opened (permissions). | retries every 5 s |
| `error` | Start failed; the driver retries. | retries with back-off |

Without a bus connection (`--bus none`, or none could be made), `ruxone-usd` keeps its earlier exit behaviour instead of `busy` and `no-firmware`. It exits with code 3 or 1. With a bus connection it stays up and reports the state, so apps can show "Receiver used by another driver" or "Firmware needed".

| Method | Effect | polkit action |
| --- | --- | --- |
| `StartPairing(u timeout)` | Open the pairing window for `timeout` seconds (`0` = 60 s default, at most 3600). If it is already open, restart it with the new timeout. | `org.ruxone.pair` |
| `StopPairing()` | Close the window (no-op when closed). | `org.ruxone.pair` |
| `InstallFirmware(b accept_terms)` | Since minor version 12. Download Microsoft's firmware for this receiver from Microsoft and install it, see [Installing firmware](#installing-firmware). `accept_terms` says that the person has read and accepted the [Microsoft Terms of Use](https://www.microsoft.com/en-us/legal/terms-of-use) for this download; `false` fails with `InvalidArgs`. Fails with `NotReady` unless `State` is `no-firmware`, with `NotSupported` without the installer and with `Failed` and a reason when nothing was installed. | `org.ruxone.firmware` |

| Signal | Meaning |
| --- | --- |
| `Paired(o controller)` | Derived: a controller that associated within 10 s after the driver answered its pair request **inside an open pairing window**, sent the first time it is `connected`. A repeated association (the controller missed the response) still counts. The receiver button and `StartPairing` both lead to it. A controller that was paired before and only reconnects does not send it. The window closes when the pair request is answered, so a pairing is derived this way rather than observed. |

`InstallFirmware` returns when the file is in place, which can take minutes: call it without a short timeout. The driver finds the file by itself within 5 s and `State` changes. The other methods return once the request is queued for the driver. The driver acts on it within one loop pass (normally under 50 ms). The result appears as property changes. They fail with `org.ruxone.Manager1.Error.NotReady` unless `State` is `ready`.

## `org.ruxone.Manager1.Controller`

| Property | Type | Meaning |
| --- | --- | --- |
| `Receiver` | `o` | Its receiver. `/` for a controller that has none. |
| `Connection` | `s` | Since minor version 17. How it is connected: `receiver`, `cable` or `bluetooth`. Always `receiver` for `ruxone-usd` and `ruxoned`, which is also what to assume without the property. |
| `Driver` | `s` | Since minor version 17. The driver that runs it: `ruxone-us`, `ruxone` or `ruxone_c`, the same as `Backend`. From `ruxone-pads`: `xpad`; `xone` and `xpadneo` are reserved. |
| `Features` | `as` | Since minor version 17. What this controller offers, in the words of [Features](#features). `ruxone-usd` and `ruxoned` list the same for every controller: the service's list without `pairing`, `wake`, `idle-power-off` and `firmware-install`, which do not belong to a controller. `ruxone-pads` has a list for each. Without the property, use the service's list. |
| `State` | `s` | `connecting` (associated, identify and power-on in progress), `authenticating`, `connected` (authenticated, or in use without, see `Authenticated`; the input device exists unless `/dev/uinput` is unavailable; that of an arcade stick or wheel follows once it has answered), `failed` (authentication given up; the controller has to reconnect). Apps show unknown values as "unknown". |
| `Authenticated` | `b` | Since minor version 14. The controller passed authentication and has a link key; its link is encrypted from its next message on. `false` before `connected`. Also `false` on a `connected` gamepad or wireless headset whose authentication failed three times, and on an instrument that needs none: they are used all the same, but somebody nearby could send input in their name or listen in on the headset, their `Id` is not stable, and a Chatpad or headset on them does not work. It says nothing about who the controller is: see [Security](architecture.md#who-could-attack-what). It can still become `true`. Without the property, take a `connected` controller as authenticated. |
| `VendorId`, `ProductId` | `q`, `q` | From the controller's announce; `0` until it was seen. |
| `Model` | `s` | English model name from the driver's table (for example `Xbox Elite Series 2 controller` for `0b00`), `Xbox controller` for unknown products, empty before the announce. |
| `FirmwareVersion` | `s` | `major.minor` from the announce (e.g. `5.23`), empty before it. |
| `FirmwareVersionFull` | `s` | Since minor version 15. All four numbers of it, `major.minor.build.revision` (e.g. `5.23.6.0`). Empty before the announce, and with an older kernel module, which does not tell. |
| `HardwareVersion` | `s` | Since minor version 15. The controller's hardware version in the same form, empty in the same cases. |
| `Id` | `s` | Stable controller ID: 32 lower-case hex digits, HMAC of the controller's serial number with a per-install secret. Empty until known (about a second after authentication; at once, and not stable, for a controller in use without authentication, see `Authenticated`). The secret and the serial are never exported. |
| `IdStable` | `b` | `false` when no serial or no secret was available. The ID then lasts only for this connection, and the controller cannot be renamed. |
| `Name` | `s` | The user's name for this controller, empty if none. Kept per stable `Id` by the service (`ruxone-usd`: `controller-names` in its state directory). |
| `ConnectedSince` | `t` | When it associated, microseconds since the Unix epoch. |
| `Slot` | `y` | Receiver slot (WCID). **Advanced only**: slots swap between sessions, so apps never use them to identify a controller. |
| `InputDevice` | `s` | Since minor version 1. The event node of the controller's input device (e.g. `/dev/input/event21`), for the apps' input test; empty while there is none (before `connected`, or without `/dev/uinput`). Opening it needs read access to the node. |
| `BatteryType` | `s` | Since minor version 2. `none`, `standard`, `rechargeable`, or `unknown`. |
| `BatteryLevel` | `s` | Since minor version 2. `low`, `normal`, `high`, `full`, or `unknown`. Unknown before a valid report or when there is no battery. |
| `ChargingState` | `s` | Since minor version 2. `charging`, `discharging`, `not-charging` (no battery), `error`, or `unknown`. |
| `TriggerRumble` | `s` | Since minor version 6. Whether a game's rumble also plays on the triggers of this controller: `on`, `off` (default), or `unsupported` by this driver. `off` while there is no stable `Id`. |
| `Chatpad` | `s` | Since minor version 16. Whether a Chatpad (keyboard) plugged into this controller may type: `on`, `off` (default), or `unsupported` by this driver. `off` while there is no stable `Id`. It does not tell whether one is plugged in. |
| `Tuning` | `a{sv}` | Since minor version 8. This controller's settings, every key below with its current value, plus `guide-mode` and `guide-brightness` (`y`) when a Guide light is kept. Since minor version 9 the tuning keys are those of the active profile. The defaults while there is no stable `Id`; empty when the driver keeps no tuning. |
| `ButtonMap` | `a{ss}` | Since minor version 9. The buttons of the active profile that do not send their own key: button name to button name or `off` (see [Profiles and button map](#profiles-and-button-map)). Empty when every button sends its own key, while there is no stable `Id`, and when the driver keeps no tuning. |
| `Profiles` | `as` | Since minor version 9. The profile names of this controller, `Default` first. `["Default"]` while there is no stable `Id`; empty when the driver keeps no tuning. |
| `ActiveProfile` | `s` | Since minor version 9. The name of the profile in use. Empty when the driver keeps no tuning. |
| `ProfileButton` | `s` | Since minor version 19. The button that selects the next profile while Guide is held (see [Changing the profile from the controller](#changing-the-profile-from-the-controller)), a name of the [button map](#profiles-and-button-map), or `off` (default). It belongs to the controller, not to a profile. `off` while there is no stable `Id`; empty when the driver keeps no tuning. |

| Method | Effect | polkit action |
| --- | --- | --- |
| `Disconnect()` | Power the controller off (GIP power mode off, xone `GIP_PWR_OFF`). If it has not left after 3 s, the receiver drops it. | `org.ruxone.disconnect` |
| `Rename(s name)` | Set or clear (`""`) the name: at most 64 characters, no control characters, no leading or trailing spaces. Fails with `NotReady` while `Id` is empty (it follows about a second after authentication) and with `NotSupported` when `IdStable` is false. | `org.ruxone.rename` |
| `TestRumble()` | Both main motors at half strength for 0.6 s, then stop. It overrides a game's running rumble until the game updates its effect. Fails with `NotReady` unless `connected`. | `org.ruxone.test` |
| `Identify()` | Since minor version 11. Show which controller this is: rumble like `TestRumble`, and blink the Guide light slowly at full brightness for 3 s. Then the service sets the light from before again, or one set meanwhile stays. The kept light and `Tuning` do not change, so a caller that exits or a controller that leaves in between leaves nothing behind. A new call starts the 3 s again. A light set past the service, in a kernel driver's own files, is not known to it, and `ruxoned` stopped within the 3 s cannot end the blinking: the controller then blinks until its light is set or it reconnects. With only one of the features `rumble` and `guide-led` it does that part; with neither it fails with `NotSupported`. Fails with `NotReady` unless `connected`. | `org.ruxone.test` |
| `RumbleTriggers(y left, y right, u milliseconds)` | Since minor version 4. Runs the two trigger motors at these levels (0 to 100) for 1 to 5000 ms, then stops them. A new call replaces the last one. Levels 0 and 0 stop at once. A game's body rumble goes on. While it runs, `TriggerRumble` has no effect. Fails with `NotReady` unless `connected`. | `org.ruxone.test` |
| `SetTriggerRumble(b enabled)` | Since minor version 6. Change `TriggerRumble`, also while the controller rumbles. The service stores it per stable `Id` (`ruxone-usd`: `controller-trigger-rumble` in its state directory). Fails with `NotReady` while `Id` is empty, with `NotSupported` when `IdStable` is false or the driver cannot do it, and with `Failed` when it cannot be stored. | `org.ruxone.tune` |
| `SetChatpad(b enabled)` | Since minor version 16. Change `Chatpad` for this controller. An app must tell the person [the risk](usage.md#chatpad) before it switches one on. Off removes the keyboard and releases its keys at once. The service stores it per stable `Id` (`controller-chatpad` in its state directory). Fails like `SetTriggerRumble`, so a controller without a serial number never gets a keyboard. | On: `org.ruxone.chatpad`, off: `org.ruxone.tune` |
| `SetGuideLed(y mode, y brightness)` | Since minor version 2. Queues a Guide LED command for the current connection. Modes are 0 off, 1 solid, 2 fast blink, 3 slow blink, 4 charging blink and 13 ramp to level. Brightness is an intensity from 0 to 47. The command needs a connected controller with a protected link. The controller sends no acknowledgement for this packet. Since minor version 8 the service also keeps the light per stable `Id` (in `Tuning`) and sets it again when the controller reconnects, also after resume. Without a stable `Id` it lasts for this connection. Fails with `Failed` when the light was set but could not be stored. | `org.ruxone.tune` |
| `SetTuning(a{sv} settings)` | Since minor version 8. Change the named settings; the others stay. Keys and types are in the table below. The driver uses them at once, also on a stick or trigger held still. The service stores them per stable `Id` (`ruxone-usd`: `controller-tuning` in its state directory). Fails with `InvalidArgs` for an unknown key, a wrong type, a value out of range, an inner deadzone not below its outer edge or a trigger start not below its end, and for the Guide light keys (use `SetGuideLed`). Fails like `SetTriggerRumble` without a stable `Id` or storage. | `org.ruxone.tune` |
| `ResetTuning()` | Since minor version 8. Every setting back to its default, the Guide light too: a kept light is replaced by the controller's own (solid, 20) at once if it is connected. Fails like `SetTuning`. Since minor version 9 it resets the tuning of the active profile and keeps its button map. | `org.ruxone.tune` |
| `SetButtonMap(a{ss} map)` | Since minor version 9. Change the named buttons of the active profile: each key a button, each value the button whose key it sends, or `off`. The others stay; a button mapped to itself is back to normal. It applies at once: a key whose button moved is released. Fails with `InvalidArgs` for an unknown name, and like `SetTuning` without a stable `Id` or storage. | `org.ruxone.tune` |
| `ResetButtonMap()` | Since minor version 9. Every button of the active profile sends its own key again. Fails like `SetButtonMap`. | `org.ruxone.tune` |
| `AddProfile(s name)` | Since minor version 9. Add a profile that leaves input unchanged; the active one stays. Names follow the rules of `Rename`, must not be empty and must differ from the other profiles of this controller. At most 8 profiles, `Default` included. Fails with `InvalidArgs` otherwise, and like `SetButtonMap`. | `org.ruxone.tune` |
| `RemoveProfile(s name)` | Since minor version 9. Remove a profile. `Default` cannot be removed. When the removed one was active, `Default` becomes active. Fails with `InvalidArgs` for an unknown name, and like `SetButtonMap`. | `org.ruxone.tune` |
| `RenameProfile(s name, s new_name)` | Since minor version 9. Rename a profile other than `Default`, with the rules of `AddProfile`. | `org.ruxone.tune` |
| `SelectProfile(s name)` | Since minor version 9. Make a profile active. Its tuning and button map apply at once, also while a game runs: keys whose button moved are released, so none stays stuck. The choice is kept across reconnect, daemon restart and resume. Fails like `RemoveProfile`. | `org.ruxone.tune` |
| `SetProfileButton(s button)` | Since minor version 19. Change `ProfileButton`: a button name other than `guide`, or `off`. Fails with `InvalidArgs` for another name, and like `SetButtonMap`. | `org.ruxone.tune` |
| `PreviewInput(u seconds)` | Since minor version 8. Send `InputPreview` to the caller for `seconds` (1 to 10), so a settings app can draw the untuned sticks. Call it again before the time runs out to go on; `0` stops at once. Fails with `NotReady` unless `connected`, and with `NotSupported` when the driver keeps no tuning. | `org.ruxone.tune` |

| Signal | Meaning |
| --- | --- |
| `InputPreview(n left_x, n left_y, n right_x, n right_y, q left_trigger, q right_trigger)` | Since minor version 8. Sticks (-32768 to 32767, Y up negative as the input device reports it) and triggers (0 to 1023) before tuning. Sent **only to callers of `PreviewInput`** (unicast), at most 30 times a second and only when a value moved. Nobody else on the bus sees it. |

The preview belongs to the interface, not to `ruxone-usd`: `ruxoned` serves it from the kernel's own input node. Apps treat `NotSupported`, a refused authorization (they never let polkit ask for a preview), an unknown method and a service older than minor version 8 as "no preview" and fall back to the controller's `InputDevice`, which shows the input after tuning. The `ruxone-ipc` crate exports the driver's own shaping (`shaping`) so apps can draw where a previewed stick ends up.

### Tuning

Every key applies to a gamepad (`ruxone-usd`: not to an arcade stick, wheel or instrument). The defaults leave input and rumble exactly as they were. Percentages are whole numbers.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `left-inner`, `right-inner` | `y` | 0 | Inner deadzone of the stick, 0 to 50 % of full deflection: closer to the centre reads as centred. Radial, so the direction is kept. |
| `left-outer`, `right-outer` | `y` | 100 | Outer edge, 50 to 100 %: from here on reads as full deflection. |
| `left-curve`, `right-curve` | `s` | `linear` | Response curve after the deadzones: `linear`, `smooth` (finer near the centre, distance squared) or `aggressive` (quicker near the centre, square root). |
| `left-curve-strength`, `right-curve-strength` | `y` | 100 | Since minor version 18. How much of the curve applies, 0 to 100 %: 100 is the full curve, 0 a straight line, and values between lie in proportion between the two, up to full deflection. No effect with `linear`. A service that does not list the key in `Tuning` always uses the full curve. |
| `left-invert-y`, `right-invert-y` | `b` | false | Invert the stick's Y axis. |
| `swap-sticks` | `b` | false | Since minor version 19. Each stick moves the axes of the other one. The settings above stay with the stick under the thumb: `left-inner` is the deadzone of the left stick, which then moves the right axes. The stick clicks do not move with it; the [button map](#profiles-and-button-map) swaps `ls` and `rs`. `InputPreview` is not affected. |
| `left-trigger-start`, `right-trigger-start` | `y` | 0 | Trigger travel ignored at the start, 0 to 50 %. |
| `left-trigger-end`, `right-trigger-end` | `y` | 100 | Travel that already reads as fully pressed, 50 to 100 %. |
| `rumble` | `y` | 100 | Strength of a game's rumble, 0 to 100 % of what it asks for, on all four motors. A non-zero request stays non-zero above 0 %. A new strength applies from the game's next rumble change. `TestRumble` and `RumbleTriggers` are not scaled. |

There are no per-model defaults yet: every model starts from the table above. Settings belong to the physical controller (`Id`), not to its slot, so two controllers that swap slots after a resume each keep their own. A new connection's input waits up to 1.5 s after authentication for its `Id` and settings, so the first event is already tuned; the state at that moment is then sent at once, so a button held while connecting is not lost. If the `Id` comes later, input starts untuned and the settings apply when it arrives. Games that do their own deadzones (Steam Input, SDL) stack them on top of these.

### Profiles and button map

Since minor version 9, each controller with a stable `Id` has named profiles. A profile holds the tuning keys above and a button map. `Default` always exists; it starts with input unchanged and is what a controller uses until another profile is selected. The Guide light belongs to the controller, not to a profile.

The button map works on the keys the input device sends (`ruxone-usd`: gamepads only). Every button can send another button's key, or nothing (`off`); several buttons may send the same key, which is then held while any of them is. Button names:

| Name | Button | Key |
| --- | --- | --- |
| `a`, `b`, `x`, `y` | A, B, X, Y | `BTN_A`, `BTN_B`, `BTN_X`, `BTN_Y` |
| `lb`, `rb` | bumpers | `BTN_TL`, `BTN_TR` |
| `view`, `menu` | View, Menu | `BTN_SELECT`, `BTN_START` |
| `guide` | Guide | `BTN_MODE` |
| `ls`, `rs` | stick clicks | `BTN_THUMBL`, `BTN_THUMBR` |
| `share` | Share (Series X\|S) | `KEY_RECORD` |
| `p1`, `p2`, `p3`, `p4` | Elite paddles: upper right, lower right, upper left, lower left | `BTN_GRIPR`, `BTN_GRIPR2`, `BTN_GRIPL`, `BTN_GRIPL2` |
| `up`, `down`, `left`, `right` | D-pad | the hat axes `ABS_HAT0Y`, `ABS_HAT0X` |

The D-pad directions are remapped like buttons and still come out as the hat; a button mapped to `up` moves the hat. Sticks and triggers are not remapped. When a profile switch moves a held key, its release comes before the new press in the same report. The input device keeps the keys it had before remapping existed, so games that recognise the controller see no change in its layout. A button mapped to a key its controller does not have (`share` on an Xbox One, a paddle on a controller without paddles) sends its own key. An Elite Series 2 that uses one of its own stored profiles maps its paddles itself and does not report them (see the input notes); the driver's map then sees the buttons the controller sends.

### Changing the profile from the controller

Since minor version 19. With `ProfileButton` set and at least two profiles, holding Guide and pressing that button selects the next profile, after the last one the first. Pressing it again with Guide still held goes on to the one after. `ActiveProfile` changes as with `SelectProfile`, and both triggers rumble for a moment, where the driver can do that. No authorization is asked: whoever holds the controller may change its profile. Both buttons are meant as pressed, before the button map.

Games and Steam act on Guide themselves, so the service holds Guide back until it is clear what it is for:

- With the profile button, games see neither of the two.
- With any other button, or held for half a second, games get Guide from then on, before that button. Triggers and sticks do not count as buttons here: pulled or moved within that half second, they reach games before Guide does, so a combination such as Steam's screenshot with the right trigger can be missed. One miss on a cable, on 2027-01-01, with Guide held for longer, is not explained. The profile button still works, but games have seen Guide.
- Pressed and let go alone, games get it when it is let go, as a press of about 50 ms.
- With the profile button pressed up to 100 ms before Guide, as happens when both are pressed together, the profile changes and games do not see Guide. They have seen the profile button by then, and it is let go for them.
- With the profile button held for longer before Guide, games get both as usual.

With `off`, or with one profile only, Guide is not held back.

### Where settings are kept

Names, tuning with profiles and the Guide light, `TriggerRumble` and `Chatpad` are in one file each in the service's state directory, by stable `Id`. Since minor version 17 several services can share that directory without losing each other's changes:

- To change a setting, a service takes an exclusive `flock` on `settings.lock` in the same directory, reads the file again, changes the one entry and replaces the file. `settings.lock` stays empty and is never replaced or removed. If another process keeps the lock for 3 s, the method fails with `Failed` and nothing changes. A service makes one change after the other, so each change that waits behind that one can take 3 s more, and it is still made if its caller gave up. Other calls are answered meanwhile. A change that no longer fits what the file has, such as a profile that is gone there, also fails with `Failed`.
- When a controller connects, the service reads the files again. Settings that another service changed apply from then on, and those of controllers that are connected already are signalled. Changes made while no controller connects are not seen before that, and a kept Guide light is set at the next connection. So if one controller is with two services at once, one of them can show older settings; a method changes what the file has, also the profile that is active there.
- `ControllerWake` and `IdlePowerOff` are one value each for the whole service. They are read when it starts, and the last change counts.

A service older than that must not run beside another one on the same directory: it writes its files from memory. `ruxone-usd` and `ruxoned` never run at the same time; `ruxone-pads` runs beside either of them, so its packages refuse older ones.

A service ignores all settings of a controller that has a key it does not know, and drops them with its next change. So after going back to a service older than minor version 18, the tuning, profiles and Guide light of a controller with a curve strength other than 100 % are gone, and with one older than 19 those of a controller with swapped sticks or a profile button. Set them back to the default first, the tuning in every profile, to keep the rest.

## `org.ruxone.Manager1.Headset`

Since minor version 5. A headset on a controller, or one paired directly to the receiver. The properties never change. `ruxone-us-audio` uses this interface to show headsets as PipeWire devices; other programs use those devices.

| Property | Type | Meaning |
| --- | --- | --- |
| `Controller` | `o` | The controller it is plugged into, or the headset's own connection. |
| `VendorId`, `ProductId` | `q`, `q` | From the headset's announce. |
| `OutputRate`, `OutputChannels` | `u`, `y` | What it plays: samples per second, 1 or 2 channels. |
| `InputRate`, `InputChannels` | `u`, `y` | What its microphone sends. A headset does not say whether it has one. Both are `0` when the microphone is off for good, because the headset's link is not encrypted (see [Wireless headsets without encryption](usage.md#wireless-headsets-without-encryption)). |

| Method | Effect | polkit action |
| --- | --- | --- |
| `Open() → h` | A socket for its sound. One program at a time: fails with `InUse` while another one has it open. | `org.ruxone.sound` |

The socket is a connected `SOCK_SEQPACKET` Unix socket. Samples are signed 16-bit little-endian, interleaved.

The first byte tells the message.

- **From the driver:** `0`, alone: send the next 8 ms of samples. `1`: microphone samples follow. `2`: the volume, below. Ignore other values.
- **To the driver:** `0`: samples follow, in whole frames, at most 8 ms. `1`: set the volume, below. Anything else closes the socket. Answer each `0` with one `0`. The driver keeps four and drops the oldest.
- **No answer** is heard as silence. After one second of that, the driver leaves the radio alone until samples come again.
- **The driver never waits** for the program. A message the program has no room for is lost.
- **Closed:** a read of 0 bytes. It happens when the headset leaves, the service stops, or the caller may no longer use it. The service asks polkit again every 2 s, so a user who switches away does not go on listening.

**Volume.** A headset that reports its volume sends it at its start and when it changes; one without such a report gets none of these messages.

- **`2` from the driver** has five more bytes: the number of your last `1` (0 before the first), flags, speaker level, balance, microphone level. Levels are 0 to 100. The balance goes from 0 (game only) to 100 (chat only); mixing the two is the program's job. Flag bit 0: microphone muted, bit 1: speakers muted. In the flags and each level, bit 7 says that the program may change it.
- **`1` to the driver** has five more bytes: a number of your choice, speakers muted (0 or 1), microphone muted, speaker level, microphone level. 255 leaves a value as it is. The driver leaves out what the headset does not let it change, sends it one change at a time, and joins those that come meanwhile. A `2` follows with the result. If the headset does not answer twice, that is its last known volume, with nothing left to change. Use a new number each time: a `2` with an older one is out of date.

While the receiver pairs, changes the channel or waits for its firmware, sound can drop out for a moment. Missed time is skipped, not made up for.

## Installing firmware

Microsoft's firmware belongs in `/usr/lib/firmware`, where all drivers look for it, and only root can write there. The apps have no root rights, and the driver services have neither those nor network access. So a small unit of its own does this one job:

1. The app links to the terms, lets the person accept them only after opening that page, and calls `InstallFirmware(true)` only after the person accepted them. No service, app or default does that for them.
2. The driver service asks polkit for `org.ruxone.firmware`, which wants an administrator's password unless the system's polkit rules say otherwise. A caller that runs as root is not asked.
3. It connects to `/run/ruxone-firmware.sock` (`ruxone-firmware.socket`) and sends the receiver's product ID, for example `02fe` and a line feed. Only the `ruxone-us` account and root can connect.
4. `ruxone-firmware@.service` runs `ruxone-us-firmware-helper` in two steps. The first downloads and unpacks as a temporary account that can write only to its own directory. The second has root's user ID but no capabilities, does not download, and may leave files only in `/usr/lib/firmware`. It copies the file, checks the copy against the hash pinned for that product ID and puts it in place. It never replaces a file that is there, but makes the right one readable if it was not.
5. The answer is one line, `ok` or `error` with a word (`download`, `mismatch`, `exists`, `write`, `setup`, `request`). Details are in `journalctl -u 'ruxone-firmware@*'`.

What a request can say is a product ID, never a URL, a path or a file. A driver service that was broken into could start this without asking polkit. All it would get is Microsoft's own firmware for a known receiver, in its usual place.

Both driver units start the socket. It needs no `systemctl enable`. If the installer is not there, the services do not list `firmware-install` and the apps show the command to run instead. The download uses the system's network settings, not a proxy set only for the person's session.

## Errors

`org.ruxone.Manager1.Error.NotReady` (receiver or controller not in a state that allows it), `.NotSupported`, `.InUse` (another program uses the headset), `.Gone` (the controller or headset left meanwhile), `.Failed` (the service could not do it, e.g. the name file could not be written). Bad arguments return `org.freedesktop.DBus.Error.InvalidArgs`. Authorization failures return `org.freedesktop.DBus.Error.AccessDenied` (or `.InteractiveAuthorizationRequired` when the caller did not allow interaction and polkit would have asked).

## Permissions

- **Bus policy** (`data/dbus/org.ruxone.Manager1.conf`, installed to `/usr/share/dbus-1/system.d/`): the `ruxone-us` service account of `ruxone-usd` and `ruxoned`, and root, may own the name. Everyone may call the service.
- **polkit** (`data/polkit/org.ruxone.policy`, installed to `/usr/share/polkit-1/actions/`). Reading properties is open to everyone and needs no polkit query. The service checks the action of every method with `CheckAuthorization` for the calling bus name. Callers running as root are allowed without a query. Interaction is allowed only if the call carries the `ALLOW_INTERACTIVE_AUTHORIZATION` flag.

| Action | Any | Inactive | Active |
| --- | --- | --- | --- |
| `org.ruxone.read` | yes | yes | yes |
| `org.ruxone.pair`, `org.ruxone.disconnect`, `org.ruxone.rename`, `org.ruxone.test`, `org.ruxone.tune` | auth_admin | auth_admin | yes |
| `org.ruxone.wake`, `org.ruxone.chatpad` | auth_admin | auth_admin | auth_admin_keep |
| `org.ruxone.sound` | no | no | yes |
| `org.ruxone.firmware` | auth_admin | auth_admin | auth_admin |

`read` documents that status is public. `firmware` is asked by `InstallFirmware`. `chatpad` is asked by `SetChatpad` only to switch one on: it lets a device type in every session and at the login screen, and [the radio does not prove who a controller is](usage.md#chatpad).

- On the **session bus** (`ruxone-usd --bus session`, development only) the service does not ask polkit. Anybody on that bus can then switch a Chatpad on, and that is stored in `--state-dir` like every setting: give it a directory of its own.

`ruxone-pads` has files of its own, `data/dbus/org.ruxone.Pads1.conf` and `data/polkit/org.ruxone.pads.policy`, with the actions `org.ruxone.pads.rename`, `org.ruxone.pads.test` and `org.ruxone.pads.tune`. They stand for the same methods and have the same defaults as the ones above.

## Exit codes

Shared by the daemons and all apps:

| Code | Meaning |
| --- | --- |
| 0 | Success (daemon: stopped by a signal) |
| 1 | Error |
| 2 | Usage |
| 3 | `ruxone-usd`: a kernel driver for Xbox controllers (`ruxone`, `ruxone_c`, `xone-dongle`) has every receiver, or without a bus connection any kernel driver has it |
| 4 | Another service owns the bus name |
| 5 | No driver service on the bus (apps) |
| 6 | Not authorized (apps) |
| 7 | No such controller or receiver (apps) |
| 8 | The service speaks an unknown major version (apps) |

## One driver at a time

The driver bound to the receiver's interface 0 has it. No service here unbinds, unloads or blacklists another driver.

- **An installed kernel module wins.** The kernel loads and binds it when the receiver is plugged in. `ruxone-us.service` waits for udev to finish that (at most 10 s) before it starts the daemon. If udev takes longer, `ruxone-usd` may get the receiver first and keeps it until the next replug.
- **`ruxone-usd` steps back** when `ruxone`, `ruxone_c` or `xone-dongle` (xone and xonedo) has every receiver, at start and while it runs. It logs which one and stops with code 3, which the unit does not count as a failure. It does not take the bus name first.
- **`mt76x2u`** is a Wi-Fi driver without a service of its own. `ruxone-usd` stays, shows `busy` and names it. While `ruxone` or `ruxone_c` is loaded, `ruxoned` has the bus name and shows this instead; `ruxone-usd` then exits with code 4 and its unit tries again, at most 30 s apart.
- **`ruxoned`** has the bus name only while a kernel module is loaded. If the name is taken it waits.
- **To change from a module to ruxone-us**, uninstall the module or [switch it off](install.md#other-drivers), unload it and replug the receiver. Unloading alone does not start `ruxone-usd`, so that a module can be reloaded.

## `ruxoned`

The kernel service selects the module with a bound receiver. When both have receivers it prefers `ruxone`, unless `/etc/ruxone/ruxoned.conf` contains the single word `ruxone_c`. Other receivers show `busy`. It keeps the selection until the last receiver of that class goes away. A class change restarts the bus connection.

Each [release](https://github.com/ruxone-dev/ruxone-us/releases) has a package of it. [Installing](install.md#packages) says for which distributions, and how the firmware gets there. To install it from this checkout:

```sh
make build-ruxoned
sudo make install-ruxoned
sudo /usr/lib/ruxone-us/service-setup install ruxoned
```

The last command creates the account, reloads systemd, D-Bus and udev in the order they need, and has udev announce the receivers and controllers that are there already. To remove it, run `sudo /usr/lib/ruxone-us/service-setup remove ruxoned` then `sudo make uninstall-ruxoned` and `sudo systemctl daemon-reload`.

Both udev rules are needed: without the first one the service has no access to the controllers, without the second one it cannot open the gamepad, so games use the kernel's own, without sticks, triggers and buttons tuned by the service. The udev rule starts the service on receiver add. It then keeps running and waits while no module is loaded. `scripts/install.sh` does not install this experimental service.

The state directory is `/var/lib/ruxone-us/`, the one of `ruxone-usd`, so a controller keeps its ID, name and settings when the driver is changed. Both services run as the `ruxone-us` account, without root rights or capabilities. udev rules give that account the module's settings files, the controller's serial number, the Guide light, the receiver's wake switch, the module's idle time, `/dev/uinput` and the hidden gamepads. A controller counts as connected, and a receiver as accessible, once udev has done so, or after 3 s without: the service then logs that it has no access and the gamepad works all the same. Except for `/dev/uinput`, which stays with root and has an entry for the account's group, the account owns these files instead of having access through its group: one change by udev is enough, and the modes stay as the module set them. The price is that an owner can also change a file's mode, and such a change, like the access itself, lasts until the device goes, also when the service stops. With SELinux enforcing it was tried in a VM with a simulated receiver only. Only the service that has the bus name changes settings. A settings file that cannot be read, for example one of a newer version, is left alone and changes then last until the service stops. The wake file has no version: one that is not understood counts as off. Nor has the idle time's: one that is not understood counts as none.

The idle time is the module's parameter `idle_timeout`. `ruxoned` writes it only when a client chose a time, now or earlier, and again when the module was loaded anew; so the choice wins over a modprobe option. Without a choice it leaves the module's own time and only shows it. Earlier development builds used `/var/lib/ruxone/`: nothing reads it any more, so delete it. The service restores supported settings when the controller connects and the serial becomes available. A missing serial or key yields a temporary ID.

Commands depend on the class feature list, which also decides [`Features`](#features). Missing controls return `NotSupported` and unavailable switches report `unsupported`. Kernel headsets use ALSA directly.

### Tuned gamepads

The kernel's own input node is never tuned. While `ruxoned` runs it reads that node alone, applies tuning, profile and button map with the same code as `ruxone-usd`, and offers the result as one virtual gamepad with the same name, IDs and layout. `InputDevice` is the path of this copy. Rumble sent to the copy goes on to the kernel's node; the `rumble` strength is the module's own setting. A changed setting applies to the input as it is held at that moment, and the copy stays the same device.

- **One pad for games.** `data/udev/72-ruxoned-hide.rules` gives the kernel's gamepad nodes to the service alone (mode `0600`, no seat access) while the service runs. The service names the module it serves with a marker file in `/run/ruxoned/`, so gamepads of a module it does not serve stay public. A Chatpad is a keyboard of its own and stays as it is.
- **Without the service** the kernel's node is public again, untuned. The unit does this after a stop and after a crash (`ruxoned --reveal`). A running game that follows udev loses the one device and gets the other, as if the controller had reconnected.
- **When it is offered:** the module lists the features `input` and `rumble-strength`, and `/dev/uinput` can be opened. When that becomes possible only later, the service starts its bus connection again with tuning. Otherwise the kernel's node stays public, `InputDevice` is that node, `Tuning` stays empty and the tuning, profile, button map and preview calls return `NotSupported`.
- If a copy cannot be made later, for example because another program holds the kernel's node for itself, the service logs why and tries again every second. The node stays hidden meanwhile: that controller has no gamepad until the copy works or the service stops.
- Arcade sticks, wheels, instruments and unknown layouts are copied unchanged, as in `ruxone-usd`.

On Linux, place `ruxone-tools` beside this checkout and run `python3 scripts/test-kernel-manager.py` with the Cargo dependencies cached, Bash, GNU coreutils, dbus-run-session, busctl and gdbus. It exercises both classes and limited feature sets on a private session bus using a test-only executable.

## `ruxone-pads`

The service for controllers that another driver runs, for now the kernel's own driver `xpad`: Xbox controllers on a USB cable. They get names, tuning, profiles and button maps, without a receiver and without one of our drivers. It runs beside `ruxone-usd` or `ruxoned`, or alone. A fault in it cannot stop them.

The apps show its controllers from 0.3.0 on; `busctl` can use it too ([example](#example)).

- **Bus name `org.ruxone.Pads1`**, objects `/org/ruxone/Pads1` and `/org/ruxone/Pads1/controller<N>`, with the interfaces of this document. There is no receiver object: `Receivers` is empty, `Controllers` lists the controllers, and their `Receiver` is `/`. Old apps never look at this name.
- **Methods of a receiver, of the Guide light, battery, headset, wake and power-off** fail with `NotSupported`: `xpad` has no way to do them.
- **`Features`:** read the list of each controller, not that of the service, which says what is possible at best. A controller whose layout is not known has only `input`, `rumble`, `names` and `serial`.

**A controller without settings stays exactly as its driver made it.** The service opens its input node, but takes nothing. Only when a profile of the controller has a tuning, a rumble strength or a button map, or a button changes the profile, the service

1. checks that no other program holds the node for itself (else it tries again after 30 s),
2. writes a marker, `/run/ruxone-pads/hide-` and the USB interface, and has the kernel set up the USB device again (it writes the device's own `bConfigurationValue`). The cable's power stays on, but the input devices are new. The rule `72-ruxone-pads-hide.rules` gives them to the service alone, mode `0600`,
3. offers a tuned copy: one virtual gamepad with the same name, IDs and layout, as `ruxoned` [does](#tuned-gamepads). `InputDevice` is then the copy.

A name does not change the input, so it makes no copy. 10 s after the last such setting is gone, the driver's own gamepad comes back. It also comes back when the copy fails, when the service stops and after a crash (`ruxone-pads --reveal`). If the service cannot start, there is no marker, and the gamepad works untuned. A game that is running sees each change as if the controller had reconnected; many games follow that, some need a restart. The same happens for a moment each time a controller with settings is plugged in. In between it has no gamepad, and at no time two. Permissions alone are not enough for that: Steam, and other programs that watch `/dev/input` instead of listening to udev, keep a gamepad that they have open. On D-Bus the controller stays the same object; `InputDevice` is empty meanwhile.

- **Layouts:** Xbox One and Xbox Series X\|S controllers. The Elite, the Adaptive Controller and Xbox 360 controllers look different under `xpad` and are only listed for now. An unknown layout is never copied. The Xbox 360 wireless receiver is left out.
- **Profile button:** it works as [described](#changing-the-profile-from-the-controller), but nothing is felt at the change, because `xpad` cannot run the trigger motors.
- **Rumble strength** is scaled in the copy, because `xpad` has no such setting. `TestRumble` is not scaled.
- **Id:** from the serial number that the controller gives over USB. A Series S gave the same number there as over the receiver, so name and settings are the same; other models were not checked. A controller without a usable number shares its settings with all others of its model. Then its `Features` lack `serial` although `IdStable` is true, and an app should say so.
- **Cable and receiver at once:** a controller leaves the receiver when it gets a cable. If it is with both for a time, both services list it, each correctly, with the same `Id`. An app shows it once and prefers the one with `Connection` `cable`. Games can see two gamepads as long as that lasts. Seen with a Series S and the module `ruxone`, also without this service: mostly for a moment, once for 39 s, after the cable was put in 3 s after the controller had joined the receiver.
- **Files:** `/var/lib/ruxone-us`, the account `ruxone-us` and the access to `/dev/uinput` are those of the other services, but its package brings its own rules and policies. [Installing](install.md#ruxone-pads) has the commands.
- **Start:** udev starts it when `xpad` gets a USB interface, never for the input node, which comes and goes when it is hidden. Once started it keeps running until it is stopped. When it ends, it gives the gamepads back the same way; that does not start it again (`/run/ruxone-pads/ending`).

Tested in a virtual machine with a [simulated controller](tests-without-controllers.md#wired-controllers), and on 2026-12-31 with one Series S on a cable, `ruxoned` with an Xbox One beside it, and Steam: deadzone, exchanged buttons, replugs and the reset worked. Names and a restart of the computer were tried once, before the USB device was set up again for each change. Steam listed each controller once, except after one replug: the cable was put in 3 s after the controller had joined the receiver, which went on listing it for 39 s. At 30 % a game's rumble was weaker in the first run; in the second run a test effect felt the same as at 100 %, which is not explained. On 2027-01-01, with the release version: at 10 % the test effect was weaker, swapped sticks worked, and so did the profile button, with Guide and View one after the other and at the same moment, and in a game with Steam. **When the computer slept, the Series S switched off and stayed off after waking, also without this service.** After a replug it worked on the cable again. With its Xbox button alone it came back over the receiver, with the cable still in. **Every other controller is hardware-unverified.**

## `ruxone-usd`

- `--bus system` (default), `--bus session` (development) or `--bus none`. If the bus cannot be reached, the daemon logs a warning and drives the receiver without it. If the name is taken, it exits with 4 before touching the receiver.
- The bus runs on its own threads. The radio loop never waits for D-Bus. It publishes a snapshot when something changed and takes queued requests once per pass.
- If an update fails partway through, the next backend publication reconciles the controller list and objects and refreshes the receiver and controller properties. Recovery requires another snapshot from the backend, which normally publishes on status changes. During recovery a still-present controller can emit `InterfacesRemoved` followed by `InterfacesAdded` for the same path.
- After a failed removal announcement, zbus keeps an empty path in introspection and `GetManagedObjects` until the recovery drops it. The recovery then also sends `InterfacesRemoved` for one of the path's standard interfaces, normally `org.freedesktop.DBus.Peer`. Use `Receiver.Controllers` or check for the `org.ruxone.Manager1.Controller` interface when enumerating controllers.
- A receiver session restart after resume uses the existing `starting` and `ready` states. Old controller objects and input devices are removed. A reassociation creates a new controller object and publishes its current input node and battery properties. Stable `Id` can arrive after `connected`. Refresh the path and input node when restoring a selection or applying connection-local LED settings. A previously paired controller reconnecting does not emit `Paired`.
- Neither the controller ID nor the serial is logged. The ID appears only as the `Id` property.

## Example

```sh
busctl tree org.ruxone.Manager1
busctl get-property org.ruxone.Manager1 /org/ruxone/Manager1/receiver0 org.ruxone.Manager1.Receiver State
busctl call org.ruxone.Manager1 /org/ruxone/Manager1/receiver0 org.ruxone.Manager1.Receiver StartPairing u 0
busctl call org.ruxone.Manager1 /org/ruxone/Manager1/controller1 org.ruxone.Manager1.Controller TestRumble
busctl call org.ruxone.Manager1 /org/ruxone/Manager1/controller1 org.ruxone.Manager1.Controller RumbleTriggers yyu 60 0 1000
busctl call org.ruxone.Manager1 /org/ruxone/Manager1/controller1 org.ruxone.Manager1.Controller SetTuning 'a{sv}' 2 left-inner y 10 rumble y 50
busctl get-property org.ruxone.Manager1 /org/ruxone/Manager1/controller1 org.ruxone.Manager1.Controller Tuning
busctl monitor org.ruxone.Manager1
# A controller on a cable
busctl get-property org.ruxone.Pads1 /org/ruxone/Pads1 org.ruxone.Manager1 Controllers
busctl call org.ruxone.Pads1 /org/ruxone/Pads1/controller1 org.ruxone.Manager1.Controller SetTuning 'a{sv}' 1 left-inner y 10
```
