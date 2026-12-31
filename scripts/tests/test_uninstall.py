# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import subprocess
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "uninstall.sh")

# Read-only commands the script asks; each stub answers from an environment
# variable so a test can pretend a package, an account or xone is present.
STUBS = {
    "systemctl": 'case "$*" in *LoadState*) echo "${FAKE_LOAD_STATE:-loaded}" ;; esac; exit 0',
    "systemd-tmpfiles": "exit 0",
    "getent": 'case " $FAKE_ENTRIES " in *" $1:$2 "*) exit 0 ;; esac; exit 2',
    "modinfo": 'exit "${FAKE_XONE:-1}"',
    # FAKE_OWNED: "path=package ..." for the files a package owns.
    "pacman": 'for e in $FAKE_OWNED; do [ "${e%%=*}" = "$3" ] && echo "${e#*=}" && exit 0; done; exit 1',
    "dpkg-query": "exit 1",
    "rpm": "exit 1",
    "udevadm": "exit 0",
    "busctl": "exit 0",
    "sudo": "exit 0",
}


class Uninstall(unittest.TestCase):
    def setUp(self):
        self.bin = tempfile.TemporaryDirectory()
        self.addCleanup(self.bin.cleanup)
        for name, body in STUBS.items():
            path = os.path.join(self.bin.name, name)
            with open(path, "w") as f:
                f.write("#!/bin/sh\n" + body + "\n")
            os.chmod(path, 0o755)
        self.root = tempfile.TemporaryDirectory()
        self.addCleanup(self.root.cleanup)
        self.firmware = os.path.join(self.root.name, "firmware")
        self.ruxoned = os.path.join(self.root.name, "ruxoned")
        self.pads = os.path.join(self.root.name, "ruxone-pads")
        os.makedirs(os.path.join(self.root.name, "sys", "bus", "usb", "devices"))
        os.makedirs(self.firmware)

    def run_script(self, *args, **env):
        for name in getattr(self, "files", ()):
            open(os.path.join(self.firmware, name), "w").close()
        environ = {"PATH": self.bin.name + ":/usr/bin:/bin", "FAKE_OWNED": "",
                   "RUXONE_US_TEST_SYSFS": os.path.join(self.root.name, "sys"),
                   "RUXONE_US_TEST_FIRMWARE_DIR": self.firmware,
                   "RUXONE_US_TEST_MODULES_DIR": os.path.join(self.root.name, "modules"),
                   "RUXONE_US_TEST_RUXONED": self.ruxoned,
                   "RUXONE_US_TEST_PADS": self.pads}
        environ.update(env)
        result = subprocess.run(["bash", SCRIPT, "--dry-run", *args], env=environ,
                                capture_output=True, text=True, check=False)
        return result.returncode, result.stdout, result.stderr

    def test_keeps_state_by_default(self):
        code, out, _ = self.run_script()
        self.assertEqual(code, 0)
        self.assertIn("+ make --no-print-directory uninstall DESTDIR=", out)
        self.assertIn("+ systemctl daemon-reload", out)
        self.assertNotIn("rm -rf", out)
        self.assertNotIn("userdel", out)
        self.assertNotIn("xone_dongle", out)
        self.assertIn("+ systemctl stop ruxone-us.service", out)
        self.assertLess(out.index("systemctl stop ruxone-us.service"), out.index("make"))
        self.assertIn("+ systemctl stop ruxone-firmware.socket", out)

    def test_skips_stopping_an_unknown_unit(self):
        _, out, _ = self.run_script(FAKE_LOAD_STATE="not-found")
        self.assertNotIn("systemctl stop", out)

    def test_revokes_uhid_before_removing_the_service_account(self):
        _, out, _ = self.run_script("--purge", FAKE_ENTRIES="passwd:ruxone-us group:ruxone-us")
        self.assertIn("+ systemd-tmpfiles --create -", out)
        self.assertLess(out.index("stop ruxone-us.service"), out.index("systemd-tmpfiles"))
        self.assertLess(out.index("systemd-tmpfiles"), out.index("userdel"))

    def test_purge_removes_state_and_account(self):
        _, out, _ = self.run_script("--purge", FAKE_ENTRIES="passwd:ruxone-us group:ruxone-us")
        self.assertIn("+ rm -rf -- /var/lib/ruxone-us /etc/ruxone-us", out)
        self.assertIn("+ userdel ruxone-us", out)
        for service in ("ruxoned", "ruxone-pads"):
            self.assertLess(out.index(f"systemctl stop {service}.service"), out.index("rm -rf"))
        self.assertIn("+ groupdel ruxone-us", out)

    def test_takes_the_access_to_uinput_back(self):
        account = "passwd:ruxone-us group:ruxone-us"
        _, out, _ = self.run_script("--purge", FAKE_ENTRIES=account)
        # The first call is for /dev/uhid.
        self.assertEqual(out.count("systemd-tmpfiles --create"), 2)
        self.assertLess(out.index("make"), out.rindex("systemd-tmpfiles --create"))
        self.assertLess(out.rindex("systemd-tmpfiles --create"), out.index("userdel"))
        self.assertNotIn("systemd-tmpfiles", self.run_script()[1])
        open(self.ruxoned, "w").close()
        self.assertEqual(self.run_script(FAKE_ENTRIES=account)[1].count("systemd-tmpfiles --create"), 1)

    def test_purge_without_account(self):
        code, out, _ = self.run_script("--purge")
        self.assertEqual(code, 0)
        self.assertNotIn("userdel", out)
        self.assertNotIn("groupdel", out)

    def test_keeps_firmware_for_xone(self):
        code, out, err = self.run_script("--firmware", FAKE_XONE="0")
        self.assertEqual(code, 0)
        self.assertNotIn("xone_dongle", out)
        self.assertIn("kernel module xone_dongle", err)

    def test_keeps_firmware_for_a_loaded_kernel_module(self):
        self.files = ["xone_dongle_02fe.bin"]
        os.makedirs(os.path.join(self.root.name, "sys", "module", "ruxone_c"))
        _, out, err = self.run_script("--firmware")
        self.assertNotIn("xone_dongle_02fe", out)
        self.assertIn("kernel module ruxone_c", err)

    def test_removes_firmware(self):
        self.files = ["xone_dongle_02fe.bin", "xone_dongle_02e6.bin", "other.bin"]
        code, out, _ = self.run_script("--firmware")
        self.assertEqual(code, 0)
        self.assertIn("+ rm -f -- " + self.firmware + "/xone_dongle_02fe.bin", out)
        self.assertIn("+ rm -f -- " + self.firmware + "/xone_dongle_02e6.bin", out)
        self.assertNotIn("other.bin", out)

    def test_keeps_firmware_a_package_owns(self):
        self.files = ["xone_dongle_02fe.bin"]
        owned = self.firmware + "/xone_dongle_02fe.bin"
        code, out, err = self.run_script("--firmware", FAKE_OWNED=owned + "=fw-pkg")
        self.assertEqual(code, 0)
        self.assertNotIn("xone_dongle_02fe", out)
        self.assertIn("belongs to the package fw-pkg", err)

    def test_purge_keeps_the_state_and_account_ruxoned_uses(self):
        open(self.ruxoned, "w").close()
        code, out, err = self.run_script("--purge", FAKE_ENTRIES="passwd:ruxone-us group:ruxone-us")
        self.assertEqual(code, 0)
        self.assertIn("+ rm -rf -- /etc/ruxone-us", out)
        self.assertNotIn("/var/lib/ruxone-us", out)
        self.assertNotIn("userdel", out)
        self.assertNotIn("groupdel", out)
        self.assertNotIn("stop ruxone-firmware.socket", out)
        self.assertNotIn("stop ruxoned.service", out)
        self.assertIn("ruxoned", err)

    def test_purge_keeps_the_state_and_account_ruxone_pads_uses(self):
        open(self.pads, "w").close()
        _, out, err = self.run_script("--purge", FAKE_ENTRIES="passwd:ruxone-us group:ruxone-us")
        for text in ("/var/lib/ruxone-us", "userdel", "groupdel", "stop ruxone-pads.service", "/dev/uinput"):
            self.assertNotIn(text, out)
        # It has no use for the firmware.
        self.assertIn("stop ruxone-firmware.socket", out)
        self.assertIn("ruxone-pads", err)

    def test_make_leaves_what_ruxoned_uses(self):
        shared = ["usr/share/dbus-1/system.d/org.ruxone.Manager1.conf",
                  "usr/share/polkit-1/actions/org.ruxone.policy",
                  "usr/bin/ruxone-us-fetch-firmware", "usr/bin/ruxone-us-firmware-helper",
                  "usr/lib/systemd/system/ruxone-firmware.socket",
                  "usr/lib/systemd/system/ruxone-firmware@.service",
                  "usr/lib/sysusers.d/ruxone-us.conf",
                  "usr/lib/ruxone-us/uinput-access.conf"]
        repo = os.path.join(os.path.dirname(SCRIPT), "..")
        for service in (True, False):
            with tempfile.TemporaryDirectory() as dest:
                for name in [*shared, "usr/bin/ruxone-usd", *["usr/bin/ruxoned"] * service]:
                    path = os.path.join(dest, name)
                    os.makedirs(os.path.dirname(path), exist_ok=True)
                    open(path, "w").close()
                subprocess.run(["make", "-C", repo, "uninstall", "DESTDIR=" + dest],
                               check=True, capture_output=True)
                self.assertFalse(os.path.exists(os.path.join(dest, "usr/bin/ruxone-usd")))
                for name in shared:
                    self.assertEqual(os.path.exists(os.path.join(dest, name)), service, name)

    def test_refuses_a_package_install(self):
        code, out, err = self.run_script(FAKE_OWNED="/usr/bin/ruxone-usd=ruxone-us")
        self.assertEqual(code, 1)
        self.assertIn("package ruxone-us", err)
        self.assertEqual(out, "")

    def test_rejects_unknown_options(self):
        code, _, _ = self.run_script("--everything")
        self.assertEqual(code, 2)


if __name__ == "__main__":
    unittest.main()
