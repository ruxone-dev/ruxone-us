# Credits

**ruxone-us exists because of [xone].** Much of it is xone's code ported to Rust or written after it. Thank you to Severin von Wnuck-Lipinski (Medusalix), who created xow and xone, to Daniel Lundqvist, Tomasz Pakuła and Pierre Schmitz, and to all xone contributors.

| Source | Authors | What ruxone-us took from it |
| --- | --- | --- |
| **Code ported or followed closely** |  |  |
| [xone] | Severin von Wnuck-Lipinski, Daniel Lundqvist and contributors | Receiver and radio start, pairing, encryption keys, controller authentication, the controller protocol (GIP), button mapping, rumble, headsets, accessories, firmware sources |
| [xonedo] | Jean Bottein and contributors | Confirmed receiver commands, restart without replugging, waking the PC |
| [mt76](https://github.com/openwrt/mt76), Linux's MediaTek Wi-Fi driver | Felix Fietkau, Lorenzo Bianconi, Stanislaw Gruszka and contributors | Register definitions (through xone), the restart sequence (through xonedo) |
| **Behaviour and facts, no code copied** |  |  |
| [xpad] in Linux | Linux input developers | Elite paddles, Adaptive Controller profile, product IDs |
| [xbox_gip](https://lore.kernel.org/linux-input/20260912030426.2997003-1-vi@endrift.com/), proposed for Linux | Vicki Pfau | Charging state, Elite profiles, product names |
| `ff-memless` in Linux | Linux input developers | How rumble effects play and mix |
| [MS-GIPUSB](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/15ad7aff-5ede-4fec-b047-9ddc6686973b) | Microsoft | Guide light commands |
| Microsoft's Windows driver | Microsoft | Observed in USB captures: beacon setup, message order, channel behaviour. No Microsoft code is included |
| **Inspiration** |  |  |
| [xow] | Severin von Wnuck-Lipinski | The idea: a userspace receiver driver on libusb and uinput |
| [xpadneo] | Florian Dollinger, Kai Krakow and contributors | Reference for controller behaviour and mappings |

Written for this project: the load-based channel selection and live channel moves, the D-Bus service and stable controller IDs, and the PipeWire headset program.

It builds on [libusb](https://libusb.info), [RustCrypto](https://github.com/RustCrypto), [zbus](https://github.com/z-galaxy/zbus), [PipeWire](https://pipewire.org) and its [Rust bindings](https://gitlab.freedesktop.org/pipewire/pipewire-rs).

[NOTICE.md](../NOTICE.md) lists the source, commit and licence for each part. None of these projects, nor Microsoft, endorses ruxone-us.

[xone]: https://github.com/dlundqvist/xone
[xonedo]: https://github.com/jeanbottein/xonedo
[xow]: https://github.com/medusalix/xow
[xpadneo]: https://github.com/atar-axis/xpadneo
[xpad]: https://docs.kernel.org/input/devices/xpad.html
