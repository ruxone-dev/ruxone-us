# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import hardware_test as ht  # noqa: E402

CONTROLLER_PATH = ht.ROOT + "/receiver0/controller1"


class FakeBus:
    def __init__(self, node="", state="ready"):
        self.node, self.state, self.on, self.calls = node, state, True, []

    def version(self):
        return "0.2.0"

    def objects(self):
        objects = {ht.ROOT + "/receiver0": {ht.RECEIVER: {
            "State": self.state, "StateDetail": "no file", "VendorId": 0x045E,
            "ProductId": 0x02E6, "Channel": 165, "FirmwareName": "f", "FirmwareSha256": "a" * 64}}}
        if self.on:
            objects[CONTROLLER_PATH] = {ht.CONTROLLER: {
                "State": "connected", "VendorId": 0x045E, "ProductId": 0x0B00,
                "Model": "Xbox controller", "FirmwareVersion": "5.11", "InputDevice": self.node,
                "Id": "0123456789abcdef0123456789abcdef", "Name": "private name"}}
        return objects

    def call(self, path, interface, method, *args):
        self.calls.append(method)
        if method == "Disconnect":
            self.on = False


class FakeTty:
    """Answers questions by keyword; feeds one control per prompt."""

    def __init__(self, bus, answers, writer=None, miss=()):
        self.bus, self.answers, self.writer, self.miss = bus, answers, writer, miss
        self.out = []

    def say(self, text=""):
        self.out.append(text)
        if "switch it on again" in text:
            self.bus.on = True
        label = text.strip().removesuffix(" ...")
        for name, kind, code, test in ht.CONTROLS:
            if name == label and self.writer is not None and name not in self.miss:
                value = next(v for v in (1, -1, 1023, 32767, -32768) if test(v))
                os.write(self.writer, ht.EVENT.pack(0, 0, kind, code, value))

    def ask(self, prompt):
        for key, answer in self.answers.items():
            if key in prompt:
                return answer
        return ""

    def poll_line(self, fds, timeout):
        import select
        return select.select(fds, [], [], min(timeout, 0.05))[0] if fds else [], False


ANSWERS = {"Test pairing": "n", "rumble for": "y", "off and on": "y", "Do them now": "n",
           "Are these all": "y", "light go out": "y", "battery type": "y",
           "Does your controller have": "n", "Which model": "Elite | 2", "Other controls": "paddles do nothing"}


