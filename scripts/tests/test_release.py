# SPDX-License-Identifier: GPL-2.0-or-later
"""python3 -m unittest discover scripts/tests"""

import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "release.py"
SETTINGS = """
tested = "docs/compatibility.md"
publish = ["sources", "debian", "ubuntu"]
[[version]]
path = "Cargo.lock"
pattern = '^name = "(?:a|b)"\\nversion = "(.+)"$'
count = 2
[[version]]
path = "spec"
pattern = '^Version: (.+)$'
[[date]]
path = "spec"
pattern = '^\\* (.+) x$'
format = "%a %b %d %Y"
"""
LOCK = 'name = "a"\nversion = "0.1.0"\n\nname = "other"\nversion = "0.1.0"\n\nname = "b"\nversion = "0.1.0"\n'


class Release(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "scripts").mkdir()
        self.write("scripts/release.toml", SETTINGS)
        self.write("Cargo.lock", LOCK)
        self.write("spec", "Version: 0.1.0\n* Fri Dec 04 2026 x\n")
        self.write("CHANGELOG.md", "# Changelog\n\n## Unreleased\n\n- A thing (hardware-unverified).\n")
        shutil.copy(SCRIPT.parent.parent / "cliff.toml", self.root)
        self.git("init", "-q", "-b", "main")
        self.commit("feat: first")

    def write(self, name, text):
        (self.root / name).write_text(text)

    def read(self, name):
        return (self.root / name).read_text()

    def git(self, *args):
        subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false",
             "-c", "tag.gpgsign=false", *args], cwd=self.root, check=True, capture_output=True)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)

    def run_it(self, *args, ok=True):
        env = {**os.environ, "RELEASE_ROOT": str(self.root), "GITHUB_REPOSITORY": "o/r"}
        r = subprocess.run([sys.executable, str(SCRIPT), *args], env=env, capture_output=True, text=True)
        self.assertEqual(r.returncode == 0, ok, r.stderr)
        return (r.stdout if ok else r.stderr).strip()

    def release(self, *args):
        version = self.run_it("prepare", *args)
        self.commit(f"chore: release {version}")
        self.git("tag", f"v{version}")
        return version

    def unreleased(self):
        self.write("CHANGELOG.md", self.read("CHANGELOG.md").replace(
            "# Changelog\n", "# Changelog\n\n## Unreleased\n\n- More.\n", 1))

    def test_first_release(self):
        self.assertEqual(self.run_it("pending"), "")
        self.commit("fix: second\n\nHardware: none")
        self.assertEqual(self.run_it("prepare"), "0.1.0")
        self.assertRegex(self.read("CHANGELOG.md"), r"## 0\.1\.0 \(\d{4}-\d\d-\d\d\)\n")
        self.assertNotIn("Dec 04 2026", self.read("spec"))
        self.assertEqual(self.run_it("pending"), "0.1.0")
        notes = self.run_it("notes", "0.1.0")
        # The text by hand, then what came after cliff.toml.
        self.assertRegex(notes, r"^- A thing \(hardware-unverified\)\.\n\n### Fixes\n\n- Second \[[0-9a-f]{7}\]\n\n\*\*Hardware")
        self.assertIn("https://github.com/o/r/blob/v0.1.0/docs/compatibility.md", notes)
        self.commit("chore: release 0.1.0")
        self.git("tag", "v0.1.0")
        self.assertEqual(self.run_it("pending"), "")

    def test_every_place_but_no_other_crate(self):
        self.release()
        self.commit("feat: more")
        self.assertEqual(self.run_it("prepare"), "0.2.0")
        self.assertEqual(re.findall(r'version = "(.+)"', self.read("Cargo.lock")), ["0.2.0", "0.1.0", "0.2.0"])
        self.assertIn("Version: 0.2.0\n", self.read("spec"))
        self.assertRegex(self.read("CHANGELOG.md"), r"(?s)^# Changelog\n\n## 0\.2\.0 .*More.*\n\n## 0\.1\.0 .*A thing")
        self.assertNotIn("More", self.run_it("notes", "0.1.0"))

    def test_proposed_version(self):
        self.release()
        self.commit("docs: a word")
        self.assertIn("not newer", self.run_it("prepare", ok=False))
        self.assertIn("no feature or fix", self.run_it("prepare", "0.1.1", ok=False))
        self.commit("fix: small")
        self.assertEqual(self.run_it("next"), "0.1.1")
        self.git("tag", "v0.9.0-rc1")
        self.commit("refactor(x)!: changed")
        self.assertEqual(self.run_it("next"), "0.2.0")

    def test_proposed_version_from_1_0(self):
        self.release("1.0.0")
        self.commit("feat: more")
        self.assertEqual(self.run_it("next"), "1.1.0")
        self.commit("fix: x\n\nBREAKING CHANGE: y")
        self.assertEqual(self.run_it("next"), "2.0.0")

    def test_changes(self):
        for message in ("feat(gui): one\n\nText.\n\nHardware: tested on a Series S\nCo-Authored-By: A <a@example.invalid>",
                        "feat: two", "fix: three\n\nHardware: unverified", "fix!: four\n\nHardware: none",
                        "fix: review\n\nChangelog: skip", "ci: six", "Merge branch 'x'"):
            self.commit(message)
        self.assertEqual(re.sub(r" \[[0-9a-f]{7}\]", "", self.run_it("changes")),
                         "### Features\n\n- One (tested on a Series S)\n- Two (hardware-unverified)\n\n"
                         "### Fixes\n\n- Three (hardware-unverified)\n- **Breaking:** Four")

    def test_merged_after_the_pull_request(self):
        self.git("switch", "-q", "-c", "next")
        self.commit("fix: early")
        self.run_it("prepare")
        self.commit("chore: release 0.1.0")
        self.git("switch", "-q", "main")
        self.commit("fix: late")
        self.git("merge", "-q", "--no-ff", "-m", "Merge", "next")
        notes = self.run_it("notes", "0.1.0")
        self.assertRegex(notes, r"Also in this release\n\n- Late \(hardware-unverified\)")
        self.assertEqual(notes.count("Early"), 1)

    def test_commit_messages(self):
        self.commit("feat(a-b)!: x\n\nHardware: tested on a Series S\nChangelog: skip")
        self.git("commit", "-q", "--allow-empty", "-m", "docs: y")
        self.run_it("commits", "HEAD~2..HEAD")
        for message in ("Fix the light", "fix : x", "feat: x\n\nHardware: untested", "fix: x\n\nhardware: none",
                        "fix: x\n\nHardware:", "fix: x\n\nChangelog: no", "fix: x\nHardware: none",
                        "fix: x\n\nText.\nHardware: none", "fix: x\n\nHardware: none\n\nHardware: unverified"):
            with self.subTest(message):
                self.commit(message)
                self.run_it("commits", "HEAD~1..HEAD", ok=False)
        self.commit("fix: x\n\nBREAKING CHANGE: y\nHardware: none")
        self.run_it("commits", "0" * 40 + "..HEAD")
        self.assertIn("nothing..HEAD", self.run_it("commits", "nothing..HEAD", ok=False))

    def test_unusual_messages(self):
        for message, line in (
            ("fix: squashed (#4)\n\nHardware: none\n\n---------\n\nCo-authored-by: A <a@example.invalid>", "Squashed (#4)"),
            ("fix: headings\n\nHardware: none\n\n## Testing\n\nText.", "Headings"),
            ("fix: several\n\nHardware: unverified\n\n* fix: b\n\nHardware: none", "Several (hardware-unverified)"),
            ("fix: take Vec<u8>, *all* and `a_b` (a_c) from @name.\n\nHardware: none",
             "Take `Vec<u8>`, `*all*` and `a_b` (`a_c`) from `@name`."),
            ("fix: see https://example.invalid/x.\n\nHardware: none", "See `https://example.invalid/x`."),
            ("refactor!: drop a method\n\nHardware: none", "**Breaking:** Drop a method"),
            ("ci: x\n\nBREAKING CHANGE: y\nHardware: none", "**Breaking:** X"),
            ("revert: the light\n\nHardware: none", "Reverted: the light"),
        ):
            self.commit(message)
            with self.subTest(message):
                out = self.run_it("changes")
                self.assertRegex(out, "(?m)^- " + re.escape(line) + r" \[[0-9a-f]{7}\]$")
                self.assertNotIn("## Testing", out)

    def test_merge_with_a_title_like_a_commit(self):
        self.release()
        self.git("switch", "-q", "-c", "side")
        self.commit("fix: on side")
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "feat: on side (#9)", "side")
        self.assertEqual(self.run_it("changes").count("n side"), 1)
        self.assertEqual(self.run_it("next"), "0.1.1")

    def test_line_taken_out_of_the_pull_request(self):
        self.commit("fix: one")
        self.commit("fix: two")
        self.run_it("prepare")
        self.write("CHANGELOG.md", re.sub(r"- One.*\n", "", self.read("CHANGELOG.md")))
        self.commit("chore: release 0.1.0")
        notes = self.run_it("notes", "0.1.0")
        self.assertIn("Two", notes)
        self.assertNotIn("One", notes)
        self.assertNotIn("<!--", notes)

    def test_versions_differ(self):
        self.write("spec", self.read("spec").replace("0.1.0", "0.1.1"))
        self.assertIn("versions differ", self.run_it("check", ok=False))

    def test_place_is_gone(self):
        self.write("Cargo.lock", LOCK.replace('"b"', '"c"'))
        self.assertIn("matches 1 times", self.run_it("check", ok=False))

    def test_date_is_gone(self):
        self.write("spec", "Version: 0.1.0\n")
        self.assertIn("matches 0 times", self.run_it("check", ok=False))

    def test_changelog_and_files_differ(self):
        self.release()
        self.write("CHANGELOG.md", self.read("CHANGELOG.md").replace("0.1.0", "0.3.0"))
        self.assertIn("CHANGELOG.md 0.3.0", self.run_it("check", ok=False))

    def test_text_by_hand_after_the_first_release(self):
        self.release()
        self.write("CHANGELOG.md", self.read("CHANGELOG.md") + "- Late.\n")
        self.assertIn("changed after its release", self.run_it("check", ok=False))
        self.git("checkout", "-q", "CHANGELOG.md")
        self.run_it("check")
        self.unreleased()
        self.assertIn("written from the commits", self.run_it("check", ok=False))

    def test_bad_changelog(self):
        for text in ("## 0.1.0 draft\n\n- x\n", "## 0.1.0 (2026-13-01)\n\n- x\n", "## 0.1.0 (2026-12-01)\n",
                     "## 0.1.0 (2026-12-01)\n\n- x\n\n## Unreleased\n\n- y\n",
                     "## 0.1.0 (2026-12-01)\n\n- x\n\n## 0.2.0 (2026-12-01)\n\n- y\n"):
            with self.subTest(text):
                self.write("CHANGELOG.md", "# Changelog\n\n" + text)
                self.run_it("check", ok=False)

    def test_refused_versions(self):
        for version in ("0.0.9", "0.2", "v0.2.0", "0.2.0-rc1", "$(id)"):
            with self.subTest(version):
                self.run_it("prepare", version, ok=False)
        self.release()
        self.commit("feat: more")
        self.run_it("prepare", "0.1.0", ok=False)

    def test_nothing_to_release(self):
        self.write("CHANGELOG.md", "# Changelog\n\n## Unreleased\n")
        self.assertIn("no feature or fix", self.run_it("prepare", ok=False))
        self.assertIn("0.1.0", self.read("spec"))

    def test_release_that_failed(self):
        self.run_it("prepare")
        self.commit("chore: release 0.1.0")
        # A fix: the next push releases it.
        self.commit("fix: the build")
        self.assertEqual(self.run_it("pending"), "0.1.0")
        # Text by hand on top: nothing may be published under the old number.
        self.unreleased()
        self.assertEqual(self.run_it("pending"), "")
        self.assertIn("no tag yet", self.run_it("prepare", "0.2.0", ok=False))

    def test_collect(self):
        for name, file in (("sources", "a.tar.gz"), ("debian", "a_1.deb"), ("ubuntu", "a_1.deb"), ("extra", "no.txt")):
            (self.root / "in" / name).mkdir(parents=True)
            self.write(f"in/{name}/{file}", name)
        out = self.root / "out"
        self.run_it("collect", str(self.root / "in"), str(out))
        self.assertEqual(sorted(os.listdir(out)), ["SHA256SUMS", "a.tar.gz", "a_1_debian.deb", "a_1_ubuntu.deb"])
        subprocess.run(["sha256sum", "-c", "SHA256SUMS"], cwd=out, check=True, capture_output=True)
        self.assertIn("not empty", self.run_it("collect", str(self.root / "in"), str(out), ok=False))
        (self.root / "in/debian/a_1.deb").unlink()
        self.assertIn("left no debian", self.run_it("collect", str(self.root / "in"), str(self.root / "o2"), ok=False))


if __name__ == "__main__":
    unittest.main()
