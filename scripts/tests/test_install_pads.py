# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import shutil
import subprocess
import tempfile
import unittest

REPO = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..")
TRUE = shutil.which("true")


class InstallPads(unittest.TestCase):
    """ruxone-pads stands beside the other services: no file of it is theirs."""

    def make(self, target):
        dest = tempfile.TemporaryDirectory()
        self.addCleanup(dest.cleanup)
        self.run_make(target, dest.name)
        return dest.name, self.files(dest.name)

    def run_make(self, target, dest):
        subprocess.run(["make", "-C", REPO, target, "DESTDIR=" + dest, "AUDIO=no",
                        "DAEMON=" + TRUE, "RUXONED=" + TRUE, "PADS=" + TRUE], check=True, capture_output=True)

    @staticmethod
    def files(dest):
        return {os.path.relpath(os.path.join(folder, name), dest)
                for folder, _, names in os.walk(dest) for name in names}

    def test_no_file_twice(self):
        _, pads = self.make("install-pads")
        self.assertIn("usr/bin/ruxone-pads", pads)
        for target in ("install", "install-ruxoned"):
            self.assertEqual(pads & self.make(target)[1], set())

    def test_uninstall_takes_all_of_it(self):
        dest, _ = self.make("install-pads")
        self.run_make("install", dest)
        both = self.files(dest)
        self.run_make("uninstall-pads", dest)
        self.assertEqual({name for name in both if "pads" in name.lower()} & self.files(dest), set())
        self.assertIn("usr/bin/ruxone-usd", self.files(dest))
        self.assertFalse(os.path.exists(os.path.join(dest, "usr/lib/ruxone-pads")))

    def test_the_account_is_the_same(self):
        # Two different lines for one account make systemd-sysusers complain.
        dest, _ = self.make("install-pads")
        self.run_make("install", dest)
        lines = []
        for name in ("ruxone-us", "ruxone-pads"):
            with open(os.path.join(dest, f"usr/lib/sysusers.d/{name}.conf")) as f:
                lines.append(f.read())
        self.assertEqual(*lines)


if __name__ == "__main__":
    unittest.main()
