#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Run the kernel backend against both generated sysfs trees on a private bus."""
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import signal
import subprocess as sp
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
SURFACE = ROOT.parent / "ruxone-tools/surface"
BUS = "org.ruxone.Manager1"
MANAGER = "/org/ruxone/Manager1"
RX = MANAGER + "/receiver0"
VERSION = int(re.search(r"VERSION_MINOR: u32 = (\d+);", (ROOT / "crates/ipc/src/lib.rs").read_text())[1])


def bus(path, op, member, *args):
    iface = BUS + ("" if path == MANAGER else ".Receiver" if "receiver" in path else ".Controller")
    result = sp.run(["busctl", "--user", "--json=short", op, BUS, path, iface, member, *args],
                    capture_output=True, text=True, timeout=5)
    if result.returncode:
        raise RuntimeError(f"{member} failed")
    if result.stdout.strip():
        return json.loads(result.stdout)["data"]


def get(path, prop):
    return bus(path, "get-property", prop)


def call(path, method, *args):
    return bus(path, "call", method, *args)


def wait(check):
    end = time.monotonic() + 6
    while time.monotonic() < end:
        try:
            if check():
                return
        except RuntimeError:
            pass
        time.sleep(0.08)
    raise AssertionError("timed out waiting for fixture state")


def served():
    result = sp.run(["busctl", "--user", "call", "org.freedesktop.DBus", "/org/freedesktop/DBus",
                     "org.freedesktop.DBus", "NameHasOwner", "s", BUS],
                    capture_output=True, text=True, timeout=5, check=True)
    return result.stdout.split() == ["b", "true"]


def unsupported(path, method, *args):
    iface = "" if path == MANAGER else ".Receiver" if path == RX else ".Controller"
    result = sp.run(["gdbus", "call", "--session", "--dest", BUS, "--object-path", path,
                     "--method", BUS + iface + "." + method, *args],
                    capture_output=True, text=True, timeout=5)
    assert result.returncode and BUS + ".Error.NotSupported" in result.stderr, method


SECRET = bytes(range(32))


def known_id(serial):
    return hmac.new(SECRET, b"ruxone controller id v1\0" + serial, hashlib.sha256).hexdigest()[:32]


class States:
    """Every state the bus announces for the first receiver."""

    def __enter__(self):
        self.out = tempfile.TemporaryFile("w+")
        self.monitor = sp.Popen(["gdbus", "monitor", "--session", "--dest", BUS, "--object-path", RX],
                                stdout=self.out, stderr=sp.DEVNULL)
        time.sleep(0.5)
        return self

    def __exit__(self, *_):
        self.monitor.send_signal(signal.SIGINT)
        self.monitor.wait(timeout=5)
        self.out.close()

    def text(self):
        time.sleep(0.2)
        self.out.seek(0)
        return self.out.read()

    def seen(self):
        return re.findall(r"'State': <'([a-z-]+)'>", self.text())


def replug(sysfs, rx):
    """The USB device is there before its driver, after a plug and a sleep, and
    the driver before udev has handed over its files."""
    product = get(RX, "ProductId")
    link = sysfs / "bus/usb/devices/1-1"
    link.parent.mkdir(parents=True, exist_ok=True)
    usb, driver = (rx / "device").resolve().parent, os.readlink(rx)
    link.symlink_to(usb)
    pairing, bound = rx.resolve() / "pairing", rx / "device/driver"
    bound = bound.parent.resolve() / "driver"

    def arrive():
        # The kernel links the driver first, then comes its class device.
        if pairing.exists():
            pairing.chmod(0o444)
        bound.symlink_to(f"/sys/bus/usb/drivers/{rx.parent.name}")
        time.sleep(0.3)
        assert get(RX, "State") == "starting"
        rx.symlink_to(driver)
        time.sleep(0.3)
        if pairing.exists():
            assert os.geteuid() == 0 or get(RX, "State") == "starting"
            pairing.chmod(0o644)
        wait(lambda: get(RX, "State") == "ready" and len(get(RX, "Controllers")) == 5)
        bound.unlink()

    with States() as states:
        # The driver leaves and comes back, as in a sleep.
        rx.unlink()
        wait(lambda: get(RX, "State") == "starting" and not get(RX, "Controllers"))
        arrive()
        assert get(RX, "ProductId") == product and "ProductId" not in states.text()
        assert set(states.seen()) == {"starting", "ready"}, states.seen()
    with States() as states:
        link.unlink()
        rx.unlink()
        wait(lambda: get(RX, "State") == "absent")
        link.symlink_to(usb)
        wait(lambda: get(RX, "State") == "starting")
        arrive()
        assert states.seen().count("absent") == 1, states.seen()
        assert set(states.seen()) == {"absent", "starting", "ready"}, states.seen()
    # A driver that does not come is an error.
    rx.unlink()
    wait(lambda: get(RX, "State") == "starting")
    wait(lambda: get(RX, "State") == "error")
    assert get(RX, "StateDetail") == "no receiver driver bound"
    rx.symlink_to(driver)
    wait(lambda: get(RX, "State") == "ready" and len(get(RX, "Controllers")) == 5)
    link.unlink()


