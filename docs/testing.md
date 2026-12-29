# Help test ruxone-us

You have an Xbox receiver or controller that we do not? About ten minutes of testing (plus installing) tells us whether it works. You need no programming knowledge. **"It does not work" is just as useful as "it works".**

## What we need most

| Priority | Hardware | What we want to know |
| --- | --- | --- |
| 1 | Original Xbox Wireless Adapter (`045e:02e6`) | Does it work again after a replug and after a start of the PC with the receiver plugged in? Do other controllers than the Elite Series 2 work? |
| 1 | Laptop with built-in Xbox Wireless (`045e:02f9`, or `045e:091e` in some Surface models) | Does it start, pair and work? |
| 2 | Elite Series 2 | Which paddle sends which key? Does the profile switch show? |
| 2 | Elite, Adaptive, other Xbox One and Series X\|S models, licensed pads that pair with Microsoft's receiver | Do the standard controls and rumble work? What do the extra ones do (paddles, profile switch)? |
| 3 | Three or more controllers at once; a rechargeable battery pack | Does rumble reach only the right one? Is the battery shown correctly? |
| 3 | A headset: on the jack, on the stereo adapter, the wired chat headset, or a wireless one | Does it show up in the sound settings? Are left, right and microphone right? Do its volume and mute buttons move the sound settings, and the other way round? |
| 3 | A Rock Band 4 guitar (Mad Catz Stratocaster, PDP Jaguar) or Mad Catz drum kit, if it pairs with Microsoft's receiver | Does every fret, pad and pedal arrive? See [the list](compatibility.md#controller-checks-wanted); the guided test is for gamepads |
| 3 | An arcade stick or wheel that pairs with Microsoft's receiver (none is known) | Does every control arrive? See [the list](compatibility.md#controller-checks-wanted); the guided test is for gamepads |
| 3 | A Chatpad | Do its keys type? [Switch it on](usage.md#chatpad) first. See [the list](compatibility.md#controller-checks-wanted) |

**Tested already:** the slim adapter (`045e:02fe`) with one Xbox One (`045e:02ea`) and one Series S (`045e:0b12`) controller, and by a tester the original adapter (`045e:02e6`) with one Elite Series 2 ([community report](https://github.com/ruxone-dev/ruxone-us/issues/2)). Other Linux distributions are still interesting.

**Please don't test:** controllers, wheels and arcade sticks on a cable, on Bluetooth or on a USB receiver of their own. They do not use this driver.

Find your receiver's ID with `lsusb | grep 045e`.

## Test in five steps

1. **Get the source.** Clone or download this repository and open a terminal in its folder.
2. **Free the receiver.** Only one driver can use it. If you use `xone` or `xonedo`, or the test says `busy`, see [Other drivers](#other-drivers).
3. **Install.** First the [build tools](#build-tools). Know before you start:
   - Pairing a controller here may unpair it from your console or other receiver. You can pair it back there later.

   Then run, as your normal user:

   ```sh
   ./scripts/install.sh
   ```

   It asks whether you accept [Microsoft's terms](https://www.microsoft.com/en-us/legal/terms-of-use) for the receiver firmware, which is downloaded from Microsoft. The test needs it.

4. **Run the test.** Close Steam first: it can turn controller buttons into key presses.

   ```sh
   python3 scripts/hardware_test.py
   ```

   It tells you what to press, checks it, and writes `ruxone-report-….md`. Skip what you like. Ctrl+C keeps the results so far.

5. **Send the report.** Read the file. On the project's GitHub page choose **Issues → New issue → Hardware test report** and paste it.

To remove the driver afterwards, see [Uninstall](../README.md#uninstall).

### Build tools

You need Rust 1.89 or newer. These package names are a starting point. Please tell us if one is wrong.

| Distribution | Command |
| --- | --- |
| Arch | `sudo pacman -S --needed git rust gcc make libusb curl libarchive clang pkgconf libpipewire` |
| Fedora | `sudo dnf install git cargo gcc make libusb1-devel curl bsdtar clang-devel pipewire-devel` |
| Ubuntu 26.04 or newer | `sudo apt install git cargo gcc make libusb-1.0-0-dev curl libarchive-tools clang libclang-dev pkgconf libpipewire-0.3-dev` |
| Debian, older Ubuntu | `sudo apt install git gcc make libusb-1.0-0-dev curl libarchive-tools clang libclang-dev pkgconf libpipewire-0.3-dev` |

The clang and PipeWire packages are for headset sound. Without them the rest is installed. Check with `cargo --version`. If it is missing or older than 1.89, install Rust from [rustup.rs](https://rustup.rs).

### Other drivers

To keep `xone`, `xonedo`, `ruxone`, `ruxone_c` and `mt76x2u` off the receiver for the test, run this and **reboot**:

```sh
printf 'blacklist xone_dongle\ninstall ruxone /bin/false\ninstall ruxone_c /bin/false\nblacklist mt76x2u\n' | sudo tee /etc/modprobe.d/ruxone-test.conf
```

For a built-in receiver shut the PC down fully instead of rebooting. To undo it, uninstall ruxone-us (`scripts/uninstall.sh`), run `sudo rm /etc/modprobe.d/ruxone-test.conf` and reboot. `mt76x2u` also drives some Wi-Fi adapters: leave that part out if yours is one.

## What the test does, and does not do

It reads the driver's status and your controllers' input, and can open pairing, rumble a controller or switch it off. It runs without root, sends nothing anywhere and changes no PC settings.

The report holds your distribution, kernel, receiver and controller models, the results, and the driver's recent messages if a check failed. It leaves out serial numbers, controller IDs and names, and masks MAC addresses and home folder names. Please still read it before posting. Never post a file made with `--debug-log`.

`python3 scripts/hardware_test.py --info` shows what is recorded about your system.

## If it does not start

Send the report anyway. The state in it usually names the cause:

| State | Meaning | Try |
| --- | --- | --- |
| no service | The service is not running, or it stepped back for ruxone, ruxone-c or xone | `journalctl -u ruxone-us.service` names the other driver: see [Other drivers](#other-drivers). Otherwise replug the receiver |
| `busy` | Another driver has the receiver | [Other drivers](#other-drivers) |
| `no-firmware` | The receiver's firmware is missing | `sudo ruxone-us-fetch-firmware --accept-terms` |
| `no-access` | Permission problem | Replug the receiver, or reboot |
| `error` | The start failed | Wait a minute, then replug |

If the receiver stops answering, unplug it for five seconds. For a built-in receiver, shut the PC down fully.

**Cold start.** A USB receiver is cold after a replug. A built-in one is cold only after a full shutdown: shut down, wait ten seconds, switch on, and check that the driver gets ready and a controller connects. Tell us the result in the comment.

## Without the script

Open the same **Hardware test report** issue and fill in the list that is already in the form.

## For maintainers

Hardware reports are issues, not pull requests: testers need no fork, and questions can be asked in place. Check a report for private data first. Then add a row to [compatibility.md](compatibility.md) that links the issue and says "community report". One report covers only the combination it names.
