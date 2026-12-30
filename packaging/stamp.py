#!/usr/bin/env python3
"""Makes a release commit: one whose version is its own time.

    stamp.py

The version is the release commit's time in UTC, `yyyy.mm.ddhhmm` (docs/SPEC.md §11). A commit
can't hold a time it hasn't been made at, so this takes the minute it is now, writes it into
Cargo.toml, Cargo.lock and the AppStream metadata's releases, and commits those three files dated
that minute. It commits as you, to the branch you're on, and neither tags nor pushes. The tree has
to have no changes in it, so that nothing else goes in. packaging/release.py then builds it.
"""

import os
import re
import subprocess
import sys
import time
from pathlib import Path

PROJECT = Path(__file__).resolve().parent.parent
METAINFO = "packaging/desktop/ca.ngwnn.DrAudiofile.metainfo.xml"


def version_at(when):
    """The version of a release committed at `when`, as Cargo takes it, with no leading zeros."""
    at = time.gmtime(when)
    return f"{at.tm_year}.{at.tm_mon}.{at.tm_mday * 10000 + at.tm_hour * 100 + at.tm_min}"


def shown(version):
    """A version as people see it, its zeros back, as src/version.rs has it."""
    year, month, minute = map(int, version.split("."))
    return f"{year}.{month:02}.{minute:06}" if year >= 2026 else version


def replace(path, pattern, new):
    """Puts `new` in place of the one match of `pattern` in `path`."""
    text, count = re.subn(pattern, lambda _: new, path.read_text(), flags=re.MULTILINE)
    if count != 1:
        sys.exit(f"stamp.py: {path} has {count} places for the version, not one")
    path.write_text(text)


def stamp(project, when):
    """Writes the version of a release at `when` into the project, and returns it."""
    version = version_at(when)
    replace(project / "Cargo.toml", r'^version = "[^"]*"$', f'version = "{version}"')
    replace(project / "Cargo.lock", r'^name = "draudio"\nversion = "[^"]*"$', f'name = "draudio"\nversion = "{version}"')
    replace(project / METAINFO, r"^  <releases>$",
            f'  <releases>\n    <release version="{shown(version)}" timestamp="{when}"/>')
    return version


def main():
    if len(sys.argv) > 1:
        sys.exit(__doc__.strip())

    def git(*args, **env):
        return subprocess.run(["git", *args], cwd=PROJECT, check=True, capture_output=True, text=True,
                              env={**os.environ, **env}).stdout.strip()

    if git("status", "--porcelain"):
        sys.exit("stamp.py: the tree has changes in it: commit them first")
    when = int(time.time()) // 60 * 60
    if when <= int(git("log", "-1", "--format=%ct")):
        sys.exit("stamp.py: the last commit was made this minute, or later: try again in a minute")
    version = shown(stamp(PROJECT, when))
    git("commit", "-q", "-m", f"Release {version}", "--", "Cargo.toml", "Cargo.lock", METAINFO,
        GIT_AUTHOR_DATE=f"{when} +0000", GIT_COMMITTER_DATE=f"{when} +0000")
    print(f"Committed release {version}. Build it with packaging/release.py")


if __name__ == "__main__":
    main()
