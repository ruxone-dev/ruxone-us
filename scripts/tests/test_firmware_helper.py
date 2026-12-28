# SPDX-License-Identifier: GPL-2.0-or-later
"""Runs of scripts/firmware-helper.sh as ruxone-firmware@.service does, but in
one account and with a stub download: no network, no Microsoft firmware."""

import hashlib
import os
import re
import shutil
import stat
import subprocess
import tempfile
import unittest

SCRIPTS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
IMAGE = b"stub firmware image"
TABLE = "02fe xone_dongle_02fe.bin FW_ACC_00U.bin {} https://example.invalid/a.cab"


class FirmwareHelper(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = tmp.name
        for name in ("bin", "firmware", "stage"):
            os.mkdir(self.path(name))
        self.log = self.path("calls")
        self.stub("curl", 'echo "curl" >>"$CALLS"\n'
                  '[[ -z ${CURL_FAILS:-} ]] || exit "$CURL_FAILS"\n'
                  'while (($#)); do [[ $1 == --output ]] && { : >"$2"; break; }; shift; done')
        self.stub("bsdtar", f"printf %s {IMAGE.decode()!r}")
        self.write_fetcher(hashlib.sha256(IMAGE).hexdigest())
        text = self.read(os.path.join(SCRIPTS, "firmware-helper.sh")).decode()
        for name, value in (("fetcher", self.path("fetcher")), ("limit", "2"),
                            ("firmware_dir", self.path("firmware"))):
            text, n = re.subn(rf"(?m)^{name}=.*$", lambda _, v=value, k=name: f"{k}={v}", text)
            self.assertEqual(n, 1)
        self.write(self.path("helper"), text)
        self.dest = self.path("firmware", "xone_dongle_02fe.bin")
        self.staged = self.path("stage", "xone_dongle_02fe.bin")

    def path(self, *parts):
        return os.path.join(self.root, *parts)

    @staticmethod
    def read(path):
        with open(path, "rb") as f:
            return f.read()

    @staticmethod
    def write(path, text):
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(path, 0o755)

    def stub(self, name, body):
        self.write(self.path("bin", name), "#!/usr/bin/env bash\n" + body + "\n")

    def write_fetcher(self, sha):
        text = self.read(os.path.join(SCRIPTS, "fetch-firmware.sh")).decode()
        text, n = re.subn(r"(cat <<'DIGESTS'\n).*?(\nDIGESTS\n)",
                          lambda m: m.group(1) + TABLE.format(sha) + m.group(2), text, flags=re.S)
        self.assertEqual(n, 1)
        self.write(self.path("fetcher"), text)

    def step(self, step, request="", **env):
        env = dict(os.environ, PATH=self.path("bin") + os.pathsep + os.environ["PATH"],
                   CALLS=self.log, RUNTIME_DIRECTORY=self.path("stage"), **env)
        r = subprocess.run([self.path("helper"), step], env=env, input=request,
                           capture_output=True, text=True, check=False, timeout=30)
        return r.returncode, r.stdout

    def downloads(self):
        return self.read(self.log).count(b"curl") if os.path.exists(self.log) else 0

    def firmware_dir(self):
        return os.listdir(self.path("firmware"))

    def test_fetches_then_installs(self):
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.firmware_dir(), [], "the first step installs nothing")
        self.assertEqual(self.step("install"), (0, "ok\n"))
        self.assertEqual(self.read(self.dest), IMAGE)
        self.assertEqual(stat.S_IMODE(os.stat(self.dest).st_mode), 0o644)
        self.assertEqual(self.firmware_dir(), ["xone_dongle_02fe.bin"])

    def test_a_file_that_is_there_is_kept(self):
        self.write(self.dest, IMAGE.decode())
        os.chmod(self.dest, 0o644)
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.step("install"), (0, "ok\n"))
        self.write(self.dest, "someone's own file")
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.step("install"), (1, "error exists\n"))
        self.assertEqual(self.read(self.dest), b"someone's own file")
        self.assertEqual(self.downloads(), 0)

    def test_the_right_file_becomes_readable(self):
        self.write(self.dest, IMAGE.decode())
        os.chmod(self.dest, 0o600)
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.step("install"), (0, "ok\n"))
        self.assertEqual(stat.S_IMODE(os.stat(self.dest).st_mode), 0o644)

    @unittest.skipIf(os.geteuid() == 0, "root reads every file")
    def test_a_file_root_cannot_read_has_to_go(self):
        self.write(self.dest, IMAGE.decode())
        os.chmod(self.dest, 0)
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.step("install"), (1, "error exists\n"))
        self.assertEqual(self.downloads(), 0)

    def test_a_stalled_download_is_a_failed_one(self):
        self.stub("curl", "exec sleep 20")
        self.assertEqual(self.step("fetch", "02fe\n"), (1, "error download\n"))
        self.assertEqual(os.listdir(self.path("stage")), [])

    def test_a_second_signal_does_not_stop_the_cleaning_up(self):
        self.stub("rm", f'kill -TERM $$ $PPID\nexec {shutil.which("rm")} "$@"')
        self.assertEqual(self.step("fetch", "02fe\n", CURL_FAILS="22"), (1, "error download\n"))
        self.assertEqual(os.listdir(self.path("stage")), [])
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.step("install"), (0, "ok\n"))
        self.assertEqual(os.listdir(self.path("firmware")), ["xone_dongle_02fe.bin"])

    def test_a_dangling_link_is_not_followed(self):
        os.symlink(self.path("elsewhere"), self.dest)
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.assertEqual(self.step("install"), (1, "error exists\n"))
        self.assertFalse(os.path.exists(self.path("elsewhere")))

    def test_failures_have_their_own_word(self):
        self.assertEqual(self.step("fetch", "02fe\n", CURL_FAILS="6"), (1, "error download\n"))
        self.assertEqual(self.step("fetch", "02e6\n"), (1, "error setup\n"))
        self.write_fetcher("0" * 64)
        self.assertEqual(self.step("fetch", "02fe\n"), (1, "error mismatch\n"))
        self.assertEqual(self.firmware_dir(), [])

    def test_only_a_product_id_is_a_request(self):
        for request in ("", "\n", "02FE\n", "02f\n", "02fe1\n", "../a\n", "-rf \n"):
            self.assertEqual(self.step("fetch", request), (1, "error request\n"), request)
        self.assertEqual(self.downloads(), 0)

    def test_root_trusts_nothing_from_the_first_step(self):
        secret = self.path("secret")
        self.write(secret, "secret")
        for target in (secret, "/dev/zero"):
            self.write(self.path("stage", "pid"), "02fe\n")
            os.symlink(target, self.staged)
            self.assertEqual(self.step("install"), (1, "error mismatch\n"), target)
            os.remove(self.staged)
            self.assertEqual(self.firmware_dir(), [])
        self.write(self.path("stage", "pid"), "../..\n")
        self.assertEqual(self.step("install"), (1, "error request\n"))
        self.write(self.path("stage", "pid"), "02fe\n")
        self.assertEqual(self.step("install"), (1, "error write\n"), "no file")
        self.assertEqual(self.firmware_dir(), [])
        os.remove(self.path("stage", "pid"))
        os.mkfifo(self.path("stage", "pid"))
        self.assertEqual(self.step("install"), (1, "error request\n"), "nobody writes")
        self.assertEqual(self.downloads(), 0, "root never downloads")

    def test_root_does_not_download_a_file_that_disappears(self):
        self.assertEqual(self.step("fetch", "02fe\n"), (0, ""))
        self.stub("ln", '"$REAL_LN" "$@" && rm -- "${@: -1}"')
        self.assertEqual(self.step("install", REAL_LN=shutil.which("ln")), (1, "error write\n"))
        self.assertEqual(self.firmware_dir(), [])
        self.assertEqual(self.downloads(), 1, "only the first step")

    def test_both_units_have_the_same_steps_and_sandbox(self):
        units = os.path.join(SCRIPTS, "..", "data", "systemd")
        differ = ("Restart", "Standard")
        service = []
        for name in ("ruxone-firmware@.service", "ruxone-firmware-download@.service"):
            text = self.read(os.path.join(units, name)).decode()
            lines = text.split("[Service]\n")[1].splitlines()
            service.append([x for x in lines if x and not x.startswith(("#", *differ))])
        self.assertIn("CapabilityBoundingSet=", service[0])
        self.assertEqual(service[0], service[1])

    def test_by_hand_it_only_points_to_the_fetcher(self):
        self.assertEqual(self.step("--help")[0], 2)


if __name__ == "__main__":
    unittest.main()
