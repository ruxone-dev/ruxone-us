# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import re
import shlex
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


@unittest.skipUnless(
    all(shutil.which(tool) for tool in ("make", "systemd-tmpfiles", "getfacl", "setfacl")),
    "needs make, systemd-tmpfiles and the acl test tools",
)
class UhidPermissions(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.stage_install()
        self.node = self.root / "dev/uhid"
        self.node.parent.mkdir()
        self.node.touch(mode=0o600)
        (self.root / "etc").mkdir()
        (self.root / "etc/passwd").write_text("root:x:0:0:root:/:/bin/false\n")
        config = self.root / "usr/lib/ruxone-us/uhid-access.conf"
        lines = []
        for line in config.read_text().splitlines():
            # ACL names use host NSS even with --root; use a numeric fixture group.
            line = line.replace("g:ruxone-us:", "g:65534:")
            fields = line.split()
            if fields and fields[0] == "z" and fields[3] == "root":
                # Map root ownership to the test user so no privileges are needed.
                fields[3] = str(os.getuid())
                line = " ".join(fields)
            lines.append(line)
        config.write_text("\n".join(lines) + "\n")

    def stage_install(self):
        subprocess.run(
            ["make", "install", f"DESTDIR={self.root}", f"DAEMON={shutil.which('true')}", "AUDIO=no"],
            cwd=REPO, check=True, capture_output=True,
        )

    def acl(self):
        result = subprocess.run(
            ["getfacl", "--omit-header", "--numeric", str(self.node)],
            check=True, capture_output=True, text=True,
        )
        return set(result.stdout.splitlines()) - {""}

    def apply_rule(self):
        rules = (self.root / "usr/lib/udev/rules.d/72-ruxone-us.rules").read_text()
        commands = [
            shlex.split(command)
            for line in rules.splitlines() if 'KERNEL=="uhid"' in line
            for command in re.findall(r'RUN\+="([^"]+)"', line)
        ]
        self.assertTrue(commands, "UHID initialization must grant the service group access")
        for command in commands:
            config = self.root / command[-1].lstrip("/")
            result = subprocess.run(
                [command[0], f"--root={self.root}", *command[1:-1], str(config)],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_service_access_preserves_existing_group_and_acl(self):
        os.chmod(self.node, 0o660)
        subprocess.run(["setfacl", "-m", "u:65533:r", str(self.node)], check=True)
        before = self.node.stat()
        previous_acl = self.acl()
        self.apply_rule()
        after = self.node.stat()
        self.assertEqual((after.st_uid, after.st_gid), (before.st_uid, before.st_gid))
        self.assertEqual(self.acl(), previous_acl | {"group:65534:rw-"})
        self.apply_rule()
        self.assertEqual(self.acl(), previous_acl | {"group:65534:rw-"})

    def test_private_node_does_not_grant_group_or_world_access(self):
        self.apply_rule()
        acl = self.acl()
        self.assertIn("group:65534:rw-", acl)
        self.assertIn("group::---", acl)
        self.assertIn("other::---", acl)

    def test_service_grant_survives_session_user_acl_removal(self):
        subprocess.run(["setfacl", "-m", "u:65533:rw", str(self.node)], check=True)
        self.apply_rule()
        subprocess.run(["setfacl", "-x", "u:65533", str(self.node)], check=True)
        self.assertIn("group:65534:rw-", self.acl())

    def test_service_access_recovers_after_static_node_mode_reset(self):
        self.apply_rule()
        os.chmod(self.node, 0o600)
        self.apply_rule()
        acl = self.acl()
        self.assertIn("mask::rw-", acl)
        self.assertIn("group:65534:rw-", acl)

    def test_boot_setup_preserves_udev_owning_group_access(self):
        result = subprocess.run(
            ["systemd-tmpfiles", f"--root={self.root}", "--create", "--prefix=/dev/uhid"],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        os.chmod(self.node, 0o660)
        self.apply_rule()
        acl = self.acl()
        self.assertIn("group::rw-", acl)
        self.assertIn("group:65534:rw-", acl)

    def test_missing_uhid_does_not_fail_package_setup(self):
        self.node.unlink()
        self.apply_rule()
        self.assertFalse(self.node.exists())

    def test_source_upgrade_removes_obsolete_boot_configuration(self):
        obsolete = self.root / "usr/lib/tmpfiles.d/ruxone-us.conf"
        obsolete.parent.mkdir(parents=True, exist_ok=True)
        obsolete.write_text("# Superseded UHID boot configuration\n")
        self.stage_install()
        self.assertFalse(obsolete.exists())
        self.assertTrue((self.root / "usr/lib/ruxone-us/uhid-access.conf").is_file())

    def test_removal_revokes_only_the_service_grant(self):
        subprocess.run(["setfacl", "-m", "u:65533:r", str(self.node)], check=True)
        for script in ("service-setup.sh", "uninstall.sh"):
            with self.subTest(script=script):
                self.apply_rule()
                previous_acl = self.acl()
                text = (REPO / "scripts" / script).read_text()
                config = re.search(r"<<'UHID_ACL'\n(.*?)\nUHID_ACL", text, re.S).group(1)
                result = subprocess.run(
                    ["systemd-tmpfiles", f"--root={self.root}", "--create", "-"],
                    input=config.replace("g:ruxone-us:", "g:65534:") + "\n",
                    capture_output=True, text=True, check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                acl = self.acl()
                self.assertEqual(acl, (previous_acl - {"group:65534:rw-"}) | {"group:65534:---"})
                self.assertIn("mask::rw-", acl)

    def test_uninstall_removes_the_acl_configuration(self):
        config = self.root / "usr/lib/ruxone-us/uhid-access.conf"
        self.assertTrue(config.is_file())
        subprocess.run(
            ["make", "uninstall", f"DESTDIR={self.root}"],
            cwd=REPO, check=True, capture_output=True,
        )
        self.assertFalse(config.exists())


if __name__ == "__main__":
    unittest.main()
