#!/usr/bin/env python3
"""Inside a system whose rsgain and FFmpeg are older than Dr. Audiofile needs, as Debian 13's and
Ubuntu 26.04's are: it says which are too old and what's needed, and changes nothing.

    refuses.py TESTDATA WORK

run.py runs it in the system's container. WORK has to be empty or made by these scripts.
"""

import hashlib
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "oracle"))
from workdir import draudio, fresh  # noqa: E402

failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}{'' if ok else ': ' + str(detail)[:400]}", flush=True)
    if not ok:
        failures.append(name)


def said(*args):
    result = subprocess.run([draudio(), *map(str, args)], capture_output=True, text=True)
    return result, result.stdout + result.stderr


def contents(folder):
    return {path: hashlib.sha256(path.read_bytes()).hexdigest() for path in sorted(folder.rglob("*.flac"))}


def main():
    testdata, work = Path(sys.argv[1]), fresh(sys.argv[2])
    album = sorted({path.parent for path in (testdata / "music").rglob("*.flac")})[0]
    music = work / "music"
    music.mkdir()
    for flac in sorted(album.glob("*.flac"))[:2]:
        shutil.copy(flac, music)
    before = contents(music)

    version, text = said("--version")
    check("the static build runs here", version.returncode == 0 and text.startswith("draudio "), text)
    shown, text = said("settings")
    print("    " + "\n    ".join(line for line in text.splitlines() if line.startswith(("rsgain:", "flac:", "ffmpeg:"))))
    check("settings says this rsgain is too old", "and Dr. Audiofile needs rsgain 3.8 or newer" in text, text[:600])
    check("and this FFmpeg", "and Dr. Audiofile needs ffmpeg 9.0 or newer" in text, text[:600])
    check("and that this flac will do", "\nflac: flac 1.5.0" in text, text[:600])
    scanned, text = said("scan", music)
    check("scan won't measure with it", scanned.returncode == 2 and "needs rsgain 3.8 or newer" in text, text[-400:])
    checked, text = said("check", music)
    check("check decodes FLACs with flac", "Decoding FLACs with flac 1.5.0" in text, text[-400:])
    check("but says the rest can't be decoded with this FFmpeg",
          "needs ffmpeg 9.0 or newer, so MP3, M4A" in text, text[-400:])
    check("and every FLAC is proved by its MD5", checked.returncode == 0 and "2 proved bit-perfect" in text, text[-400:])
    check("nothing was written", contents(music) == before)
    shutil.rmtree(music)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
