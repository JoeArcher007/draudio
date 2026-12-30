#!/usr/bin/env python3
"""Dr. Audiofile's static build for release, tested on other Linux systems, each in a container
with its own packages of rsgain, flac and FFmpeg.

    run.py TESTDATA WORK [--binary DRAUDIO] [--quick] [SYSTEM...]

SYSTEM names a Containerfile here, such as fedora-45; with none, every one. A system whose rsgain,
flac and FFmpeg are new enough gets every step of the battery that tests a program (battery.py
--binary). One whose aren't, as Debian 13's and Ubuntu 26.04's aren't, is checked to say so and
change nothing (refuses.py). DRAUDIO defaults to the x86_64 build packaging/release.py makes.

A test that needs an encoder the system's FFmpeg doesn't have, as libfdk_aac outside Fedora, says
`skip` and is listed under its system. Monkey's Audio's `mac`, which only makes test files, is
built from source where a system doesn't package it (build-mac.sh).

TESTDATA and this project are mounted read-only. WORK holds a folder for each system, and has to
be empty or made by these scripts. Each container runs as you, with no root inside it, so a file
that can't be written can't be written there either, and SELinux labels are left as they are.
"""

import hashlib
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
PROJECT = HERE.parent.parent
sys.path.insert(0, str(PROJECT / "tests/oracle"))
from workdir import fresh  # noqa: E402

DEFAULT_BINARY = PROJECT / "target/musl/x86_64-unknown-linux-musl/release/draudio"
TOO_OLD = {"debian-13", "ubuntu-26.04"}


def image(system):
    return f"localhost/draudio-test-{system}"


def build(system):
    """The system's image, built from its Containerfile, or nothing if that fails."""
    made = subprocess.run(
        ["podman", "build", "-q", "-t", image(system), "-f", str(HERE / f"{system}.Containerfile"), str(HERE)],
        capture_output=True, text=True,
    )
    if made.returncode != 0:
        print(f"FAIL  {system}: its image wouldn't build\n      " + made.stderr[-600:].replace("\n", "\n      "))
    return made.returncode == 0


def run(system, testdata, work, binary, quick):
    """Runs the system's tests in its container, and says whether they passed."""
    if system in TOO_OLD:
        inside = f"python3 -u /project/tests/distros/refuses.py /testdata /work/refuses"
    else:
        inside = (f"python3 -u /project/tests/oracle/battery.py /testdata /work/battery "
                  f"--binary /usr/local/bin/draudio --no-terminals{' --quick' if quick else ''}")
    # --init puts a small init first, as a system has, which collects processes whose parent died:
    # a TUI whose terminal is closed would otherwise linger as a zombie, and look alive.
    # TMUX_TMPDIR, as Tumbleweed's tmux keeps its sockets in /run/tmux, which systemd makes at boot.
    command = [
        "podman", "run", "--rm", "--init", "--userns=keep-id", "--security-opt", "label=disable",
        "-v", f"{PROJECT}:/project:ro", "-v", f"{testdata}:/testdata:ro", "-v", f"{work}:/work",
        "-v", f"{binary}:/usr/local/bin/draudio:ro",
        "-e", "HOME=/tmp/home", "-e", "LANG=C.UTF-8", "-e", "TERM=xterm-256color",
        "-e", "PYTHONDONTWRITEBYTECODE=1", "-e", "TMUX_TMPDIR=/tmp", "-e", "DRAUDIO_BIN=/usr/local/bin/draudio", "-w", "/project",
        image(system), "sh", "-c", f'mkdir -p "$HOME" && exec {inside}',
    ]
    began = time.monotonic()
    with open(work / "output.txt", "w") as out:
        code = subprocess.run(command, stdout=out, stderr=subprocess.STDOUT).returncode
    lines = (work / "output.txt").read_text(errors="replace").splitlines()
    minutes = (time.monotonic() - began) / 60
    print(f"{'pass' if code == 0 else 'FAIL'}  {system}  ({minutes:.0f} min)", flush=True)
    for line in lines:
        if line.startswith(("pass ", "FAIL ", "  pass ", "  FAIL ", "testing ")) or "failed" in line:
            print(f"      {line}", flush=True)
    for log in sorted((work / "battery/logs").glob("*.txt")):
        for line in log.read_text(errors="replace").splitlines():
            if line.lstrip().startswith("skip "):
                print(f"      {log.stem}: {line.strip()}", flush=True)
    return code == 0


def main():
    args = sys.argv[1:]
    binary = DEFAULT_BINARY
    if "--binary" in args:
        at = args.index("--binary")
        binary = Path(args[at + 1]).resolve()
        del args[at:at + 2]
    quick = "--quick" in args
    args = [a for a in args if not a.startswith("--")]
    testdata, work = Path(args[0]).resolve(), Path(args[1]).resolve()
    assert not str(work).startswith("/mnt") and not str(testdata).startswith("/mnt"), "local files only"
    assert testdata != work and testdata not in work.parents, "WORK can't be inside the test data"
    systems = args[2:] or sorted(path.stem for path in HERE.glob("*.Containerfile"))
    if not binary.is_file():
        sys.exit(f"{binary} isn't there: packaging/release.py builds it")
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()[:16]
    print(f"testing {binary} ({digest}) on {', '.join(systems)}", flush=True)
    work = fresh(work)
    failed = []
    for system in systems:
        if not build(system):
            failed.append(system)
            continue
        folder = work / system
        folder.mkdir()
        if not run(system, testdata, folder, binary, quick):
            failed.append(system)
    print(f"\n{len(failed)} failed: {failed}" if failed else "\nEvery system passed")
    print(f"Output: {work}/*/output.txt, and each battery's logs in {work}/*/battery/logs")
    for leftover in work.glob("*/battery/*"):
        if leftover.name not in ("logs", ".draudio-test-work"):
            shutil.rmtree(leftover, ignore_errors=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