def keep_settings(state, serial):
    """The files ruxone-usd leaves in the state directory both services use."""
    state.mkdir(mode=0o700, exist_ok=True)
    key = known_id(serial)
    for name, content in {
        "controller-id.key": SECRET,
        "controller-names": f"ruxone controller names v1\n{key}\tKept\n".encode(),
        "controller-trigger-rumble": f"ruxone trigger rumble v1\n{key}\ton\n".encode(),
        "controller-tuning": f"ruxone controller tuning v2\n{key}\tactive=1\tname=Default"
                             f"\tname=Old rumble=60 map-a=x\n".encode(),
    }.items():
        (state / name).write_bytes(content)
        (state / name).chmod(0o600)


def exercise(root, name, reduced):
    sysfs = root / "sys"
    cls = sysfs / "class" / name
    rx = cls / "rx0"
    pad = (cls / "rx0gip1").resolve()
    if not reduced and os.geteuid():
        # run() closed this file, as before udev hands it over. After 3 s the
        # gamepads must be there without it.
        wait(lambda: get(RX, "State") == "starting")
        assert not get(RX, "Controllers")
        wait(lambda: get(RX, "State") == "ready" and get(RX, "Controllers"))
        (rx / "pairing").chmod(0o644)
    wait(lambda: get(MANAGER, "Backend") == name and len(get(RX, "Controllers")) == 5)
    assert get(MANAGER, "Version") == VERSION
    assert get(MANAGER, "BackendVersion").split()[-1] == "0.1.0"
    assert len(get(MANAGER, "BackendVersion").split()) == 2
    for i, state in enumerate(("ready", "no-firmware", "error", "starting")):
        assert get(MANAGER + f"/receiver{i}", "State") == state
    obj = next(p for p in get(RX, "Controllers") if get(p, "Slot") == 1)
    # What the module reports, plus what the service adds.
    features = {"input"} if reduced else set((cls / "features").read_text().split()) | {
        "names", "tuning", "profiles", "button-map", "preview"}
    assert set(get(MANAGER, "Features")) == features and "input" in features
    if reduced:
        assert not get(obj, "Tuning") and not get(obj, "Profiles") and not get(obj, "ButtonMap")
        unsupported(obj, "ResetTuning")
        unsupported(obj, "SelectProfile", "Default")
        unsupported(obj, "PreviewInput", "1")
        assert get(obj, "TriggerRumble") == "unsupported"
        assert get(obj, "Chatpad") == "unsupported"
        assert get(MANAGER, "ControllerWake") == "unsupported"
        assert not get(obj, "IdStable")
        unsupported(MANAGER, "SetControllerWake", "false")
        assert get(MANAGER, "IdlePowerOff") == 0
        unsupported(MANAGER, "SetIdlePowerOff", "5")
        unsupported(obj, "RumbleTriggers", "10", "20", "250")
        unsupported(obj, "SetTriggerRumble", "true")
        unsupported(obj, "SetChatpad", "true")
        unsupported(RX, "StartPairing", "30")
        unsupported(obj, "SetGuideLed", "1", "10")
        unsupported(obj, "TestRumble")
        unsupported(obj, "Identify")
        unsupported(obj, "Disconnect")
        replug(sysfs, rx)
        return
    expected = known_id((pad / "serial").read_bytes().rstrip(b"\n"))
    assert get(obj, "IdStable") and get(obj, "Id") == expected
    # What ruxone-usd kept for this controller.
    assert get(obj, "Name") == "Kept" and get(obj, "TriggerRumble") == "on"
    assert get(obj, "Profiles") == ["Default", "Old"] and get(obj, "ActiveProfile") == "Old"
    assert get(obj, "Tuning")["rumble"]["data"] == 60 and get(obj, "ButtonMap") == {"a": "x"}
    wait(lambda: (pad / "rumble_strength").read_text().strip() == "60")
    call(obj, "RemoveProfile", "s", "Old")
    assert get(obj, "InputDevice") == "/dev/input/event20"
    assert get(obj, "BatteryLevel") == "high" and get(obj, "ChargingState") == "charging"
    level = next(pad.glob("*-battery/capacity_level"))
    level.chmod(0o644)
    level.write_text("Low")
    wait(lambda: get(obj, "BatteryLevel") == "low")
    call(MANAGER, "SetControllerWake", "b", "false")
    wait(lambda: (rx / "device/../power/wakeup").read_text().strip() == "disabled")
    # The module's idle time is shown until a client chooses one; then the
    # choice is written once, and again to a module that was loaded again.
    idle = sysfs / "module" / name / "parameters/idle_timeout"
    wait(lambda: get(MANAGER, "IdlePowerOff") == 15)
    idle.write_text("40\n")
    wait(lambda: get(MANAGER, "IdlePowerOff") == 40)
    assert not (root / "state/idle-power-off").exists()
    call(MANAGER, "SetIdlePowerOff", "u", "0")
    wait(lambda: idle.read_text().strip() == "0")
    assert (root / "state/idle-power-off").read_text() == "0\n"
    idle.write_text("7\n")
    wait(lambda: get(MANAGER, "IdlePowerOff") == 7)
    (idle.parent / "new").write_text("15\n")
    (idle.parent / "new").rename(idle)
    wait(lambda: idle.read_text().strip() == "0" and get(MANAGER, "IdlePowerOff") == 0)
    # A module that does not take the choice: its own time is shown, and the
    # choice is written as soon as that works.
    if os.geteuid():
        idle.chmod(0o444)
        call(MANAGER, "SetIdlePowerOff", "u", "30")
        wait(lambda: get(MANAGER, "IdlePowerOff") == 0)
        idle.chmod(0o644)
        wait(lambda: idle.read_text().strip() == "30" and get(MANAGER, "IdlePowerOff") == 30)
    assert get(RX, "Pairing")
    call(RX, "StopPairing")
    wait(lambda: not get(RX, "Pairing"))
    call(RX, "StartPairing", "u", "30")
    wait(lambda: get(RX, "Pairing") and (rx / "pairing").read_text().strip() == "30")
    call(obj, "Rename", "s", "Blue")
    call(obj, "SetGuideLed", "yy", "3", "12")
    led = next(pad.glob("*:white:status"))
    wait(lambda: (led / "mode").read_text() == "slow-blink")
    # Identify blinks at full brightness; then the kept light is back.
    # The module's file is write-only; the test reads it back, also when not root.
    (pad / "test_rumble").chmod(0o600)
    (pad / "test_rumble").write_text("")
    call(obj, "Identify")
    wait(lambda: (led / "brightness").read_text() == "47" and (pad / "test_rumble").read_text() == "1")
    wait(lambda: (led / "brightness").read_text() == "12")
    assert (led / "mode").read_text() == "slow-blink"
    call(obj, "SetTriggerRumble", "b", "true")
    wait(lambda: (pad / "trigger_rumble").read_text() == "1")
    # A Chatpad: only for this controller and only while its serial number is
    # known. The module forgets the setting, the service does not.
    def types(on):
        wait(lambda: (pad / "chatpad").read_text().strip() == on)

    assert get(obj, "Chatpad") == "off"
    types("0")
    call(obj, "SetChatpad", "b", "true")
    types("1")
    assert get(obj, "Chatpad") == "on"
    call(obj, "SetChatpad", "b", "false")
    types("0")
    call(obj, "SetChatpad", "b", "true")
    types("1")
    (pad / "serial_state").chmod(0o644)
    (pad / "serial_state").write_text("pending")
    (pad / "chatpad").write_text("0")
    time.sleep(0.5)
    assert (pad / "chatpad").read_text() == "0"
    (pad / "serial_state").write_text("known")
    types("1")
    nameless = (cls / "rx0gip2").resolve()
    no_serial = next(p for p in get(RX, "Controllers") if get(p, "Slot") == 2)
    unsupported(no_serial, "SetChatpad", "true")
    (nameless / "chatpad").write_text("1")
    wait(lambda: (nameless / "chatpad").read_text() == "0")
    # Tuning, profiles and button map; the module is told the rumble strength.
    def tuned(key):
        return get(obj, "Tuning")[key]["data"]

    def strength(percent):
        wait(lambda: (pad / "rumble_strength").read_text().strip() == str(percent))

    assert tuned("left-inner") == 0 and tuned("rumble") == 100 and tuned("guide-mode") == 3
    assert get(obj, "Profiles") == ["Default"] and get(obj, "ActiveProfile") == "Default"
    call(obj, "SetTuning", "a{sv}", "2", "left-inner", "y", "20", "rumble", "y", "40")
    strength(40)
    call(obj, "AddProfile", "s", "Race")
    call(obj, "SelectProfile", "s", "Race")
    strength(100)
    call(obj, "SetButtonMap", "a{ss}", "2", "a", "b", "up", "off")
    assert get(obj, "ButtonMap") == {"a": "b", "up": "off"} and tuned("left-inner") == 0
    call(obj, "SetTuning", "a{sv}", "1", "rumble", "y", "70")
    strength(70)
    call(obj, "PreviewInput", "u", "1")
    parked = root / "parked"
    pad.rename(parked)
    wait(lambda: obj not in get(RX, "Controllers"))
    (parked / led.name / "mode").write_text("solid")
    (parked / "trigger_rumble").write_text("0")
    (parked / "chatpad").write_text("0")
    (parked / "rumble_strength").write_text("100")
    (parked / "serial_state").chmod(0o644)
    (parked / "serial_state").write_text("pending")
    # Meanwhile it was with another service, which changed its settings.
    for file, before, after in (("controller-names", "Blue", "Green"),
                                ("controller-tuning", "guide-mode=3", "guide-mode=2")):
        text = (root / "state" / file).read_text()
        assert before in text
        (root / "state/changed").write_text(text.replace(before, after))
        (root / "state/changed").rename(root / "state" / file)
    assert (root / "state/settings.lock").stat().st_size == 0
    parked.rename(pad)
    wait(lambda: len(get(RX, "Controllers")) == 5)
    new = next(p for p in get(RX, "Controllers") if get(p, "Slot") == 1)
    assert new != obj and not get(new, "Id")
    (pad / "serial_state").unlink()
    # Observe a full refresh without a readable serial state.
    level.write_text("High")
    wait(lambda: get(new, "BatteryLevel") == "high")
    assert not get(new, "Id") and get(new, "Chatpad") == "off"
    assert (pad / "chatpad").read_text() == "0"
    (pad / "serial_state").write_text("known")
    types("1")
    wait(lambda: get(new, "Name") == "Green" and get(new, "Id") == expected)
    wait(lambda: (led / "mode").read_text() == "fast-blink" and (pad / "trigger_rumble").read_text() == "1")
    strength(70)
    assert get(new, "ActiveProfile") == "Race" and get(new, "ButtonMap") == {"a": "b", "up": "off"}
    call(new, "RemoveProfile", "s", "Race")
    strength(40)
    assert get(new, "ActiveProfile") == "Default" and not get(new, "ButtonMap")
    call(new, "ResetTuning")
    strength(100)
    wait(lambda: (led / "mode").read_text() == "solid")
    call(new, "SetTuning", "a{sv}", "1", "rumble", "y", "30")
    strength(30)
    # Its serial number can be known at once: the light that another service
    # kept meanwhile is there from the start, as it is set only once.
    pad.rename(parked)
    wait(lambda: new not in get(RX, "Controllers"))
    (parked / led.name / "mode").write_text("solid")
    kept = root / "state/controller-tuning"
    before = f"{expected}\t\tname=Default"
    assert before in kept.read_text()
    (root / "state/changed").write_text(kept.read_text().replace(
        before, f"{expected}\tguide-mode=2 guide-brightness=9\tname=Default"))
    (root / "state/changed").rename(kept)
    parked.rename(pad)
    wait(lambda: len(get(RX, "Controllers")) == 5)
    wait(lambda: (led / "mode").read_text() == "fast-blink")
    new = next(p for p in get(RX, "Controllers") if get(p, "Slot") == 1)
    # A different controller reusing the slot must not inherit saved settings.
    pad.rename(parked)
    wait(lambda: new not in get(RX, "Controllers"))
    (parked / "serial").chmod(0o600)
    (parked / "serial").write_text("OTHER-FIXTURE")
    (parked / led.name / "mode").write_text("solid")
    (parked / "rumble_strength").write_text("100")
    parked.rename(pad)
    wait(lambda: len(get(RX, "Controllers")) == 5)
    other = next(p for p in get(RX, "Controllers") if get(p, "Slot") == 1)
    assert get(other, "IdStable") and get(other, "Id") != expected
    assert not get(other, "Name") and get(other, "TriggerRumble") == "off"
    assert get(other, "Chatpad") == "off"
    types("0")
    assert get(other, "Tuning")["rumble"]["data"] == 100
    strength(100)
    assert (led / "mode").read_text() == "solid"
    replug(sysfs, rx)
    (rx / "state").unlink()
    wait(lambda: get(RX, "State") == "no-access")
    usb = (rx / "device").resolve().parent
    links = sysfs / "bus/usb/devices"
    links.mkdir(parents=True, exist_ok=True)
    (links / "1-1").symlink_to(usb)
    (rx / "device/driver").symlink_to("/sys/bus/usb/drivers/other")
    for link in cls.glob("rx*"):
        link.unlink()
    wait(lambda: get(RX, "State") == "busy")
    (links / "1-1").unlink()
    wait(lambda: get(RX, "State") == "absent")
    # Without a module the name is free for ruxone-usd; with one it is served again.
    cls.rename(root / "unloaded")
    wait(lambda: not served())
    (root / "unloaded").rename(cls)
    wait(lambda: get(MANAGER, "Backend") == name)


