#!/usr/bin/env python3
"""Checks the Flatpak packaging/flatpak.py builds: that it installs, brings tools new enough, and does
to music exactly what the program does outside a sandbox.

    flatpak_check.py TESTDATA FLATPAK WORK

It's installed in WORK, for a user whose home folder is there too, so nothing is installed for you,
and your settings, run records and trash are never touched. The Flathub runtime it names has to be
installed already. TESTDATA's albums (safety_albums) are copied, and the program to compare with is
$DRAUDIO_BIN, or else this project's release build. WORK is deleted before and after, and can't be
in /tmp, since the trash has to be on the home folder's filesystem as it is for a user.
"""

import hashlib
import os
import shlex
import shutil
import subprocess
import sys
import threading
from pathlib import Path

from workdir import draudio, fresh, test_albums

APP = "ca.ngwnn.DrAudiofile"
failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}", flush=True)
    if not ok:
        failures.append(name)
        if detail:
            print("        " + str(detail)[-1500:].replace("\n", "\n        "))


def run(command, env):
    done = subprocess.run([os.fspath(part) for part in command], capture_output=True, env=env,
                          stdin=subprocess.DEVNULL)
    return done.returncode, os.fsdecode(done.stdout + done.stderr)


def tree(folder):
    """Every file under `folder`, by its path there, with a hash of what's in it."""
    return {
        os.path.relpath(os.path.join(at, name), folder):
            hashlib.sha256(Path(at, name).read_bytes()).hexdigest()
        for at, _, names in os.walk(folder) for name in names
    }


