#!/usr/bin/env python3
"""A second opinion on the MP4 writer, from code that shares nothing with it.

    mp4_check.py head SOURCE WORK     every M4A under SOURCE, cut down to its tags and the start of
                                      its audio: tags are compared, audio can't be
    mp4_check.py whole LIST WORK      the files named in LIST, whole: every audio packet too
    mp4_check.py album FOLDER WORK    a real album through rsgain, every audio packet too

Mutagen has to read every tag the same before and after, gain tags aside, and FFmpeg has to see
every packet of every stream unchanged, which it can't if an offset is wrong.
"""

import hashlib
import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from mutagen.mp4 import MP4

from workdir import fresh

HEAD_AUDIO = 64 * 1024
GAIN_KEYS = {"REPLAYGAIN_TRACK_GAIN", "REPLAYGAIN_TRACK_PEAK", "REPLAYGAIN_ALBUM_GAIN", "REPLAYGAIN_ALBUM_PEAK"}
FIXED = {"REPLAYGAIN_TRACK_GAIN": "-6.54 dB", "REPLAYGAIN_TRACK_PEAK": "0.988553",
         "REPLAYGAIN_ALBUM_GAIN": "-7.10 dB", "REPLAYGAIN_ALBUM_PEAK": "1.020000"}


def top_atoms(path):
    size = path.stat().st_size
    found = []
    with open(path, "rb") as f:
        at = 0
        while at + 8 <= size:
            f.seek(at)
            n, kind = struct.unpack(">I4s", f.read(8))
            if n == 1:
                n = struct.unpack(">Q", f.read(8))[0]
            elif n == 0:
                n = size - at
            found.append((kind.decode("latin1"), at, n))
            if n < 8:
                break
            at += n
    return found


def m4as(root):
    skip = {"@eaDir", "#recycle", "#snapshot", "lost+found"}
    for folder, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in skip and not d.startswith(".")]
        yield from (Path(folder) / f for f in files if f.lower().endswith((".m4a", ".mp4")) and not f.startswith("._"))


def tags_of(path):
    tags = MP4(path).tags or {}
    result = {}
    for key, value in tags.items():
        if re.fullmatch(r"(?i)----:com\.apple\.iTunes:replaygain_.*", key):
            continue
        result[key] = hashlib.sha256(repr(value).encode()).hexdigest() if key == "covr" else repr(value)
    return result


def gains_of(path):
    tags = MP4(path).tags or {}
    prefix = "----:com.apple.iTunes:"
    found = {}
    for key, value in tags.items():
        if key.startswith(prefix) and key[len(prefix):].upper().startswith("REPLAYGAIN_"):
            found[key[len(prefix):]] = value[0].decode()
    return found


def packets(path):
    run = subprocess.run(
        ["ffmpeg", "-v", "quiet", "-i", str(path), "-map", "0", "-c", "copy", "-f", "framemd5", "-"],
        capture_output=True, text=True,
    )
    # The first field is the stream, and the sixth is the hash. Side data can follow it.
    fields = [line.split(",") for line in run.stdout.splitlines() if line and line[0] != "#"]
    return [(row[0], row[5].strip()) for row in fields]


def run_writer(folder, test="tags_real_mp4s"):
    run = subprocess.run(
        ["cargo", "test", "--release", "--test", "real_mp4", "--", "--ignored", "--nocapture", test],
        env=dict(os.environ, DRAUDIO_MP4_DIR=str(folder), DRAUDIO_MP4_ALBUMS=str(folder)),
        capture_output=True, text=True,
    )
    print("\n".join(line for line in run.stdout.splitlines() if " files" in line))
    if run.returncode != 0:
        print(run.stdout[-1500:], run.stderr[-1500:])
        sys.exit("the writer failed")


