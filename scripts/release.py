#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Prepare and check releases. git-cliff (cliff.toml, needs Node.js) writes the
changelog from the commits; scripts/release.toml lists every place that holds
the version.

  scripts/release.py check               versions and CHANGELOG.md fit together
  scripts/release.py next                next version, proposed from the commits
  scripts/release.py prepare [VERSION]   set the version, write the changelog section
  scripts/release.py changes             what the changelog would say about the commits so far
  scripts/release.py commits RANGE       check commit messages, for example main..HEAD
  scripts/release.py pending             version that is prepared but not tagged, or nothing
  scripts/release.py notes VERSION       text of the GitHub release
  scripts/release.py collect IN OUT      release files and SHA256SUMS from the build's downloads

ruxone, ruxone-c, ruxone-us and ruxone-apps have the same copy of this file. Its
tests are in ruxone-us (scripts/tests/test_release.py), so change it there first.
"""

import datetime
import hashlib
import os
import re
import shlex
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(os.environ.get("RELEASE_ROOT") or Path(__file__).resolve().parent.parent)
VERSION = re.compile(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)")
HEADING = re.compile(r"^## (.*)$", re.M)
CLIFF = shlex.split(os.environ.get("GIT_CLIFF") or "npx --yes git-cliff@2.14.2")
SUBJECT = re.compile(r"(feat|fix|docs|test|refactor|perf|build|ci|chore|style|revert)(\([a-z0-9-]+\))?!?: .+")
TRAILER = re.compile(r"(Hardware|Changelog):.*", re.I)
ANY_TRAILER = re.compile(r"([A-Za-z][A-Za-z0-9-]*|BREAKING CHANGE)(: | #).+")
ENTRY = re.compile(r"- (\*\*Breaking:\*\* )?(.*)( \[[0-9a-f]{7}\])")
MARKUP = re.compile(r"(\(?)(@\w[\w/-]*|https?://\S+?|\S*[<>*_\[\]\\]\S*?)(?=[.,;:)]*(?:\s|$))")
UP_TO = re.compile(r"\s*<!-- commits up to ([0-9a-f]{40}) -->")
RELEASED = re.compile(rf"({VERSION.pattern}) \((\d{{4}}-\d\d-\d\d)\)")


class Problem(Exception):
    pass


def key(version):
    if not VERSION.fullmatch(version):
        raise Problem(f"{version!r} is not a version like 0.2.0")
    return tuple(map(int, version.split(".")))


def git(*args):
    return subprocess.run(["git", "-C", str(ROOT), *args], check=True, capture_output=True, text=True).stdout


def config():
    return tomllib.loads((ROOT / "scripts/release.toml").read_text())


def matches(place):
    text = (ROOT / place["path"]).read_text()
    found = list(re.finditer(place["pattern"], text, re.M))
    if len(found) != place.get("count", 1):
        raise Problem(f"{place['path']}: {place['pattern']!r} matches {len(found)} times, not {place.get('count', 1)}")
    return text, found


def replace(place, value):
    text, found = matches(place)
    for m in reversed(found):
        text = text[: m.start(1)] + value + text[m.end(1) :]
    (ROOT / place["path"]).write_text(text)


def current():
    """The version, which every listed place has to agree on."""
    seen = {}
    for place in config()["version"]:
        for m in matches(place)[1]:
            seen.setdefault(m[1], []).append(place["path"])
    if len(seen) != 1:
        raise Problem("versions differ: " + "; ".join(f"{v} in {', '.join(p)}" for v, p in seen.items()))
    version = next(iter(seen))
    key(version)
    return version


def changelog(text=None):
    """[(version or None for Unreleased, body)], newest first."""
    if text is None:
        text = (ROOT / "CHANGELOG.md").read_text()
    heads = list(HEADING.finditer(text))
    sections = []
    for i, head in enumerate(heads):
        body = text[head.end() : heads[i + 1].start() if i + 1 < len(heads) else len(text)].strip()
        if head[1] == "Unreleased" and i == 0:
            sections.append((None, body))
            continue
        m = RELEASED.fullmatch(head[1])
        if not m:
            raise Problem(f'CHANGELOG.md: "## {head[1]}" is neither "## Unreleased" at the top nor "## 0.2.0 (2026-12-31)"')
        datetime.date.fromisoformat(m[5])
        if not body:
            raise Problem(f"CHANGELOG.md: {m[1]} has no entries")
        sections.append((m[1], body))
    versions = [key(v) for v, _ in sections if v]
    if versions != sorted(set(versions), reverse=True):
        raise Problem("CHANGELOG.md: the newest version comes first, each one once")
    return sections


def tagged(version):
    return bool(git("tag", "--list", f"v{version}").strip())


def last_tag():
    tags = [t[1:] for t in git("tag", "--merged", "HEAD", "--list", "v*").split() if VERSION.fullmatch(t[1:])]
    return max(tags, key=key) if tags else None


def cliff(span, *args):
    # A merge can have a title like a commit's: "fix: the light (#9)".
    merges = [f"--skip-commit={commit}" for commit in git("rev-list", "--merges", span).split()]
    command = [*CLIFF, "--config", "cliff.toml", *merges, *args]
    run = subprocess.run(command, cwd=ROOT, capture_output=True, text=True)
    if run.returncode:
        raise Problem(f"git-cliff: {run.stderr.strip()}")
    return run.stdout.strip()


def plain(text):
    """Text of a commit for Markdown: what could be markup, a link or the name
    of a GitHub user is set as code."""
    parts = text.split("`")
    if len(parts) % 2 == 0:
        return "`" + text.replace("`", "'") + "`"
    return "`".join(part if i % 2 else MARKUP.sub(r"\1`\2`", part) for i, part in enumerate(parts))


def changes(since=None):
    """The commits since the last release. Before the first one: since cliff.toml
    is here; CHANGELOG.md says by hand, under Unreleased, what came before."""
    if not since:
        last = last_tag()
        since = f"v{last}" if last else git("log", "--diff-filter=A", "--format=%H", "--", "cliff.toml").split()[-1]
    lines = cliff(f"{since}..HEAD", f"{since}..HEAD").splitlines()
    return "\n".join(f"- {m[1] or ''}{plain(m[2])}{m[3]}" if (m := ENTRY.fullmatch(line)) else line for line in lines)


def known(commit):
    return not subprocess.run(["git", "-C", str(ROOT), "cat-file", "-e", commit], capture_output=True).returncode


def commits(span):
    base, _, head = span.partition("..")
    which = [span]
    if re.fullmatch(r"[0-9a-f]{40}", base) and not known(base):
        # GitHub sends zeros for a new branch, and the lost commit after a force push.
        print(f"{base} is not here; only the last commit is checked", file=sys.stderr)
        which = ["-1", head]
    wrong = []
    for entry in git("log", "--no-merges", "--format=%h%x1f%B%x1e", *which).split("\x1e")[:-1]:
        commit, message = entry.strip("\n").split("\x1f")
        subject, *body = [line.rstrip() for line in message.splitlines()] or [""]
        if not SUBJECT.fullmatch(subject):
            wrong.append(f'{commit} "{subject}": not a Conventional Commit, such as "fix(session): keep the light"')
        if body and body[0]:
            wrong.append(f'{commit} "{subject}": needs an empty line after the first line')
        seen = []
        trailers = False  # Does this paragraph consist of trailers?
        for before, line in zip(["", *body], body):
            if not before:
                trailers = bool(ANY_TRAILER.fullmatch(line))
            if not (m := TRAILER.fullmatch(line)):
                continue
            if not re.fullmatch(r"Hardware: (unverified|none|tested .+)|Changelog: skip", line):
                wrong.append(f'{commit} "{line}": write "Hardware: unverified", "Hardware: none", '
                             '"Hardware: tested on a Series S" or "Changelog: skip"')
            elif not trailers:
                wrong.append(f'{commit} "{line}": needs an empty line before it')
            elif m[1] in seen:
                wrong.append(f'{commit} "{line}": more than one "{m[1]}:" line')
            seen.append(m[1])
    if wrong:
        raise Problem("\n".join(wrong))
    return "ok: commit messages"


def check():
    version = current()
    for place in config().get("date", []):
        matches(place)
    released = [v for v, _ in changelog() if v]
    if released and released[0] != version:
        raise Problem(f"the files say {version}, but CHANGELOG.md {released[0]}")
    if (last := last_tag()) in released:
        if changelog()[0][0] is None:
            raise Problem('CHANGELOG.md: it is written from the commits now; remove "## Unreleased"')
        # A branch from before the release can merge its text into it.
        then = dict(changelog(git("show", f"v{last}:CHANGELOG.md")))
        for old, body in changelog():
            if old and key(old) <= key(last) and then.get(old) != body:
                raise Problem(f"CHANGELOG.md: the section of {old} changed after its release. New entries come "
                              "from the commits; correct old notes on the GitHub release page")
    return version


def propose():
    version = current()
    if not (last := last_tag()):
        return version
    return cliff(f"v{last}..HEAD", "--bumped-version").removeprefix("v")


def prepare(version=None):
    old = check()
    waiting = untagged()
    if waiting:
        raise Problem(f"{waiting} is prepared but has no tag yet; let its release finish first")
    version = version or propose()
    if key(version) < key(old) or tagged(version):
        raise Problem(f"{version} is not newer than {old}")
    sections = changelog()
    first = sections[0][1] if sections and sections[0][0] is None else ""
    body = "\n\n".join(filter(None, (first, changes())))
    if not body:
        raise Problem("no feature or fix since the last release")
    # So that notes() can tell which commits were merged later.
    body += f"\n\n<!-- commits up to {git('rev-parse', 'HEAD').strip()} -->"
    today = datetime.datetime.now(datetime.timezone.utc)
    for place in config()["version"]:
        replace(place, version)
    for place in config().get("date", []):
        replace(place, today.strftime(place["format"]))
    path = ROOT / "CHANGELOG.md"
    text = path.read_text()
    heads = [m.start() for m in HEADING.finditer(text)][1 if sections and sections[0][0] is None else 0 :]
    old_text = text[heads[0] :] if heads else ""
    path.write_text(f"# Changelog\n\n## {version} ({today:%Y-%m-%d})\n\n{body}\n" + (f"\n{old_text}" if old_text else ""))
    check()
    return version


def untagged():
    """The newest version in CHANGELOG.md if it has no tag."""
    versions = [v for v, _ in changelog() if v]
    return versions[0] if versions and not tagged(versions[0]) else ""


def pending():
    version = untagged()
    if version and changelog()[0][0] is None:
        print(f'::warning::{version} was not released, and CHANGELOG.md has "Unreleased" text above it. '
              f"Move it into {version}.", file=sys.stderr)
        return ""
    return version


def notes(version):
    body = dict(changelog()).get(version)
    if not body:
        raise Problem(f"CHANGELOG.md has no section for {version}")
    if not tagged(version):
        # Merged after the release pull request was made: in the release, but
        # not in its changelog section.
        mark = UP_TO.search(body)
        lines = changes(mark and mark[1]).splitlines()
        late = [line for line in lines if (m := ENTRY.fullmatch(line)) and m[3] not in body]
        if late:
            body += "\n\n### Also in this release\n\n" + "\n".join(late)
        if last_tag() and key(wanted := propose()) > key(version):
            print(f"::warning::The commits call for {wanted}, not {version}. Some were probably merged after "
                  "Prepare release ran.", file=sys.stderr)
    body = UP_TO.sub("", body)
    page = config()["tested"]
    if repo := os.environ.get("GITHUB_REPOSITORY"):
        page = f"[{page}](https://github.com/{repo}/blob/v{version}/{page})"
    return (
        f"{body}\n\n**Hardware-unverified** means: not tried on real hardware yet. {page} lists what was tested.\n\n"
        "Check the downloads with `sha256sum --ignore-missing -c SHA256SUMS`. They contain no Microsoft firmware."
    )


def collect(source, out):
    source, out = Path(source), Path(out)
    out.mkdir(parents=True, exist_ok=True)
    if any(out.iterdir()):
        raise Problem(f"{out} is not empty")
    for name in config()["publish"]:
        files = sorted(p for p in (source / name).rglob("*") if p.is_file())
        if not files:
            raise Problem(f"the build left no {name}")
        for file in files:
            # Debian and Ubuntu packages have the same file name.
            target = out / (f"{file.stem}_{name}.deb" if file.suffix == ".deb" else file.name)
            if target.exists():
                raise Problem(f"two files are called {target.name}")
            shutil.copyfile(file, target)
    sums = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in sorted(out.iterdir())]
    (out / "SHA256SUMS").write_text("".join(sums))
    return "".join(sums).rstrip()


def main(args):
    commands = {
        "check": (check, 0, 0),
        "next": (propose, 0, 0),
        "prepare": (prepare, 0, 1),
        "changes": (changes, 0, 0),
        "commits": (commits, 1, 1),
        "pending": (pending, 0, 0),
        "notes": (notes, 1, 1),
        "collect": (collect, 2, 2),
    }
    command, least, most = commands.get(args[0] if args else "", (None, 0, 0))
    if not command or not least <= len(args) - 1 <= most:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        print(command(*args[1:]))
    except (Problem, OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"FAIL: {error}", getattr(error, "stderr", None) or "", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
