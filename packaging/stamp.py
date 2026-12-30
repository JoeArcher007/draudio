#!/usr/bin/env python3
"""Makes a release commit: one whose version is its own time.

    stamp.py

The version is the release commit's time in UTC, `yyyy.m.dhhmm` (docs/SPEC.md §11): 2027.1.50907
was made on 5 January 2027 at 09:07. A commit can't hold a time it hasn't been made at, so this
takes the minute it is now, writes it into Cargo.toml, Cargo.lock and the AppStream metadata's
releases, commits those three files dated that minute, and tags the commit v2027.1.50907, so the
version reads the same everywhere. It commits as you, to the branch you're on, and doesn't push. The
tree has to have no changes in it, so that nothing else goes in. packaging/release.py then builds it.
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
    """The version of a release committed at `when`. Cargo refuses a number with leading zeros, so the
    month and day have none; the time keeps its own, since the day comes before it."""
    at = time.gmtime(when)
    return f"{at.tm_year}.{at.tm_mon}.{at.tm_mday * 10000 + at.tm_hour * 100 + at.tm_min}"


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
            f'  <releases>\n    <release version="{version}" timestamp="{when}"/>')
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
    version = stamp(PROJECT, when)
    git("commit", "-q", "-m", f"Release {version}", "--", "Cargo.toml", "Cargo.lock", METAINFO,
        GIT_AUTHOR_DATE=f"{when} +0000", GIT_COMMITTER_DATE=f"{when} +0000")
    git("tag", "-a", "-m", f"Release {version}", f"v{version}", GIT_COMMITTER_DATE=f"{when} +0000")
    print(f"Committed release {version}, tagged v{version}. Build it with packaging/release.py")


if __name__ == "__main__":
    main()