def compare(original, new, audio, gains=FIXED):
    problems = []
    before, after = tags_of(original), tags_of(new)
    for key in before.keys() | after.keys():
        if before.get(key) != after.get(key):
            problems.append(f"{key} changed")
    if gains is not None and gains_of(new) != gains:
        problems.append(f"gain tags {gains_of(new)}")
    if gains is None and set(gains_of(new)) != GAIN_KEYS:
        problems.append(f"gain tags {sorted(gains_of(new))}")
    order = lambda path: [atom[0] for atom in top_atoms(path) if atom[0] in ("moov", "mdat")]
    if order(original) != order(new):
        problems.append(f"atoms moved {order(new)}")
    if audio:
        one, two = packets(original), packets(new)
        if not one:
            problems.append("no packets to compare")
        elif one != two:
            problems.append(f"packets differ ({len(one)} and {len(two)})")
    return problems


def report(rows):
    bad = 0
    for name, problems in rows:
        if problems:
            bad += 1
            if bad <= 12:
                print(name, problems[:4])
    print(f"{len(rows)} files, {bad} with problems")
    return bad


def head(source, work):
    originals, tagged = work / "originals", work / "tagged"
    originals.mkdir(parents=True)
    names = {}
    for number, path in enumerate(sorted(m4as(source))):
        atoms = top_atoms(path)
        ends = [at + n for kind, at, n in atoms if kind != "mdat"]
        starts = [at + 16 + HEAD_AUDIO for kind, at, n in atoms if kind == "mdat"]
        keep = max(ends + starts)
        with open(path, "rb") as f:
            data = f.read(keep)
        name = f"{number:05}{path.suffix.lower()}"
        (originals / name).write_bytes(data)
        names[name] = str(path)
    shutil.copytree(originals, tagged)
    run_writer(tagged)
    rows = [(names[p.name], compare(p, tagged / p.name, False)) for p in sorted(originals.iterdir())]
    return report(rows)


def whole(listing, work):
    originals, tagged = work / "originals", work / "tagged"
    originals.mkdir(parents=True)
    names = {}
    for number, line in enumerate(listing.read_text().splitlines()):
        path = Path(line)
        name = f"{number:05}{path.suffix.lower()}"
        shutil.copy(path, originals / name)
        names[name] = str(path)
    subprocess.run(["cp", "-a", "--reflink=auto", str(originals), str(tagged)], check=True)
    run_writer(tagged)
    rows = [(names[p.name], compare(p, tagged / p.name, True)) for p in sorted(originals.iterdir())]
    bad = report(rows)

    touched = []
    for path in sorted(originals.iterdir()):
        new = tagged / path.name
        if new.stat().st_size == path.stat().st_size:
            one, two = path.read_bytes(), new.read_bytes()
            touched.append(sum(a != b for a, b in zip(one[:2 ** 23], two[:2 ** 23])))
    touched.sort()
    if touched:
        print(f"edited in place: {len(touched)}, median {touched[len(touched) // 2]:,} bytes changed")

    unread = 0
    picked = [path for path in sorted(tagged.iterdir()) if path.is_file()][::5]
    for path in picked:
        if path.suffix == ".mp4":
            continue
        probe = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries", "format_tags", "-of", "default", str(path)],
            capture_output=True, text=True,
        ).stdout.lower()
        gst = subprocess.run(
            ["gst-launch-1.0", "-t", "filesrc", f"location={path}", "!", "decodebin", "!", "fakesink"],
            capture_output=True, text=True, timeout=120,
        ).stdout
        if "replaygain_track_gain=-6.54 db" not in probe or "replaygain track gain: -6.54" not in gst:
            unread += 1
            print("unread:", path)
    print(f"readers: {len(picked)} files, {unread} failed")
    return bad + unread


def album(folder, work):
    copy = work / folder.name
    shutil.copytree(folder, copy)
    run_writer(copy, "pipeline")
    rows = []
    for new in sorted(m4as(copy)):
        original = folder / new.relative_to(copy)
        rows.append((new.name, compare(original, new, True, gains=None)))
    albums = {gains_of(new)["REPLAYGAIN_ALBUM_GAIN"] for new in m4as(copy)}
    print(f"{folder.name}: album gain {sorted(albums)}")
    return report(rows)


def main():
    command, first, work = sys.argv[1], Path(sys.argv[2]), fresh(sys.argv[3])
    try:
        bad = {"head": head, "whole": whole, "album": album}[command](first, work)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