class Run(unittest.TestCase):
    def session(self, answers=None, miss=(), state="ready"):
        with tempfile.TemporaryDirectory() as folder:
            fifo = os.path.join(folder, "event")
            os.mkfifo(fifo)
            keep = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
            try:
                bus = FakeBus(fifo, state)
                tty = FakeTty(bus, {**ANSWERS, **(answers or {})}, keep, miss)
                tester = ht.Tester(bus, tty, control_seconds=0.2)
                if state != "ready":
                    tester.wait = lambda _what, _seconds, probe: probe()
                with mock.patch.object(ht, "service_log", return_value="log line"):
                    tester.run()
            finally:
                os.close(keep)
        return tester, bus

    def result(self, tester, check):
        return [(r, n) for _, c, r, n in tester.results if c == check]

    def test_complete_run(self):
        tester, bus = self.session()
        total = len(ht.CONTROLS)
        self.assertEqual(self.result(tester, "Input"), [(ht.PASS, f"{total} of {total} seen")])
        for check in ("Rumble", "Switch off by the driver", "Reconnects", "Service reaches ready"):
            self.assertEqual(self.result(tester, check)[0][0], ht.PASS, check)
        self.assertIn("TestRumble", bus.calls)
        report = tester.report()
        self.assertIn("all tested checks passed", report)
        self.assertIn("045e:02e6", report)
        self.assertIn("Elite / 2, 045e:0b00", report)
        self.assertIn("paddles do nothing", report)
        self.assertNotIn("0123456789abcdef", report)
        self.assertNotIn("private name", report)
        self.assertNotIn("Service log", report)

    def test_missing_control_fails_with_its_name_and_the_log(self):
        tester, _ = self.session({"Does your controller have": "y"}, miss=("Y button",))
        result, note = self.result(tester, "Input")[0]
        self.assertEqual(result, ht.FAIL)
        self.assertIn("not seen: Y button", note)
        self.assertIn("problems found", tester.report())
        self.assertIn("log line", tester.report())

    def test_controller_without_share_passes(self):
        tester, _ = self.session(miss=(ht.CONTROLS[-1][0],))
        result, note = self.result(tester, "Input")[0]
        self.assertEqual(result, ht.PASS)
        self.assertIn("not on this controller: Share", note)

    def test_controller_that_stays_on_fails_and_is_not_called_reconnected(self):
        tester, _ = self.session({"light go out": "n"})
        self.assertEqual(self.result(tester, "Switch off by the driver")[0][0], ht.FAIL)
        self.assertEqual(self.result(tester, "Reconnects"), [])

    def test_silent_service_is_not_a_switched_off_controller(self):
        bus = FakeBus()
        tester = ht.Tester(bus, FakeTty(bus, {}))
        bus.objects = mock.Mock(side_effect=ht.BusError("gone"))
        self.assertFalse(tester._gone(CONTROLLER_PATH))

    def test_stopping_during_input_keeps_what_was_missed(self):
        bus = FakeBus("/dev/null")
        tester = ht.Tester(bus, FakeTty(bus, {"Does your": "y"}))
        tester._drain = lambda fd: None
        tester._watch = mock.Mock(side_effect=["seen", "timeout", KeyboardInterrupt])
        with self.assertRaises(KeyboardInterrupt):
            tester.controls("Controller 1", "/dev/null")
        result, note = self.result(tester, "Input")[0]
        self.assertEqual(result, ht.FAIL)
        self.assertIn("stopped early", note)
        self.assertIn("B button", note)

    def test_an_old_connection_does_not_pass_a_restart(self):
        for since, expected in ((1, ht.FAIL), (9e18, ht.PASS)):
            bus = FakeBus()
            objects = bus.objects()
            objects[CONTROLLER_PATH][ht.CONTROLLER]["ConnectedSince"] = since
            bus.objects = lambda o=objects: o
            tester = ht.Tester(bus, FakeTty(bus, {"Do them now": "y"}), control_seconds=0.2)
            tester.wait = lambda _what, _seconds, probe: probe()
            tester.manual()
            self.assertEqual(self.result(tester, "Warm restart")[0][0], expected)

    def test_a_script_error_still_gives_a_report(self):
        bus = FakeBus()
        tester = ht.Tester(bus, FakeTty(bus, {}))
        tester.connect = mock.Mock(side_effect=ValueError("bad"))
        with mock.patch.object(ht, "service_log", return_value=""):
            tester.run()
        self.assertIn("ValueError: bad", tester.report())

    def test_receiver_that_does_not_start_still_gives_a_report(self):
        tester, bus = self.session(state="no-firmware")
        self.assertEqual(self.result(tester, "Service reaches ready"),
                         [(ht.FAIL, "no-firmware no file")])
        self.assertEqual(bus.calls, [])

    def test_stopping_early_keeps_results(self):
        bus = FakeBus()
        tty = FakeTty(bus, {})
        tty.ask = mock.Mock(side_effect=KeyboardInterrupt)
        tester = ht.Tester(bus, tty)
        tester.run()
        self.assertIn("Service reaches ready", tester.report())


class Privacy(unittest.TestCase):
    def test_scrub(self):
        text = ht.scrub("62:45:BD:01:02:03 0123456789abcdef0123456789ABCDEF "
                        "00000000012345 /home/someone/x 5.23 045e:02fe")
        self.assertEqual(text, "<mac> <id> <number> /home/<user>/x 5.23 045e:02fe")


class Usb(unittest.TestCase):
    def test_receivers_and_their_driver(self):
        with tempfile.TemporaryDirectory() as root:
            for name, product in (("1-1", "02f9"), ("1-2", "02ea")):
                os.mkdir(f"{root}/{name}")
                for file, value in (("idVendor", "045e"), ("idProduct", product)):
                    with open(f"{root}/{name}/{file}", "w", encoding="ascii") as f:
                        f.write(value + "\n")
            self.assertEqual(ht.usb_receivers(root), [("02f9", "none")])
            os.mkdir(f"{root}/1-1:1.0")
            os.symlink("/drivers/xone-dongle", f"{root}/1-1:1.0/driver")
            self.assertEqual(ht.usb_receivers(root), [("02f9", "xone-dongle")])


if __name__ == "__main__":
    unittest.main()
