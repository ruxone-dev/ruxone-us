#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Guided hardware test for ruxone-us. Writes a report to post as a GitHub issue.

It needs the installed, running service (docs/testing.md), Python 3.9+ and
systemd's busctl. Run it as your normal user. It changes nothing on the system:
it reads status over D-Bus, reads the controllers' input events, and asks the
service to pair, rumble or switch off a controller. It sends nothing anywhere.
"""

import argparse
import datetime
import json
import os
import platform
import re
import select
import struct
import subprocess
import sys
import termios
import time

NAME = "org.ruxone.Manager1"
ROOT = "/org/ruxone/Manager1"
RECEIVER = NAME + ".Receiver"
CONTROLLER = NAME + ".Controller"
RECEIVERS = {
    "02fe": "slim Xbox Wireless Adapter",
    "02e6": "original Xbox Wireless Adapter",
    "02f9": "built-in receiver",
    "091e": "built-in receiver (Surface)",
}
PASS, FAIL, SKIP = "pass", "FAIL", "not tested"

EV_KEY, EV_ABS = 1, 3
EVENT = struct.Struct("llHHi")
# Label, event type, code, and the test an event value must pass.
CONTROLS = [
    ("A button", EV_KEY, 0x130, lambda v: v == 1),
    ("B button", EV_KEY, 0x131, lambda v: v == 1),
    ("X button", EV_KEY, 0x133, lambda v: v == 1),
    ("Y button", EV_KEY, 0x134, lambda v: v == 1),
    ("left bumper", EV_KEY, 0x136, lambda v: v == 1),
    ("right bumper", EV_KEY, 0x137, lambda v: v == 1),
    ("left trigger, fully", EV_ABS, 0x02, lambda v: v > 900),
    ("right trigger, fully", EV_ABS, 0x05, lambda v: v > 900),
    ("left stick to the left", EV_ABS, 0x00, lambda v: v < -24000),
    ("left stick to the right", EV_ABS, 0x00, lambda v: v > 24000),
    ("left stick up", EV_ABS, 0x01, lambda v: v < -24000),
    ("left stick down", EV_ABS, 0x01, lambda v: v > 24000),
    ("left stick click", EV_KEY, 0x13D, lambda v: v == 1),
    ("right stick to the left", EV_ABS, 0x03, lambda v: v < -24000),
    ("right stick to the right", EV_ABS, 0x03, lambda v: v > 24000),
    ("right stick up", EV_ABS, 0x04, lambda v: v < -24000),
    ("right stick down", EV_ABS, 0x04, lambda v: v > 24000),
    ("right stick click", EV_KEY, 0x13E, lambda v: v == 1),
    ("D-pad left", EV_ABS, 0x10, lambda v: v == -1),
    ("D-pad right", EV_ABS, 0x10, lambda v: v == 1),
    ("D-pad up", EV_ABS, 0x11, lambda v: v == -1),
    ("D-pad down", EV_ABS, 0x11, lambda v: v == 1),
    ("View button (two squares)", EV_KEY, 0x13A, lambda v: v == 1),
    ("Menu button (three lines)", EV_KEY, 0x13B, lambda v: v == 1),
    ("Guide button (Xbox logo), short press", EV_KEY, 0x13C, lambda v: v == 1),
    ("Share button (Series X|S only)", EV_KEY, 0xA7, lambda v: v == 1),
]


class BusError(Exception):
    pass


class Bus:
    """org.ruxone.Manager1 through busctl."""

    @staticmethod
    def _run(args):
        try:
            done = subprocess.run(
                ["busctl", "--system", "--json=short", *args],
                capture_output=True, text=True, timeout=120, check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as e:
            raise BusError(str(e)) from e
        if done.returncode:
            raise BusError(done.stderr.strip() or "busctl failed")
        return done.stdout

    def objects(self):
        """{path: {interface: {property: value}}}"""
        out = self._run(["call", "--auto-start=no", NAME, ROOT,
                         "org.freedesktop.DBus.ObjectManager", "GetManagedObjects"])
        raw = json.loads(out)["data"][0]
        return {
            path: {i: {k: v["data"] for k, v in props.items()} for i, props in ifaces.items()}
            for path, ifaces in raw.items()
        }

    def version(self):
        out = self._run(["get-property", "--auto-start=no", NAME, ROOT, NAME, "BackendVersion"])
        return json.loads(out)["data"]

    def call(self, path, interface, method, *args):
        self._run(["call", "--auto-start=no", NAME, path, interface, method, *args])


def scrub(text):
    """Remove what must not be public: MAC addresses, long IDs, home folders."""
    text = re.sub(r"\b[0-9A-Fa-f]{2}([:-][0-9A-Fa-f]{2}){5}\b", "<mac>", text)
    text = re.sub(r"\b[0-9A-Fa-f]{32}\b", "<id>", text)
    text = re.sub(r"\b\d{12,}\b", "<number>", text)
    text = re.sub(r"/home/[^/\s]+", "/home/<user>", text)
    return text


def usb_receivers(root="/sys/bus/usb/devices"):
    """[(product ID, kernel driver on interface 0 or 'none')]"""
    found = []
    try:
        entries = sorted(os.listdir(root))
    except OSError:
        return found
    for entry in entries:
        try:
            with open(f"{root}/{entry}/idVendor", encoding="ascii") as f:
                vendor = f.read().strip()
            with open(f"{root}/{entry}/idProduct", encoding="ascii") as f:
                product = f.read().strip()
        except OSError:
            continue
        if vendor == "045e" and product in RECEIVERS:
            try:
                driver = os.path.basename(os.readlink(f"{root}/{entry}:1.0/driver"))
            except OSError:
                driver = "none"
            found.append((product, driver))
    return found


def os_name():
    try:
        with open("/etc/os-release", encoding="utf-8") as f:
            for line in f:
                if line.startswith("PRETTY_NAME="):
                    return line.split("=", 1)[1].strip().strip('"')
    except OSError:
        pass
    return "unknown"


def source_commit():
    here = os.path.dirname(os.path.abspath(__file__))
    try:
        done = subprocess.run(["git", "-C", here, "rev-parse", "--short=12", "HEAD"],
                              capture_output=True, text=True, timeout=10, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return ""
    return done.stdout.strip() if done.returncode == 0 else ""


def service_log():
    """Recent service messages; they hold no addresses. May need privileges."""
    try:
        done = subprocess.run(
            ["journalctl", "-b", "-u", "ruxone-us.service", "-o", "cat", "-n", "400", "--no-pager"],
            capture_output=True, text=True, timeout=20, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return ""
    noise = (" load: ", "survey channel ")
    lines = [l for l in done.stdout.splitlines() if not any(n in l for n in noise)]
    return scrub("\n".join(lines[-40:])) or "(not readable; needs journal access)"


class Tty:
    """What the tester sees and types."""

    def say(self, text=""):
        print(text, flush=True)

    def ask(self, prompt):
        self._flush()
        return input(prompt)

    @staticmethod
    def _flush():
        """Forget keys typed before the question."""
        try:
            termios.tcflush(sys.stdin, termios.TCIFLUSH)
        except (termios.error, OSError, ValueError):
            pass

    def poll_line(self, fds, timeout):
        """(readable fds, whether Enter was pressed)"""
        ready, _, _ = select.select([*fds, sys.stdin], [], [], timeout)
        entered = sys.stdin in ready
        if entered and not sys.stdin.readline():
            raise EOFError
        return [f for f in ready if f is not sys.stdin], entered


class Tester:
    def __init__(self, bus, tty, control_seconds=15):
        self.bus = bus
        self.tty = tty
        self.control_seconds = control_seconds
        self.results = []  # (section, check, result, note)
        self.env = []  # (name, value)
        self.receiver = {}
        self.log = ""
        self.comment = ""
        self.stopped = ""

    def add(self, section, check, result, note=""):
        note = scrub(note).replace("|", "/").replace("\n", " ")
        self.results.append((section, check, result, note))
        self.tty.say(f"  -> {check}: {result}" + (f" ({note})" if note else ""))

    def yes_no(self, section, check, question):
        """True, False, or None when skipped."""
        while True:
            answer = self.tty.ask(f"{question} [y/n/s=skip] ").strip().lower()
            if answer in ("y", "yes"):
                self.add(section, check, PASS)
                return True
            if answer in ("n", "no"):
                self.add(section, check, FAIL, self.tty.ask("What happened instead? "))
                return False
            if answer in ("s", "skip"):
                self.add(section, check, SKIP)
                return None

    def wanted(self, question):
        while True:
            answer = self.tty.ask(f"{question} [y/n] ").strip().lower()
            if answer in ("y", "yes", "n", "no"):
                return answer[0] == "y"

    def snapshot(self):
        """(receiver properties, {path: controller properties}); empty without the service."""
        try:
            objects = self.bus.objects()
        except BusError:
            return {}, {}
        receiver, controllers = {}, {}
        for path, ifaces in objects.items():
            receiver = ifaces.get(RECEIVER, receiver)
            if CONTROLLER in ifaces:
                controllers[path] = ifaces[CONTROLLER]
        return receiver, controllers

    def connected(self):
        return {p: c for p, c in self.snapshot()[1].items() if c.get("State") == "connected"}

    def wait(self, what, seconds, probe):
        """Poll `probe` until it returns something true; Enter gives up."""
        self.tty.say(f"  waiting up to {seconds} s for {what} (Enter: give up) ...")
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            value = probe()
            if value:
                return value
            if self.tty.poll_line([], min(0.5, max(0, end - time.monotonic())))[1]:
                break
        return probe()

    def call(self, path, interface, method, *args):
        try:
            self.bus.call(path, interface, method, *args)
            return ""
        except BusError as e:
            return str(e)

    # -- sections ---------------------------------------------------------

    def collect(self):
        self.env = [("System", os_name()), ("Kernel", platform.release()),
                    ("Architecture", platform.machine())]
        try:
            self.env.append(("ruxone-us", self.bus.version()))
        except BusError as e:
            self.env.append(("ruxone-us", "service not reachable"))
            self.tty.say(f"The ruxone-us service is not reachable: {e}")
        commit = source_commit()
        if commit:
            self.env.append(("Source checkout of this script", commit))
        usb = usb_receivers()
        self.env.append(("Receivers on USB", ", ".join(
            f"045e:{p} {RECEIVERS[p]} (kernel driver: {d})" for p, d in usb) or "none"))
        self.receiver = self.snapshot()[0]
        if self.receiver:
            self.env.append(("Receiver in use", "{:04x}:{:04x}, state {}, channel {}".format(
                self.receiver.get("VendorId", 0), self.receiver.get("ProductId", 0),
                self.receiver.get("State"), self.receiver.get("Channel"))))
            self.env.append(("Receiver firmware", "{} {}".format(
                self.receiver.get("FirmwareName"), self.receiver.get("FirmwareSha256", "")[:12])))

    def receiver_ready(self):
        section = "Receiver"
        state = self.wait("the receiver to be ready", 30,
                          lambda: self.snapshot()[0].get("State") == "ready")
        if state:
            self.receiver = self.snapshot()[0]
            self.add(section, "Service reaches ready", PASS)
            return True
        receiver = self.snapshot()[0]
        self.add(section, "Service reaches ready", FAIL,
                 f"{receiver.get('State', 'no service')} {receiver.get('StateDetail', '')}".strip())
        self.tty.say("The other tests need a ready receiver. Your report is still useful.\n"
                     "See 'If it does not start' in docs/testing.md.")
        return False

    def connect(self):
        section = "Connection"
        paths = [p for p, i in self._objects().items() if RECEIVER in i]
        if self.wanted("\nTest pairing a controller now? (say n if it is already paired)"):
            before = set(self.connected())
            error = self.call(paths[0], RECEIVER, "StartPairing", "u", "60") if paths else "no receiver"
            if error:
                self.tty.say(f"  Pairing could not be opened here ({error}).\n"
                             "Press the receiver's own button instead.")
            else:
                self.tty.say("Pairing is open for 60 s.")
            self.tty.say("Hold the controller's pair button until its light flashes quickly.")
            if self.wait("the controller", 60, lambda: set(self.connected()) - before):
                self.yes_no(section, "Pairing",
                            "It connected. Did you use its pair button (not only the Xbox button)?")
            else:
                self.add(section, "Pairing", FAIL, "no controller connected")
        self.tty.say("\nSwitch on every controller you want to test (Xbox logo).")
        while True:
            self.tty.ask("Press Enter when all their lights are steady. ")
            controllers = self.connected()
            if self.wanted(f"{len(controllers)} connected. Are these all?"):
                break
        self.add(section, "Controllers connected", PASS if controllers else FAIL,
                 f"{len(controllers)}")
        return controllers

    def _objects(self):
        try:
            return self.bus.objects()
        except BusError:
            return {}

    def controls(self, section, node):
        """Ask for each control and watch the event node for it."""
        try:
            fd = os.open(node, os.O_RDONLY | os.O_NONBLOCK)
        except OSError as e:
            self.add(section, "Input device", FAIL, f"cannot read it: {e.strerror}")
            return
        missed, seen, absent, ended = [], 0, [], "stopped early; "
        try:
            self.tty.say("\nInput. Do what each line says. If nothing happens, wait or press Enter.")
            for label, kind, code, test in CONTROLS:
                self._drain(fd)
                self.tty.say(f"  {label} ...")
                outcome = self._watch(fd, kind, code, test)
                if outcome == "gone":
                    ended = f"input device went away at {label}; "
                    missed.append(label)
                    break
                if outcome == "seen":
                    seen += 1
                elif self.wanted(f"  Nothing seen. Does your controller have this: {label}?"):
                    missed.append(label)
                else:
                    absent.append(label)
            else:
                ended = ""
        finally:
            os.close(fd)
            note = f"{ended}{seen} of {len(CONTROLS)} seen"
            if missed:
                note += "; not seen: " + ", ".join(missed)
            if absent:
                note += "; not on this controller: " + ", ".join(absent)
            result = FAIL if missed else PASS if seen and not ended else SKIP
            self.add(section, "Input", result, note)

    @staticmethod
    def _drain(fd):
        try:
            while os.read(fd, EVENT.size * 64):
                pass
        except OSError:
            pass

    def _watch(self, fd, kind, code, test):
        end = time.monotonic() + self.control_seconds
        while time.monotonic() < end:
            ready, entered = self.tty.poll_line([fd], max(0, end - time.monotonic()))
            if ready:
                try:
                    data = os.read(fd, EVENT.size * 64)
                except BlockingIOError:
                    data = None
                except OSError:
                    return "gone"
                if data == b"":
                    return "gone"
                usable = len(data or b"") // EVENT.size * EVENT.size
                for _, _, k, c, value in EVENT.iter_unpack((data or b"")[:usable]):
                    if (k, c) == (kind, code) and test(value):
                        return "seen"
            if entered:
                return "skipped"
        return "timeout"

    def rumble(self, section, path, others):
        self.tty.ask("\nRumble. Hold the controller and press Enter. ")
        error = self.call(path, CONTROLLER, "TestRumble")
        if error:
            self.add(section, "Rumble", FAIL, error)
            return
        question = "Did it rumble for about half a second?"
        if others:
            question = "Did only THIS controller rumble, for about half a second?"
        self.yes_no(section, "Rumble", question)

    def power(self, section, path):
        if not self.wanted("\nTest switching the controller off and on?"):
            self.add(section, "Switch off and reconnect", SKIP)
            return
        error = self.call(path, CONTROLLER, "Disconnect")
        if error:
            self.add(section, "Switch off by the driver", FAIL, error)
            return
        self.wait("it to switch off", 15, lambda: self._gone(path))
        # A controller that ignored the request is dropped too: only its light tells.
        if not self.yes_no(section, "Switch off by the driver", "Did its light go out?"):
            return
        before = set(self.connected())
        self.tty.say("Now switch it on again with the Xbox button.")
        back = self.wait("it to reconnect", 45, lambda: set(self.connected()) - before)
        self.add(section, "Reconnects", PASS if back else FAIL)

    def _gone(self, path):
        try:
            return path not in self.bus.objects()
        except BusError:
            return False  # no answer is not an answer

    def controller(self, number, path, others):
        props = self.snapshot()[1].get(path)
        section = f"Controller {number}"
        if not props:
            self.add(section, "Connected", FAIL, "it went away")
            return
        usb = f"{props.get('VendorId', 0):04x}:{props.get('ProductId', 0):04x}"
        self.tty.say(f"\n=== {section}: {usb} {props.get('Model')} ===")
        if others:
            self.call(path, CONTROLLER, "TestRumble")
            self.tty.say("(The controller that just rumbled is the one to use now.)")
        model = self.tty.ask("Which model is it? (for example: Elite Series 2, Adaptive; Enter if unsure) ")
        self.env.append((section, scrub(f"{model.strip() or 'model not given'}, {usb}, firmware "
                         f"{props.get('FirmwareVersion')}, battery {props.get('BatteryType')}/"
                         f"{props.get('BatteryLevel')}/{props.get('ChargingState')}")))
        self.yes_no(section, "Battery", f"The driver sees battery type '{props.get('BatteryType')}', "
                    f"level '{props.get('BatteryLevel')}', '{props.get('ChargingState')}'. "
                    "Is that right?")
        node = props.get("InputDevice")
        if node:
            self.controls(section, node)
        else:
            self.add(section, "Input device", FAIL, "none was created")
        self.rumble(section, path, others)
        extra = self.tty.ask("\nOther controls on it (paddles, profile switch, dials, plugged-in "
                             "switches)?\nWhat do they do? (Enter if none) ").strip()
        if extra:
            self.results.append((section, "Other controls", "note",
                                 scrub(extra).replace("|", "/")))
        self.power(section, path)

    def manual(self):
        """Receiver steps that only the tester can do."""
        section = "Receiver"
        self.tty.say("\n=== Receiver restart tests (most useful for an untested receiver) ===")
        if not self.wanted("Do them now? (about 5 minutes)"):
            return
        ready = lambda: self.snapshot()[0].get("State") == "ready"
        steps = [
            ("Warm restart", "In another terminal run:  sudo systemctl restart ruxone-us.service"),
            ("Cold start", "Unplug a USB receiver, wait 5 s, plug it in again.\n"
                           "Built-in receiver: skip this, see 'Cold start' in docs/testing.md."),
            ("Sleep and resume", "Put the PC to sleep. Try to wake it with the Xbox button,\n"
                                 "otherwise wake it as usual. Then come back here."),
        ]
        for check, text in steps:
            self.tty.say(f"\n{check}. {text}")
            since = time.time() * 1e6
            if self.tty.ask("Press Enter when done (s: skip) ").strip().lower().startswith("s"):
                self.add(section, check, SKIP)
                continue
            time.sleep(0 if self.control_seconds < 1 else 3)
            if not self.wait("the receiver to be ready", 60, ready):
                self.add(section, check, FAIL, "receiver not ready again")
                continue
            self.tty.say("Switch the controller on if it is off.")
            # Every step ends the connections: one from before it proves nothing.
            back = self.wait("a controller to reconnect", 60, lambda: any(
                c.get("ConnectedSince", 0) > since for c in self.connected().values()))
            self.add(section, check, PASS if back else FAIL,
                     "" if back else "ready, but no controller reconnected")
            if check == "Sleep and resume":
                answer = self.tty.ask("Did the Xbox button wake the PC? (y/n, Enter: not tried) ")
                if answer.strip():
                    self.add(section, "Xbox button wakes the PC", "note", answer.strip())

    def report(self):
        failed = any(r[2] == FAIL for r in self.results)
        passed = any(r[2] == PASS for r in self.results)
        overall = "problems found" if failed else "all tested checks passed" if passed else "nothing tested"
        if self.stopped:
            overall += f" ({self.stopped})"
        lines = ["### ruxone-us hardware test", "", f"**Result:** {overall}", "",
                 "| | |", "| --- | --- |"]
        lines += [f"| {k} | {scrub(str(v)).replace('|', '/')} |" for k, v in self.env]
        lines += ["", "| Section | Check | Result | Note |", "| --- | --- | --- | --- |"]
        lines += [f"| {s} | {c} | {r} | {n} |" for s, c, r, n in self.results]
        if self.comment:
            lines += ["", "**Comment:** " + scrub(self.comment)]
        if self.log:
            lines += ["", "<details><summary>Service log</summary>", "", "```",
                      self.log.replace("```", "'''"), "```", "", "</details>"]
        lines += ["", f"_hardware_test.py, {datetime.date.today().isoformat()}_", ""]
        return "\n".join(lines)

    def run(self):
        try:
            self.collect()
            for name, value in self.env:
                self.tty.say(f"  {name}: {value}")
            if self.receiver_ready():
                controllers = self.connect()
                for number, path in enumerate(controllers, 1):
                    self.controller(number, path, len(controllers) > 1)
                self.manual()
            self.comment = self.tty.ask("\nAnything else we should know? (Enter: no) ").strip()
        except (KeyboardInterrupt, EOFError):
            self.stopped = "stopped early"
            self.tty.say("\nStopped. The report holds what was tested so far.")
        except Exception as e:  # never lose a tester's results
            self.stopped = f"the test script failed: {type(e).__name__}"
            self.add("Script", "Runs to the end", FAIL, f"{type(e).__name__}: {e}")
        if any(r[2] == FAIL for r in self.results):
            self.log = service_log()


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--info", action="store_true",
                        help="only print what would be recorded about this system")
    parser.add_argument("--output", metavar="FILE", help="report file (must not exist)")
    options = parser.parse_args()
    tester = Tester(Bus(), Tty())
    if options.info:
        tester.collect()
        print(tester.report())
        return 0
    path = options.output or datetime.datetime.now().strftime("ruxone-report-%Y%m%d-%H%M%S.md")
    if os.geteuid() == 0:
        print("Please run this as your normal user, not with sudo.", file=sys.stderr)
        return 2
    try:
        # Before the test, so that a bad place costs no work.
        file = open(path, "x", encoding="utf-8")
    except OSError as e:
        print(f"Cannot write the report: {e}. Choose a place with --output FILE.", file=sys.stderr)
        return 2
    print("ruxone-us hardware test. Ctrl+C stops it and keeps the results so far.\n")
    tester.run()
    with file:
        file.write(tester.report())
    print(f"\nReport written to {path}\n"
          "1. Read it. Remove anything you do not want public.\n"
          "2. On the project's GitHub page: Issues > New issue > Hardware test report.\n"
          "3. Paste the file's contents into the form.\nThank you!")
    return 0


if __name__ == "__main__":
    sys.exit(main())
