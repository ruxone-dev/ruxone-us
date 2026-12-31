# Which driver to use

**In short:**

- **Keep the driver you have** if your controllers work well with it.
- **[ruxone](https://github.com/ruxone-dev/ruxone), the kernel module in Rust:** of the three drivers of this project, start here if [your distribution can build it](https://github.com/ruxone-dev/ruxone#installing).
- **ruxone-us, a service in Rust:** for you if you do not want a kernel module. A kernel update needs no rebuild. It also runs on kernels that are too old for the modules.
- **[ruxone-c](https://github.com/ruxone-dev/ruxone-c), the kernel module in C:** the backup for systems that cannot build ruxone.
- **[xone]:** proven on far more hardware than any of the three. Take it for a receiver, controller, wireless headset, Chatpad or Rock Band instrument that [we have not tested](compatibility.md), or for one driver for receiver and cable.
- **Cable only:** [xpad], already part of Linux. **Bluetooth:** [xpadneo].

All three drivers of this project are experimental: they are tested with one receiver model and two controllers. A tester tried ruxone-us with a second receiver model and an Elite Series 2, too.

Below, ruxone-us is compared first with the other two drivers of the project, then with the drivers of other projects. State: 29 December 2026.

## The three ruxone drivers

All three drive Microsoft's Xbox Wireless receiver. They share one goal, the same receivers, controllers and features, and the same status and settings programs ([ruxone-apps](https://github.com/ruxone-dev/ruxone-apps)).

|  | **ruxone-us** | [ruxone](https://github.com/ruxone-dev/ruxone) | [ruxone-c](https://github.com/ruxone-dev/ruxone-c) |
| --- | --- | --- | --- |
| What it is | Service in Rust, without a kernel module. It reaches the receiver through libusb and creates the gamepads through `/dev/uinput` | Kernel module in Rust with a small C shim | Kernel module in C |
| Use it for | Everyday use without a kernel module | **Start here,** if your distribution can build it | Backup where ruxone cannot be built |
| Needs | systemd. No kernel headers | Linux 7.2 or newer with Rust support, and the exact compiler that built the kernel | Linux 7.0 or newer, or an up-to-date 6.18 |
| After a kernel update | Nothing to do | DKMS rebuilds the module, if the matching compiler is installed | DKMS rebuilds the module |
| Tried with real hardware | One `045e:02fe` receiver, an Xbox One and a Series S controller together, in a virtual machine and on one PC | The same receiver and controllers, in virtual machines, on one laptop and on one PC | The same receiver and controllers, in virtual machines and on one laptop. On one PC with the Series S |
| Pairing | Tried with both controllers | Tried with a Series S that the receiver already knew | As ruxone |
| Battery level | ruxone-apps only | Desktop (UPower) and ruxone-apps | Desktop (UPower) and ruxone-apps |
| Headset sound | PipeWire. Heard on the 3.5 mm jack of both controllers | ALSA sound card. Heard on the 3.5 mm jack of both controllers | ALSA sound card. Heard on the 3.5 mm jack of both controllers |
| Sleep, and waking the PC with the Guide button | Worked on one PC, waking with either controller | Worked on one laptop, waking with either controller, and on one PC, waking with the Series S | Worked on one laptop, waking with either controller, and on one PC, waking with the Series S |
| Tuning, profiles, button remapping | Built in. Tuning tried with both controllers, profiles and remapping with a Series S | Through `ruxoned`, tried with a Series S | Through `ruxoned`, tried with a Series S |
| ruxone-apps | Yes | With the service `ruxoned` (experimental) | With the service `ruxoned` (experimental) |

[`ruxoned`](dbus.md#ruxoned) is a separate program from this repository. It connects the two kernel modules to the apps. ruxone and ruxone-c have a page like this one from their own side: [ruxone](https://github.com/ruxone-dev/ruxone/blob/main/docs/comparison.md), [ruxone-c](https://github.com/ruxone-dev/ruxone-c/blob/main/docs/comparison.md).

**Run only one at a time.** Only one driver can have the receiver, and that includes xone and the kernel's Wi-Fi driver `mt76x2u`. ruxone-us never takes the receiver from a kernel driver: when a kernel module for Xbox controllers has every receiver, `ruxone-usd` stops and names it in its log. [Other drivers](install.md#other-drivers) says who gets the receiver when several are installed, and how to change.

ruxone-us is also the reference for the other two: what it finds out about the receiver, its firmware and the protocol guides them. A result for one driver never counts for another, though. [Compatibility](compatibility.md) has the results of ruxone-us.

### What each can do, and what was tried

**All three have the same functions,** with the same limits and the same default values. What differs is how much was tried with real hardware. "Both" means an Xbox One and a Series S controller, on one `045e:02fe` receiver. "Written, not tried" means that the code exists and was tested with simulated devices only.

|  | **ruxone-us** | [ruxone](https://github.com/ruxone-dev/ruxone) | [ruxone-c](https://github.com/ruxone-dev/ruxone-c) |
| --- | --- | --- | --- |
| Installing on a real computer | Tried on one PC, Arch Linux, and by a tester on CachyOS | Tried on one laptop, with Fedora 45, Arch Linux and Xubuntu 26.10, and on one PC, Arch Linux | Tried on one laptop, with Fedora 45, Arch Linux and Xubuntu 26.10, and on one PC, Arch Linux |
| Buttons, sticks, triggers, rumble, reconnecting | Tried with both | Tried with both | Tried with both |
| Two controllers at once | Tried | Tried | Tried |
| Pairing | Tried with both | Tried with a Series S that the receiver already knew | Tried with a Series S that the receiver already knew |
| Battery level, switching off by command | Tried with both | Battery level tried with the Series S, switching off with both | Battery level tried with the Series S, switching off with both |
| Guide light | Tried with both | Tried with the Series S | Tried with the Series S |
| Switching off when the PC powers off | Tried with both | Tried with the Series S | Tried with the Series S |
| Trigger motors in games and by command | Tried with both | Tried with the Series S | Tried with the Series S |
| Quiet channel at the start | Tried | Tried | Tried |
| Changing a crowded channel while playing | Tried with a really busy channel: with both before the rules for failures were changed, since then with the Series S. A controller that does not follow was not tried | Tried with the Series S, the load was pretended | Tried with the Series S, the load was pretended |
| Headset on the 3.5 mm jack, with microphone | Tried with both | Tried with both | Tried with both |
| Tuning, profiles, button remapping | Tuning tried with both, the rest with the Series S | Tried with the Series S, through `ruxoned` | Tried with the Series S, through `ruxoned` |
| Sleep, and waking the PC | Tried on one PC with both | Tried on one laptop with both, and on one PC with the Series S | Tried on one laptop with both, and on one PC with the Series S |
| Switching idle controllers off | Tried with both | Tried with both | Tried with both |
| Wireless headsets | Written, not tried | Written, not tried | Written, not tried |
| Chatpad (off by default) | Written, not tried | Written, not tried | Written, not tried |
| Rock Band 4 guitars and drums, arcade sticks, wheels | Written, not tried | Written, not tried | Written, not tried |
| Elite Series 2 | Tried by a tester: controls, rumble, four paddle keys ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)) | Written, not tried | Written, not tried |
| Elite, Adaptive Controller | Written, not tried | Written, not tried | Written, not tried |
| Controllers that fail authentication | Xbox One and Series S do not stay connected, others not tried | The same | The same |
| More than one receiver | Written, not tried | Written, not tried | Written, not tried |
| Receiver `045e:02e6` | Tried by a tester with an Elite Series 2 ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)) | Written, not tried | Written, not tried |
| Receivers `045e:02f9` and `091e` | Written, not tried | Written, not tried | Written, not tried |
| Recovery when the receiver does not take a message | Written, not tried | Written, not tried | Written, not tried |

[Compatibility](compatibility.md) has the details for ruxone-us.

### Differences on purpose

| Difference | Reason |
| --- | --- |
| Desktops show the battery level with ruxone and ruxone-c, but not with ruxone-us. The programs of ruxone-apps show it with all three | Desktops read it from the kernel, and only a kernel module can put it there |
| Headset sound: PipeWire with ruxone-us, an ALSA sound card with ruxone and ruxone-c | Only a kernel module can make a sound card |
| Names, tuning, profiles and button remapping are built into ruxone-us. The kernel modules need `ruxoned` for them | They are kept per controller in files, which is a service's work |
| Waking the PC is on by default with ruxone-us and with `ruxoned`. A kernel module alone leaves it as the kernel has it, which is off | The kernel has its own switch for this, `power/wakeup`, and a module should not change it by itself |
| Settings: options and files of the service with ruxone-us, module parameters and status files with ruxone and ruxone-c | Each is the usual way for its kind. The apps show the same settings for all three |
| The preferred channel can be chosen with ruxone-us only (`--prefer`). ruxone and ruxone-c always prefer 165. A fixed channel can be set in all three | The modules keep their settings few, and 165 is only preferred while it is quiet |
| ruxone-us refuses a firmware file whose SHA-256 hash it does not know. ruxone and ruxone-c check how the file is built and show its hash | The kernel already loads firmware only from folders of the administrator. The download script of all three checks the hash |

## Other Xbox controller drivers

**ruxone-us drives Xbox controllers through Microsoft's wireless receiver without a kernel module of its own.** Compared with the other projects, it offers this:

- **Nothing to rebuild after a kernel update.** There is no DKMS, no kernel headers and no module signing for Secure Boot. It runs as a system service under its own unprivileged account. xow also works in userspace, but is no longer developed.
- **Your other controllers keep their drivers.** Wired and Xbox 360 controllers stay with the kernel's xpad, Bluetooth ones with xpadneo. xone takes wired Xbox One and Series controllers over from xpad, unless it is installed in its dongle-only mode, which leaves out cables. Since 0.6.2 it leaves Xbox 360 controllers to xpad.
- **A quiet radio channel.** It measures how busy the channels are at startup. When the channel becomes crowded, it can move connected controllers to a better one. xone and xonedo choose by transmit power (xone since 0.6.2 among the 5 GHz channels first) and do not measure traffic.
- **Control without root.** The logged-in user can pair, rename, test and switch off controllers through [D-Bus](dbus.md) and the ruxone-apps programs. Names stay with the controller. In xone, pairing and power-off by command need root.
- **Separate trigger motors.** A program can run the left and right trigger motor on their own. In games the triggers can follow the normal rumble, as with xone, xonedo, xow and xpadneo; in ruxone-us that is an option for each controller.

|  | ruxone-us | [xone] | [xonedo] | [xow] | [xpadneo] | [xpad] |
| --- | --- | --- | --- | --- | --- | --- |
| Version compared | This one | 0.6.2, 27 December 2026 | No releases; state of 7 December 2026 | 0.5; last change April 2022, no longer developed | 0.10.6, 25 December 2026 | Linux 7.4, 23 December 2026 |
| Runs as | Service | Kernel module | Kernel module | Service | Kernel module | Part of Linux |
| Xbox Wireless Adapter (Xbox One and Series) | **Yes** | **Yes** | **Yes** | **Yes**, Series untested | No | No |
| Cable | No, but [tuning](dbus.md#ruxone-pads) for xpad's controllers, tried with one Series S | Yes | No | No | Only the Xbox Nano Controller, experimental (new in 0.10.6) | **Yes** |
| Bluetooth | No | No | No | No | **Yes** | No |
| Picks a channel by measured load | **Yes** | No | No | No | – | – |
| Several receivers at once | Yes, hardware-unverified | Yes | Yes | No | – | – |
| Guide button wakes the PC (receiver) | Yes | Yes | Yes | No | – | – |
| Headset sound | Yes (PipeWire), wireless headsets hardware-unverified | Yes (ALSA) | Yes (ALSA) | No | No | No |
| Battery level | ruxone-apps, D-Bus; not the desktop's own panels | Desktop (UPower) | Desktop (UPower) | Log only | Desktop | No |
| Trigger rumble | In games, off by default; D-Bus | In games, off by default (new in 0.6.2) | In games, optional | In games | In games | No |
| Chatpad | Hardware-unverified, [off by default](usage.md#chatpad), switched on per controller | **Yes** | **Yes** | No | No | No |
| Rock Band 4 guitars and drums | Hardware-unverified | **Yes** | **Yes** | No | No | No |

### What xone does that ruxone-us does not

- **Shows the battery on the desktop.** Desktops read it from the kernel, so with ruxone-us only its own apps show it.
- **Uses almost everything without a successful authentication.** xone gives a controller its input device at once and also knows the older RSA authentication. ruxone-us tries three times first, and then uses only gamepads, wireless headsets without their microphone, and two Rock Band instruments, which need none. Somebody nearby could send input or listen in over an unencrypted link. xone also uses the microphone then. Four headsets from Razer and LucidSound stay silent with xone too until they authenticate. For one of them, the LucidSound LS35X, xone 0.6.2 fixed two faults that kept it from authenticating; ruxone-us does not have those fixes.
- **Lets the receiver sleep** while no controller is connected, to save power (new in 0.6.0). Since 0.6.1 not the older receiver `045e:02e6`.
- **Runs on far more hardware,** and drives cables too.

### What is no difference

xone also uses Microsoft's original firmware, the same files. It also has sound for headsets, wakes the PC with the Guide button, and can switch idle controllers off (`idle_timeout`, off by default there).

### A kernel driver that may come

[`xbox_gip`](https://lore.kernel.org/linux-input/20260912030426.2997003-1-vi@endrift.com/) is a proposed kernel driver for Xbox One and Series controllers on a cable or with their own brand's receiver. On 23 December 2026 it was not part of Linux, and its latest version (7, from September) does not support Microsoft's receiver.

### Sources

The comparison is from source code and documentation, not from side-by-side tests, checked on 24 December 2026, xone and xpadneo on 27 December: [xone 0.6.2](https://github.com/dlundqvist/xone/tree/v0.6.2), [xonedo `1b5720e`](https://github.com/jeanbottein/xonedo/tree/1b5720e), [xow `d335d60`](https://github.com/medusalix/xow/tree/d335d60), [xpadneo 0.10.6](https://github.com/atar-axis/xpadneo/tree/v0.10.6), and xpad in [Linux `19ccdec18fd3`](https://github.com/torvalds/linux/tree/19ccdec18fd3). Corrections are welcome.

[xone]: https://github.com/dlundqvist/xone
[xonedo]: https://github.com/jeanbottein/xonedo
[xow]: https://github.com/medusalix/xow
[xpadneo]: https://github.com/atar-axis/xpadneo
[xpad]: https://docs.kernel.org/input/devices/xpad.html
