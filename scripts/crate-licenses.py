#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Print the licence texts of the Rust libraries built into programs of this
workspace. The package recipes put the result into the package.

  scripts/crate-licenses.py PROGRAM_CRATE... > FILE

It reads the library sources that Cargo built from (downloaded or vendored) and
needs no network. A library whose source has no licence text needs one in
scripts/crate-licenses/NAME.txt; without it this fails.

ruxone-us and ruxone-apps have the same copy of this file.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXTRA = Path(__file__).resolve().parent / "crate-licenses"
LICENCE_FILE = re.compile(r"(un)?licen[cs]e|copying|copyright|notice", re.IGNORECASE)
RULE = "=" * 78

INTRO = """\
Licences of the Rust libraries in: {programs}

These programs contain the libraries listed here, each under its own licence.
The licence texts follow the list. Where a library offers a choice ("OR"), all
the texts it comes with are here.

The programs also contain the Rust standard library, copyright The Rust Project
Contributors, under MIT OR Apache-2.0. Parts of it have other licences:
https://github.com/rust-lang/rust/blob/main/COPYRIGHT
"""


def output(*command):
    return subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True).stdout


def licence_files(source):
    return sorted(
        path
        for path in source.rglob("*")
        if LICENCE_FILE.match(path.name) and path.suffix != ".rs" and path.is_file()
    )


def main(programs):
    if not programs or programs[0].startswith("-"):
        sys.exit(__doc__)
    host = re.search(r"^host: (.+)$", output("rustc", "-vV"), re.MULTILINE)[1]
    # What ends up in the programs: no build scripts, macros or test libraries.
    tree = output(
        "cargo", "tree", "--locked", "--offline", "--target", host, "--prefix", "none",
        "--edges", "normal,no-proc-macro", "--format", "{p}",
        *(word for program in programs for word in ("--package", program)),
    )
    used = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    metadata = json.loads(output(
        "cargo", "metadata", "--locked", "--offline", "--filter-platform", host, "--format-version", "1",
    ))

    listed = []
    texts = {}
    missing = []
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        # Without a source it is one of ours.
        if package["source"] is None or (package["name"], "v" + package["version"]) not in used:
            continue
        name = f"{package['name']} {package['version']}"
        listed.append(f"{name}: {package['license'] or 'see its text'}\n  {package['repository'] or ''}".rstrip())
        files = licence_files(Path(package["manifest_path"]).parent)
        extra = EXTRA / f"{package['name']}.txt"
        if not files and extra.is_file():
            files = [extra]
        if not files:
            missing.append(name)
        for path in files:
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            # The same text with other line breaks counts as the same.
            texts.setdefault(" ".join(text.split()), (text, []))[1].append(name)
    if missing:
        sys.exit(f"No licence text in the source of {', '.join(missing)}. Add it as {EXTRA}/NAME.txt.")
    if not listed:
        sys.exit("No libraries found.")

    print(INTRO.format(programs=", ".join(programs)))
    print("\n".join(listed))
    for text, names in texts.values():
        print(f"\n{RULE}\n{', '.join(dict.fromkeys(names))}\n{RULE}\n\n{text}")


if __name__ == "__main__":
    main(sys.argv[1:])
