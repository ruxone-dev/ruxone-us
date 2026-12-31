# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import shutil
import subprocess
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "service-setup.sh")
# Each prints its command line; is-active answers from the environment.
STUB = '''#!/bin/sh
echo "+ ${0##*/} $*" >>"$LOG"
[ "${0##*/}" != systemd-tmpfiles ] || cat >>"$LOG"
case "$*" in
  *is-active*) exit "${FAKE_ACTIVE:-3}" ;;
  --showconfig) printf '%b' "${FAKE_CONFIG-}"; exit 0 ;;
esac
exit "${FAKE_STATUS:-0}"
'''


SERVICES = ("ruxone-us", "ruxoned", "ruxone-pads")


class ServiceSetup(unittest.TestCase):
    """The script with its absolute paths moved below a temporary folder."""

    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.root = root.name
        self.make("run/systemd/system/")
        self.make("sys/bus/usb/devices/")
        self.log = os.path.join(self.root, "log")
        for name in ("systemctl", "systemd-sysusers", "systemd-tmpfiles", "busctl", "udevadm", "modprobe", "chown", "chmod"):
            os.chmod(self.make("bin/" + name, STUB), 0o755)
        with open(SCRIPT) as f:
            text = f.read()
        for top in ("/usr/bin/", "/run/systemd", "/sys/class/", "/sys/bus/", "/dev/uinput", "/dev/uhid", "/dev/bus/", "/dev/input/"):
            self.assertIn(top, text)
            text = text.replace(top, self.root + top)
        self.script = self.make("service-setup", text)

    def make(self, name, text=""):
        path = os.path.join(self.root, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if not name.endswith("/"):
            with open(path, "w") as f:
                f.write(text)
        return path

    def receiver(self, product="02fe"):
        for name, value in (("idVendor", "045e"), ("idProduct", product), ("busnum", "3"), ("devnum", "7")):
            self.make("sys/bus/usb/devices/3-1/" + name, value + "\n")

    def run_script(self, *args, **env):
        open(self.log, "w").close()
        environ = {"PATH": os.path.join(self.root, "bin") + ":/usr/bin:/bin", "LOG": self.log, **env}
        result = subprocess.run([shutil.which("sh"), self.script, *args], env=environ, capture_output=True, text=True, check=False)
        self.stdout = result.stdout
        with open(self.log) as f:
            # Only a question, asked for the hint.
            return result.returncode, f.read().replace("+ modprobe --showconfig\n", ""), result.stderr

    def test_usage(self):
        for args in ((), ("install",), ("install", "other"), ("purge", "ruxoned")):
            self.assertEqual(self.run_script(*args)[:2], (2, ""))

    def test_does_nothing_without_systemd(self):
        os.rmdir(os.path.join(self.root, "run/systemd/system"))
        self.receiver()
        for action in ("install", "remove"):
            self.assertEqual(self.run_script(action, "ruxone-us"), (0, "", ""))

    def test_does_nothing_while_the_service_runs(self):
        self.receiver()
        self.make("sys/class/ruxone/rx0/pairing")
        for service in SERVICES:
            _, out, _ = self.run_script("install", service, FAKE_ACTIVE="0")
            self.assertEqual(out, f"+ systemctl --quiet is-active {service}.service\n")

    def test_the_account_comes_before_the_rules(self):
        for service in SERVICES:
            _, out, _ = self.run_script("install", service)
            account = "ruxone-pads" if service == "ruxone-pads" else "ruxone-us"
            self.assertIn(f"+ systemd-sysusers /usr/lib/sysusers.d/{account}.conf\n", out)
            order = [out.index(word) for word in ("sysusers", "daemon-reload", "ReloadConfig", "--reload", "trigger")]
            self.assertEqual(order, sorted(order))
            self.assertNotIn("systemctl --no-block start", out)

    def test_ruxone_us_takes_a_receiver_that_is_there(self):
        self.receiver()
        _, out, _ = self.run_script("install", "ruxone-us")
        self.assertIn("--attr-match=idProduct=02fe --settle", out)
        self.assertTrue(out.endswith("+ systemctl --no-block start ruxone-us.service\n"))

    def test_ruxoned_takes_receivers_of_either_module(self):
        self.make("sys/class/ruxone/rx0/pairing")
        self.make("sys/class/ruxone/rx0gip1/serial")
        self.make("sys/class/ruxone_c/rx0/pairing")
        _, out, _ = self.run_script("install", "ruxoned")
        for module in ("ruxone", "ruxone_c"):
            self.assertIn(f"--parent-match={self.root}/sys/class/{module}/rx0 --subsystem-match=ruxone", out)
        self.assertNotIn("rx0gip1", out)
        for line in out.splitlines():
            self.assertTrue("subsystem-match=input" not in line or "--parent-match=" in line, line)
        self.assertTrue(out.endswith("+ systemctl --no-block start ruxoned.service\n"))

    def test_ruxone_pads_takes_controllers_on_a_cable(self):
        self.make("sys/bus/usb/drivers/xpad/1-2:1.0/input/input7/event7")
        self.make("sys/bus/usb/drivers/xpad/module/version")
        self.receiver()
        _, out, _ = self.run_script("install", "ruxone-pads")
        parent = self.root + "/sys/bus/usb/drivers/xpad/1-2:1.0"
        self.assertTrue(out.endswith(f"+ udevadm trigger --action=add --parent-match={parent} --subsystem-match=input --settle\n"
                                     "+ systemctl --no-block start ruxone-pads.service\n"), out)
        self.assertEqual(out.count("parent-match"), 1)
        self.assertNotIn("idVendor", out)

    def test_says_how_to_switch_the_wifi_driver_off(self):
        for config in ("", "blacklist mt76x2\\nblacklist mt76x2u_x\\n", "alias usb:v045Ep02FEd* mt76x2u\\n"):
            for active in ("0", "3"):
                self.run_script("install", "ruxone-us", FAKE_CONFIG=config, FAKE_ACTIVE=active)
                self.assertIn("echo 'blacklist mt76x2u' | sudo tee", self.stdout, config)

    def test_says_it_without_modprobe_too(self):
        os.remove(os.path.join(self.root, "bin/modprobe"))
        for tool in ("cat", "grep"):
            os.symlink(shutil.which(tool), os.path.join(self.root, "bin", tool))
        code, _, _ = self.run_script("install", "ruxone-us", PATH=os.path.join(self.root, "bin"))
        self.assertEqual(code, 0)
        self.assertIn("mt76x2u", self.stdout)

    def test_no_hint_when_it_is_off_or_does_not_matter(self):
        for line in ("blacklist mt76x2u", "install mt76x2u /bin/false", "install mt76x2u /usr/bin/true"):
            self.run_script("install", "ruxone-us", FAKE_CONFIG="options x y=1\\n" + line + "\\n")
            self.assertEqual(self.stdout, "", line)
        for args in (("install", "ruxoned"), ("remove", "ruxone-us"), ("remove", "ruxoned"),
                     ("install", "ruxone-pads"), ("remove", "ruxone-pads")):
            self.run_script(*args)
            self.assertEqual(self.stdout, "", args)

    def test_a_fault_does_not_fail_the_installation(self):
        self.receiver()
        for action in ("install", "remove"):
            code, _, err = self.run_script(action, "ruxone-us", FAKE_STATUS="1")
            self.assertEqual(code, 0)
            self.assertIn("systemctl", err)

    def test_remove_stops_both_units(self):
        for service in ("ruxone-us", "ruxoned"):
            _, out, _ = self.run_script("remove", service)
            self.assertIn(f"+ systemctl stop {service}.service\n", out)
            self.assertIn("+ systemctl stop ruxone-firmware.socket\n", out)

    def test_remove_revokes_uhid_only_for_the_userspace_driver(self):
        _, out, _ = self.run_script("remove", "ruxone-us")
        self.assertIn(f"+ systemd-tmpfiles --create -\na+ {self.root}/dev/uhid - - - - g:ruxone-us:---\n", out)
        self.assertLess(out.index("stop ruxone-us.service"), out.index("systemd-tmpfiles"))
        _, out, _ = self.run_script("remove", "ruxoned")
        self.assertNotIn("/dev/uhid", out)

    def test_remove_takes_the_access_to_uinput_back(self):
        for service in SERVICES:
            _, out, _ = self.run_script("remove", service)
            self.assertTrue(out.endswith(f"+ systemd-tmpfiles --create -\na+ {self.root}/dev/uinput - - - - g:ruxone-us:---\n"), out)

    def test_remove_leaves_what_the_other_service_uses(self):
        for service, other in (("ruxone-us", "ruxoned"), ("ruxoned", "ruxone-usd")):
            program = self.make("usr/bin/" + other)
            _, out, _ = self.run_script("remove", service)
            expected = f"+ systemctl stop {service}.service\n"
            if service == "ruxone-us":
                expected += f"+ systemd-tmpfiles --create -\na+ {self.root}/dev/uhid - - - - g:ruxone-us:---\n"
            self.assertEqual(out, expected)
            os.remove(program)

    def test_ruxone_pads_and_a_receivers_service_leave_each_other_alone(self):
        pads = self.make("usr/bin/ruxone-pads")
        for service in ("ruxone-us", "ruxoned"):
            _, out, _ = self.run_script("remove", service)
            # The firmware is of no use to ruxone-pads.
            self.assertIn("+ systemctl stop ruxone-firmware.socket\n", out)
            self.assertNotIn("/dev/uinput", out)
        os.remove(pads)
        for other in ("ruxone-usd", "ruxoned"):
            program = self.make("usr/bin/" + other)
            self.assertEqual(self.run_script("remove", "ruxone-pads")[1],
                             "+ systemctl stop ruxone-pads.service\n+ udevadm settle --timeout=10\n")
            os.remove(program)


if __name__ == "__main__":
    unittest.main()
