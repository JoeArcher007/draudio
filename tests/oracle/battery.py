#!/usr/bin/env python3
"""Every check there is, one after another, on local copies only.

    battery.py TESTDATA WORK [--quick] [--no-terminals] [--binary DRAUDIO]

TESTDATA is the test data folder, which isn't part of the project, and is passed on to cargo's
real-file tests as $DRAUDIO_TESTDATA. Nothing here writes to it: every file's path, size and time are
taken before and after, and have to match. The user's own settings and state folders are compared
the same way. WORK holds a folder for each check, each deleted before and after, and logs/, which is
kept. It has to be empty or made by one of these scripts.

--quick kills a scan 4 times instead of 16. --no-terminals leaves out the real terminals, which need
gnome-shell. --binary tests that draudio, such as a static build for release in another system's
container, rather than building this project: the steps that build or test with cargo are left
out, since they test the code rather than the program.
"""

import hashlib
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

from workdir import fresh

HERE = Path(__file__).resolve().parent
PROJECT = HERE.parent.parent
TIDY = {"DRAUDIO_FORCE_TIDY": "1"}
MOVING = {"DRAUDIO_FORCE_TIDY": "1", "DRAUDIO_TIDY_MOVES_AUDIO": "1"}


def fingerprint(folder):
    """Every file's path, size and time, as one hash. Nothing if the folder isn't there."""
    if not folder.exists():
        return "absent"
    lines = []
    for path in sorted(folder.rglob("*")):
        stat = path.lstat()
        lines.append(f"{path} {stat.st_size} {stat.st_mtime_ns}")
    return hashlib.sha256("\n".join(lines).encode()).hexdigest()[:16]


def main():
    args = sys.argv[1:]
    binary = None
    if "--binary" in args:
        at = args.index("--binary")
        binary = str(Path(args[at + 1]).resolve())
        del args[at:at + 2]
    quick = "--quick" in args
    terminals = "--no-terminals" not in args
    args = [a for a in args if not a.startswith("--")]
    testdata, work = Path(args[0]).resolve(), Path(args[1]).resolve()
    assert not str(work).startswith("/mnt") and not str(testdata).startswith("/mnt"), "local files only"
    assert testdata != work and testdata not in work.parents, "WORK can't be inside the test data"
    work = fresh(work)
    logs = work / "logs"
    logs.mkdir()
    oracle = [sys.executable, "-u"]

    def tool(name, *rest):
        return [*oracle, str(HERE / name), *map(str, rest)]

    def copy(source, name):
        target = work / name
        subprocess.run(["cp", "-r", "--reflink=always", str(source), str(target)], check=True)
        return target

    music = testdata / "music"
    steps = [
        ("build", ["cargo", "build", "--release", "--quiet"], {}),
        ("clippy", ["cargo", "clippy", "--release", "--all-targets", "--quiet", "--", "-D", "warnings"], {}),
        ("unit tests", ["cargo", "test", "--release", "--quiet"], {}),
        ("packaging", tool("packaging_check.py", work / "packaging"), {}),
        ("real music", ["cargo", "test", "--release", "--quiet", "--test", "real_music", "--", "--ignored",
                        "tags_a_real_library_and_changes_nothing_else"], {}),
        ("real music, tidy", ["cargo", "test", "--release", "--quiet", "--test", "real_music", "--", "--ignored",
                              "tags_a_real_library_and_changes_nothing_else"], TIDY),
        ("real music, moving audio", ["cargo", "test", "--release", "--quiet", "--test", "real_music", "--",
                                      "--ignored", "tags_a_real_library_and_changes_nothing_else"], MOVING),
        ("names", tool("names_check.py", work / "names"), {}),
        ("formats", tool("format_check.py", work / "format"), {}),
        ("formats, moving audio", tool("format_check.py", work / "format"), MOVING),
        ("id3", lambda: tool("id3_check.py", "check", testdata / "tag-samples/mp3",
                             copy(testdata / "tag-samples/mp3", "id3")), {}),
        ("id3, tidy", lambda: tool("id3_check.py", "check", testdata / "tag-samples/mp3",
                                   copy(testdata / "tag-samples/mp3", "id3-tidy")), TIDY),
        ("mp4", tool("mp4_check.py", "head", testdata / "tag-samples/m4a", work / "mp4"), {}),
        ("mp4, tidy", tool("mp4_check.py", "head", testdata / "tag-samples/m4a", work / "mp4"), TIDY),
        ("scan", tool("scan_check.py", music, work / "scan"), {}),
        ("sound", tool("sound_check.py", music, work / "sound"), {}),
        ("health", tool("health_check.py", music, work / "health"), {}),
        ("decode", tool("decode_check.py", music, work / "decode", testdata / "packed"), {}),
        ("rip logs", tool("riplog_check.py", testdata, work / "riplogs"), {}),
        ("compare", tool("compare_check.py", testdata, work / "compare"), {}),
        ("cue medic", tool("cue_check.py", testdata, work / "cue"), {}),
        ("safety", tool("safety_check.py", testdata, work / "safety", "--rounds", 4 if quick else 16), {}),
        ("tui", tool("tui_check.py", testdata, work / "tui"), {}),
    ]
    if terminals and shutil.which("gnome-shell"):
        steps.append(("terminals", tool("terminal_check.py", testdata, work / "terminals"), {}))
    if binary:
        built = ("build", "clippy", "unit tests", "packaging", "real music", "formats", "id3", "mp4")
        steps = [(name, command, dict(extra, DRAUDIO_BIN=binary)) for name, command, extra in steps
                 if not name.startswith(built)]
        print(f"testing {binary}", flush=True)

    watched = {
        "test data": testdata,
        "your settings": Path.home() / ".config/draudio",
        "your state": Path.home() / ".local/state/draudio",
    }
    before = {name: fingerprint(folder) for name, folder in watched.items()}
    print(f"test data before: {before['test data']}", flush=True)
    failed = []
    started = time.monotonic()
    for name, command, extra in steps:
        if callable(command):
            command = command()
        log = logs / (name.replace(" ", "-").replace(",", "") + ".txt")
        began = time.monotonic()
        with open(log, "w") as out:
            code = subprocess.run(command, cwd=PROJECT, stdout=out, stderr=subprocess.STDOUT,
                                  env=dict(os.environ, DRAUDIO_TESTDATA=str(testdata), **extra)).returncode
        seconds = time.monotonic() - began
        lines = log.read_text(errors="replace").splitlines()
        print(f"{'pass' if code == 0 else 'FAIL'}  {name}  ({seconds:.0f} s)", flush=True)
        if code != 0:
            failed.append(name)
            print("      " + "\n      ".join(lines[-12:]), flush=True)
        if name == "build" and code != 0:
            break
    after = {name: fingerprint(folder) for name, folder in watched.items()}
    for name in watched:
        same = before[name] == after[name]
        print(f"{'pass' if same else 'FAIL'}  {name} untouched ({before[name]} -> {after[name]})")
        if not same:
            failed.append(f"{name} untouched")
    minutes = (time.monotonic() - started) / 60
    print(f"\n{len(failed)} failed: {failed}" if failed else f"\nEverything passed, in {minutes:.0f} minutes")
    print(f"Logs: {logs}")
    for leftover in work.iterdir():
        if leftover.name not in ("logs", ".draudio-test-work"):
            shutil.rmtree(leftover, ignore_errors=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
