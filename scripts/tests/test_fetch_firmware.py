# SPDX-License-Identifier: GPL-2.0-or-later
"""Dry runs of scripts/fetch-firmware.sh with stub curl and bsdtar.

The digest table is swapped for one entry whose hash is that of a stub
image, so every path runs without the network or Microsoft firmware.
"""

import hashlib
import os
import re
import stat
import subprocess
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "fetch-firmware.sh")
IMAGE = b"stub firmware image"
SHA = hashlib.sha256(IMAGE).hexdigest()


class FetchFirmware(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = self.tmp.name
        self.bin = os.path.join(root, "bin")
        self.out = os.path.join(root, "out")
        self.log = os.path.join(root, "calls")
        os.mkdir(self.bin)
        self.stub("curl", 'echo "curl $*" >>"$CALLS"\n'
                  'while (($#)); do [[ $1 == --output ]] && { : >"$2"; break; }; shift; done')
        self.stub("bsdtar", f'echo "bsdtar $*" >>"$CALLS"\nprintf %s {IMAGE.decode()!r}')
        with open(SCRIPT, encoding="utf-8") as f:
            self.text = f.read()
        self.table = "02fe xone_dongle_02fe.bin FW_ACC_00U.bin {sha} https://example.invalid/a.cab"
        self.write_script(self.text, self.table.format(sha=SHA))

    def write_script(self, text, table):
        new, n = re.subn(r"(cat <<'DIGESTS'\n).*?(\nDIGESTS\n)",
                         lambda m: m.group(1) + table + m.group(2), text, flags=re.S)
        self.assertEqual(n, 1)
        self.script = os.path.join(self.tmp.name, "fetch-firmware.sh")
        with open(self.script, "w", encoding="utf-8") as f:
            f.write(new)

    def stub(self, name, body):
        path = os.path.join(self.bin, name)
        with open(path, "w", encoding="utf-8") as f:
            f.write("#!/usr/bin/env bash\n" + body + "\n")
        os.chmod(path, 0o755)

    def run_fetch(self, *args):
        env = dict(os.environ, PATH=self.bin + os.pathsep + os.environ["PATH"], CALLS=self.log)
        return subprocess.run(["bash", self.script, *args], env=env,
                              capture_output=True, text=True, check=False)

    def calls(self):
        if not os.path.exists(self.log):
            return []
        with open(self.log, encoding="utf-8") as f:
            return f.read().splitlines()

    def test_fetches_verifies_and_then_reuses(self):
        r = self.run_fetch("--accept-terms", "--pid", "02fe", "--output", self.out)
        self.assertEqual(r.returncode, 0, r.stderr)
        dest = os.path.join(self.out, "xone_dongle_02fe.bin")
        with open(dest, "rb") as f:
            self.assertEqual(f.read(), IMAGE)
        self.assertEqual(stat.S_IMODE(os.stat(dest).st_mode), 0o644)
        self.assertEqual(len(self.calls()), 2)
        self.assertIn("--proto =https", self.calls()[0])
        self.assertEqual(os.listdir(self.out), ["xone_dongle_02fe.bin"])
        # The dry run: an existing good image is verified, nothing is fetched.
        r = self.run_fetch("--accept-terms", "--pid", "02fe", "--output", self.out)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("Verified existing firmware", r.stdout)
        self.assertEqual(len(self.calls()), 2)

    def test_refuses_a_wrong_existing_file_and_a_symlink(self):
        os.mkdir(self.out)
        dest = os.path.join(self.out, "xone_dongle_02fe.bin")
        with open(dest, "wb") as f:
            f.write(b"other")
        r = self.run_fetch("--accept-terms", "--pid", "02fe", "--output", self.out)
        self.assertEqual(r.returncode, 1)
        self.assertIn("not the expected firmware", r.stderr)
        os.remove(dest)
        os.symlink("/dev/null", dest)
        r = self.run_fetch("--accept-terms", "--pid", "02fe", "--output", self.out)
        self.assertEqual(r.returncode, 1)
        self.assertIn("symlink", r.stderr)
        self.assertEqual(self.calls(), [])

    def test_mismatch_leaves_nothing(self):
        self.write_script(self.text, self.table.format(sha="0" * 64))
        r = self.run_fetch("--accept-terms", "--pid", "02fe", "--output", self.out)
        self.assertEqual(r.returncode, 1)
        self.assertIn("checksum mismatch", r.stderr)
        self.assertEqual(os.listdir(self.out), [])

    def test_unknown_and_malformed_entries(self):
        for pid in ("02e6", "02f", ".*", "02fe 1"):
            r = self.run_fetch("--accept-terms", "--pid", pid, "--output", self.out)
            self.assertEqual(r.returncode, 2, pid)
            self.assertIn("Unsupported PID", r.stderr)
        good = self.table.format(sha=SHA)
        for table in (self.table.format(sha="xyz"),
                      good.replace("xone_dongle_02fe.bin", "../xone_dongle_02fe.bin"),
                      good.replace("FW_ACC_00U.bin", "../x"),
                      good.replace("https://", "http://"),
                      good + " extra",
                      good + "\n" + good):
            self.write_script(self.text, table)
            r = self.run_fetch("--accept-terms", "--pid", "02fe", "--output", self.out)
            self.assertEqual(r.returncode, 2, table)
            self.assertIn("Malformed", r.stderr)
        self.assertEqual(self.calls(), [])

    def test_terms_help_and_list(self):
        r = self.run_fetch("--pid", "02fe")
        self.assertEqual(r.returncode, 2)
        self.assertIn("Terms of Use", r.stderr)
        r = subprocess.run(["bash", SCRIPT, "--help"], capture_output=True, text=True, check=True)
        self.assertIn("--pid 02e6|02f9|02fe|091e", r.stdout)
        # --list names connected receivers, else every one in the table.
        r = subprocess.run(["bash", SCRIPT, "--list"], capture_output=True, text=True, check=True)
        pids = r.stdout.split()
        self.assertTrue(pids)
        self.assertTrue(set(pids) <= {"02e6", "02f9", "02fe", "091e"}, pids)


if __name__ == "__main__":
    unittest.main()
