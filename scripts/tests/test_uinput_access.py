# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import re
import shutil
import struct
import subprocess
import tempfile
import unittest

REPO = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..")
SHARED = "/usr/lib/ruxone-us/uinput-access.conf"
OWN = "/usr/lib/ruxone-pads/uinput-access.conf"
RULES = {"72-ruxone-us.rules": SHARED, "72-ruxoned.rules": SHARED, "72-ruxone-pads.rules": OWN}
GROUP = 65534  # Names come from the host, also with --root, so a number.
READ_WRITE = 6
MASK = "mask"


def read(*path):
    with open(os.path.join(REPO, *path)) as f:
        return f.read()


@unittest.skipUnless(shutil.which("systemd-tmpfiles"), "needs systemd-tmpfiles")
class UinputAccess(unittest.TestCase):
    """A plain file takes the place of /dev/uinput."""

    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.root = root.name
        for folder in ("dev", "etc"):
            os.mkdir(os.path.join(self.root, folder))
        self.node = os.path.join(self.root, "dev/uinput")
        with open(self.node, "w"):
            os.chmod(self.node, 0o600)

    def tmpfiles(self, text):
        text = text.replace("g:ruxone-us:", f"g:{GROUP}:")
        result = subprocess.run(["systemd-tmpfiles", "--root=" + self.root, "--create", "-"],
                                input=text, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)

    def give(self):
        self.tmpfiles(read("data/udev/uinput-access.conf"))

    def acl(self):
        """All entries but that of the file's owner, as linux/posix_acl_xattr.h has them."""
        data = os.getxattr(self.node, "system.posix_acl_access")
        single = {0x04: "owning group", 0x10: MASK, 0x20: "others"}
        named = {0x02: "user", 0x08: "group"}
        return {single.get(tag) or (named[tag], number): access
                for tag, access, number in struct.iter_unpack("<HHI", data[4:]) if tag != 0x01}

    def test_the_rules_leave_the_device_with_root(self):
        for name, config in RULES.items():
            lines = [line for line in read("data/udev", name).splitlines() if 'KERNEL=="uinput"' in line]
            self.assertEqual(len(lines), 1, name)
            self.assertIn('OWNER="root"', lines[0])
            self.assertIn(f'RUN+="/usr/bin/systemd-tmpfiles --create {config}"', lines[0])

    def test_gives_access_to_the_service_only(self):
        self.give()
        self.give()
        self.assertEqual(self.acl(), {("group", GROUP): READ_WRITE, MASK: READ_WRITE, "owning group": 0, "others": 0})

    def test_access_returns_after_the_mode_was_set_back(self):
        # As for an event with a rule that sets a mode.
        self.give()
        os.chmod(self.node, 0o600)
        self.assertEqual(self.acl()[MASK], 0)
        self.give()
        self.assertEqual(self.acl()[MASK], READ_WRITE)

    def test_keeps_the_access_of_others(self):
        # As for the desktop's user with Steam's rules.
        self.tmpfiles("a+ /dev/uinput - - - - u:65533:rw\n")
        self.give()
        self.assertEqual(self.acl()[("user", 65533)], READ_WRITE)
        for script in ("service-setup.sh", "uninstall.sh"):
            self.give()
            self.tmpfiles(re.search(r"<<'ACL'\n(.*?)ACL\n", read("scripts", script), re.S).group(1))
            self.assertEqual(self.acl(), {("user", 65533): READ_WRITE, ("group", GROUP): 0, MASK: READ_WRITE,
                                          "owning group": 0, "others": 0})

    def test_keeps_the_access_of_the_owning_group(self):
        # Sunshine and kanata: GROUP=, MODE="0660". udev sets these first.
        os.chmod(self.node, 0o660)
        self.give()
        self.assertEqual(self.acl()["owning group"], READ_WRITE)
        self.tmpfiles("a+ /dev/uinput - - - - g:ruxone-us:---\n")
        self.assertEqual(self.acl()["owning group"], READ_WRITE)

    def test_nothing_touches_the_device_before_udev(self):
        # At boot, tmpfiles.d is read before udev sets the group and the mode.
        with tempfile.TemporaryDirectory() as dest:
            for target in ("install", "install-ruxoned", "install-pads"):
                subprocess.run(["make", "-C", REPO, target, "DESTDIR=" + dest, "AUDIO=no",
                                "DAEMON=" + shutil.which("true"), "RUXONED=" + shutil.which("true"),
                                "PADS=" + shutil.which("true")],
                               check=True, capture_output=True)
            for config in (SHARED, OWN):
                self.assertTrue(os.path.exists(dest + config))
            self.assertFalse(os.path.exists(os.path.join(dest, "usr/lib/tmpfiles.d")))

    def test_no_device_is_no_fault(self):
        os.remove(self.node)
        self.give()
        self.assertFalse(os.path.exists(self.node))


if __name__ == "__main__":
    unittest.main()