def run(binary, name, reduced):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "tree"
        features = ["--features", "input"] if reduced else []
        sp.run(["bash", SURFACE / "make-fixture.sh", *features, name, root], check=True)
        sp.run(["bash", SURFACE / "surface-check.sh", "--root", root, name], check=True)
        if not reduced:
            (root / f"sys/class/{name}/rx0/pairing").chmod(0o444)
            keep_settings(root / "state", (root / f"sys/class/{name}/rx0gip1/serial").read_bytes().rstrip(b"\n"))
        with sp.Popen([binary, "--ignored", "--exact", "fixture_service", "--nocapture"],
                      env=dict(os.environ, RUXONE_FIXTURE=str(root))) as service:
            try:
                exercise(root, name, reduced)
            finally:
                service.terminate()
                service.wait(timeout=5)
        print(name, "limited" if reduced else "full", "passed")


if __name__ == "__main__":
    if len(sys.argv) == 1:
        build = sp.check_output(["cargo", "test", "--offline", "-p", "ruxoned", "--no-run",
                                 "--message-format=json"], cwd=ROOT, text=True)
        # Cargo also builds the program itself, in any order, for the tests in tests/.
        binary = next(m["executable"] for m in map(json.loads, build.splitlines())
                      if m.get("executable") and m["target"]["name"] == "ruxoned"
                      and m["profile"]["test"])
        sp.run(["dbus-run-session", "--", sys.executable, __file__, binary], check=True)
    else:
        for backend in ("ruxone", "ruxone_c"):
            for limited in (False, True):
                run(sys.argv[1], backend, limited)
