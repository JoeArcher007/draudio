"""Work folders for the scripts here, which delete theirs before and after a run, and the test
data's albums they use."""

import os
import re
import shutil
import sys
import tomllib
from pathlib import Path

MARKER = ".draudio-test-work"
PROJECT = Path(__file__).resolve().parents[2]
ALBUMS = "draudio-tests.toml"


def test_albums(folder):
    """Which albums of the test data each script uses, from the draudio-tests.toml in `folder` or
    the nearest folder above it, so that the project never names them (docs/SPEC.md §8). Returns
    the folder it's in, which its paths are relative to, and what it says."""
    folder = Path(folder).resolve()
    for place in (folder, *folder.parents):
        if (place / ALBUMS).is_file():
            with open(place / ALBUMS, "rb") as file:
                return place, tomllib.load(file)
    sys.exit(f"no {ALBUMS} in {folder} or above it: it says which of the test data's albums each "
             "check uses (docs/SPEC.md §8)")


def draudio():
    """The draudio to test: $DRAUDIO_BIN, as a build for release is tested in other systems'
    containers, or else this project's release build."""
    return os.environ.get("DRAUDIO_BIN") or str(PROJECT / "target/release/draudio")


def rsgain():
    """The rsgain to measure with: $DRAUDIO_RSGAIN, or else `rsgain` on $PATH."""
    return os.environ.get("DRAUDIO_RSGAIN") or shutil.which("rsgain") or "rsgain"


def mounts_under(path):
    """What's mounted at or inside `path`, as {mount point: mount ID}, from /proc/self/mountinfo. A
    mount that's replaced gets a new ID, so comparing two of these shows that too."""
    path = Path(path).resolve()
    found = {}
    with open("/proc/self/mountinfo", "rb") as info:
        for line in info:
            fields = line.split()
            # Spaces and the like in a mount point are written as octal escapes, \040 and so on.
            point = re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m.group(1), 8)]), fields[4])
            point = Path(os.fsdecode(point))
            if point == path or path in point.parents:
                found[point] = int(fields[0])
    return found


def fresh(path):
    """An empty folder at `path`. One that holds anything, and wasn't made here, is refused, so that
    a wrong argument can't delete real files. So is one with anything mounted inside it, which
    deleting would reach into."""
    path = Path(path).resolve()
    if path.exists() and not (path / MARKER).exists() and any(path.iterdir()):
        sys.exit(f"refusing to work in {path}: it isn't empty, and work folders get deleted")
    mounted = sorted(map(str, mounts_under(path)))
    if mounted:
        sys.exit(f"refusing to delete {path}: something is mounted inside it, which deleting would "
                 f"reach into: {', '.join(mounted)}")
    shutil.rmtree(path, ignore_errors=True)
    path.mkdir(parents=True)
    (path / MARKER).touch()
    return path