def both(first, second):
    """Two runs at once, since neither touches the other's files."""
    results = [None, None]
    threads = [threading.Thread(target=lambda at=at, what=what: results.__setitem__(at, run(*what)))
               for at, what in enumerate((first, second))]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    return results


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    data, albums = test_albums(sys.argv[1])
    bundle = Path(sys.argv[2]).resolve()
    work = fresh(sys.argv[3])

    home = work / "home"
    music = home / "Music"
    music.mkdir(parents=True)
    env = {name: value for name, value in os.environ.items()
           if not name.startswith(("XDG_CONFIG", "XDG_DATA", "XDG_STATE", "XDG_CACHE", "DRAUDIO_"))}
    env |= {"HOME": str(home), "FLATPAK_USER_DIR": str(work / "installed"), "LC_ALL": "C.UTF-8"}
    boxed = ["flatpak", "run", "--user", APP]
    native = [draudio()]
    own = home / ".var/app" / APP

    print("Installing it")
    code, said = run(["flatpak", "install", "--user", "--noninteractive", "--no-deps", bundle], env)
    check("it installs", code == 0, said)
    if code != 0:
        sys.exit(1)
    exported = work / "installed/exports/share"
    entry = (exported / f"applications/{APP}.desktop").read_text()
    check("its menu entry runs the Flatpak in a terminal",
          "flatpak run" in entry and APP in entry and "Terminal=true" in entry, entry)
    # What a desktop runs, but for the arguments: Exec's own words, asked for the version.
    words = next(shlex.split(line[5:]) for line in entry.splitlines() if line.startswith("Exec="))
    code, said = run([*words, "--version"], env)
    check("and what it runs starts", code == 0 and said.startswith("draudio "), f"{words}\n{said}")
    check("its icons are where desktops look", all(
        (exported / f"icons/hicolor/{icon}.svg").is_file()
        for icon in (f"scalable/apps/{APP}", f"symbolic/apps/{APP}-symbolic")))

    print("What it brings, and where it keeps things")
    code, said = run([*boxed, "settings"], env)
    found = {line.split(":")[0]: line for line in said.splitlines()}
    check("rsgain, flac and FFmpeg are new enough", code == 0 and all(
        found.get(name, "").startswith(f"{name}: {name} ") for name in ("rsgain", "flac", "ffmpeg")), said)
    print("        " + "; ".join(found.get(name, "?") for name in ("rsgain", "flac", "ffmpeg")))
    check("its settings and run records are in its own folder", said.count(str(own)) >= 2, said)
    picard = home / ".config/MusicBrainz/Picard.ini"
    picard.parent.mkdir(parents=True)
    picard.write_text("[setting]\npreserve_timestamps=true\n"
                      "[plugin.74807b76-c451-419f-bbd4-42a78e2444a6]\ntrue_peak=true\n")
    code, said = run([*boxed, "settings", "import-picard"], env)
    check("the desktop's Picard settings are found", code == 0 and str(picard) in said, said)
    for name in ("preserve_timestamps", "true_peak"):
        run([*boxed, "settings", "reset", name], env)

    print("The same work as outside the sandbox")
    copies = {}
    for kind in ("before", "boxed", "native"):
        copies[kind] = music / kind
        for number, album in enumerate(albums["safety_albums"]):
            to = copies[kind] / str(number)
            to.parent.mkdir(exist_ok=True)
            subprocess.run(["cp", "-r", "--reflink=auto", data / album, to], check=True)
    # A name that isn't text has to get through Flatpak's command line as it is.
    odd = os.fsencode(copies["boxed"]) + b"/caf\xe9.flac"
    flac = next(copies["before"].rglob("*.flac"))
    for command in (["check"], ["scan"], ["undo"]):
        name = command[0]
        paths = {kind: [copies[kind]] if name != "undo" else [] for kind in ("boxed", "native")}
        sandbox, outside = both(([*boxed, *command, *paths["boxed"]], env),
                                ([*native, *command, *paths["native"]], env))
        check(f"{name} ends the same way", sandbox[0] == outside[0], f"{sandbox}\n{outside}")
        after = {kind: tree(copies[kind]) for kind in ("boxed", "native")}
        check(f"{name} leaves the same files, byte for byte", after["boxed"] == after["native"],
              [path for path in after["boxed"] if after["boxed"][path] != after["native"].get(path)])
        # Undo puts the tags back, not the layout, so what it leaves is only held to the native run's.
        if name == "check":
            check("and as they were", after["boxed"] == tree(copies["before"]), sandbox[1])
        elif name == "scan":
            check("and scan did write", after["boxed"] != tree(copies["before"]), sandbox[1])
    shutil.copy(flac, odd)
    code, said = run([*boxed, "check", os.fsdecode(odd)], env)
    check("a name that isn't text gets through", code == 0, said)

    print("Old audio goes in the desktop's trash")
    disc = music / "disc"
    disc.mkdir()
    code, said = run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "aevalsrc=0.3*sin(440*2*PI*t)|0.2*sin(660*2*PI*t):s=44100:d=20",
                      "-sample_fmt", "s16", disc / "Lowlands.flac"], env)
    check("a disc image is made", code == 0, said)
    (disc / "Lowlands.cue").write_text(
        'PERFORMER "Brackish"\nTITLE "Lowlands"\nFILE "Lowlands.flac" WAVE\n'
        '  TRACK 01 AUDIO\n    TITLE "One"\n    INDEX 01 00:00:00\n'
        '  TRACK 02 AUDIO\n    TITLE "Two"\n    INDEX 01 00:10:00\n')
    code, said = run([*boxed, "cue-medic", "--no-scan", disc], env)
    trash = home / ".local/share/Trash/files"
    check("CUE Medic cuts it", code == 0 and len(list(disc.glob("*.flac"))) == 2, said)
    check("the image is in the trash file managers show", (trash / "Lowlands.flac").is_file(), said)
    check("and none is in the sandbox's own folder", not (own / "data/Trash").exists())
    code, said = run([*boxed, "undo"], env)
    check("undo brings it back", code == 0 and (disc / "Lowlands.flac").is_file(), said)

    subprocess.run(["flatpak", "uninstall", "--user", "--noninteractive", APP], env=env, capture_output=True)
    shutil.rmtree(work)
    print(f"{len(failures)} failed: {', '.join(failures)}" if failures else "Every check passed")
    sys.exit(bool(failures))


if __name__ == "__main__":
    main()
