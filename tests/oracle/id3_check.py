#!/usr/bin/env python3
"""A second opinion on the MP3 writer, from code that shares nothing with it.

Mutagen upgrades old tags to v2.4 by itself when it reads them, so each file has to read the same
through mutagen before and after draudio, gain tags aside. The audio has to be untouched, and
FFmpeg and GStreamer have to read the gain tags.

    id3_check.py sample SOURCE DIR    copy every MP3 under SOURCE into DIR, cut down to its tag,
                                      the start of its audio and its last 16 KiB
    id3_check.py check ORIGINALS DIR  tag DIR through tests/real_mp3.rs, then compare
    id3_check.py album SOURCE DIR     run SOURCE's albums through the whole pipeline in a copy at
                                      DIR, with rsgain, and compare the audio streams too
"""

import hashlib
import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from mutagen.id3 import ID3

AUDIO_KEPT = 64 * 1024
TAIL_KEPT = 16 * 1024
GAINS = {
    "REPLAYGAIN_TRACK_GAIN": "-6.54 dB",
    "REPLAYGAIN_TRACK_PEAK": "0.988553",
    "REPLAYGAIN_ALBUM_GAIN": "-7.10 dB",
    "REPLAYGAIN_ALBUM_PEAK": "1.020000",
}
# Mutagen deletes these on upgrade, where draudio keeps them.
OLD_ONLY = {"RVAD", "EQUA", "TRDA", "TSIZ", "TYER", "TDAT", "TIME", "TORY", "IPLS"}


def tag_len(head):
    if head[:3] != b"ID3":
        return 0
    return 10 + sum((byte & 0x7f) << (7 * (3 - i)) for i, byte in enumerate(head[6:10]))


def mp3s(root):
    skip = {"@eaDir", "#recycle", "#snapshot", "lost+found"}
    for folder, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in skip and not d.startswith(".")]
        yield from (Path(folder) / f for f in files if f.lower().endswith(".mp3") and not f.startswith("._"))


def sample(source, target):
    count = 0
    for path in mp3s(source):
        with open(path, "rb") as f:
            head = f.read(10)
            total = os.fstat(f.fileno()).st_size
            kept = min(total, tag_len(head) + AUDIO_KEPT)
            f.seek(0)
            data = f.read(kept)
            f.seek(max(kept, total - TAIL_KEPT))
            tail = f.read()
        out = target / f"{count:05}.mp3"
        out.write_bytes(data + tail)
        (target / f"{count:05}.src").write_text(str(path))
        count += 1
    print(f"sampled {count} files into {target}")


def frames_of(path):
    """Mutagen's view of a file, minus gain tags and the frames only draudio keeps."""
    tags = ID3(path)
    result = {}
    for key, frame in tags.items():
        if key.startswith("TXXX:") and re.match(r"(?i)replaygain_", key[5:]):
            continue
        if frame.FrameID in OLD_ONLY:
            continue
        result[key] = repr(frame)
    return result


def old_frames_left(path):
    """Mutagen hides these when it reads a file, so ask it not to."""
    return sorted(OLD_ONLY & {frame.FrameID for frame in ID3(path, translate=False).values()})


def audio_packets(path):
    """Each packet's hash. FFmpeg reads a Lyrics3 block and the ID3v1 tag after it as one more
    packet, or as part of the last one when the last frame is cut short, so a whole-stream hash
    changes when they're removed even if the audio doesn't."""
    lines = subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(path), "-map", "0:a", "-c", "copy", "-f", "framemd5", "-"],
        capture_output=True, text=True, check=True,
    ).stdout.splitlines()
    return [line.split(",")[5].strip() for line in lines if line and not line.startswith("#")]


def same_audio(original, new):
    before, after = audio_packets(original), audio_packets(new)
    extra = len(before) - len(after)
    if before[:len(after)] == after and (extra == 0 or (extra > 0 and has_old_tags(original))):
        return True
    # VSQ's Lady Gaga album ends each track with a frame cut short, and its ID3v1 tag joins it.
    return extra == 0 and before[:-1] == after[:-1] and has_old_tags(original)


def has_old_tags(path):
    data = path.read_bytes()
    return without_old_tags(data) != data


def without_old_tags(data):
    """The file with any ID3v1, Lyrics3 and MusicMatch tags taken off, worked out here so that the
    writer has something independent to answer to."""
    end = len(data) - 128 if data[-128:-125] == b"TAG" else len(data)
    while True:
        if data[end - 9:end] == b"LYRICS200":
            size = int(data[end - 15:end - 9])
            assert data[end - 15 - size:].startswith(b"LYRICSBEGIN"), "unexpected Lyrics3 block"
            end -= 15 + size
        elif data[end - 48:end].startswith(b"Brava Software Inc."):
            signature = data.rfind(b"18273645", 0, end)
            assert data[signature - 12:signature] == b"    " + bytes(8), "unexpected MusicMatch block"
            end = signature - 12
        else:
            return data[:end]


def after_tag(path, strip=False):
    data = path.read_bytes()
    data = without_old_tags(data) if strip else data
    return hashlib.sha256(data[tag_len(data[:10]):]).hexdigest()


def gain_values(path):
    tags = ID3(path)
    found = {}
    for key, frame in tags.items():
        if key.startswith("TXXX:") and key[5:].upper().startswith("REPLAYGAIN_"):
            found[frame.desc] = str(frame.text[0])
    return found


def check(originals, tagged):
    env = dict(os.environ, DRAUDIO_MP3_DIR=str(tagged))
    run = subprocess.run(
        ["cargo", "test", "--release", "--test", "real_mp3", "--", "--ignored", "--nocapture", "tags_real_mp3s"],
        env=env, capture_output=True, text=True,
    )
    print(run.stdout[-400:])
    if run.returncode != 0:
        print(run.stderr[-2000:])
        sys.exit("the writer failed")

    bad = 0
    total = 0
    versions = {}
    for original in sorted(originals.glob("*.mp3")):
        new = tagged / original.name
        total += 1
        problems = []
        raw = new.read_bytes()
        versions[raw[3]] = versions.get(raw[3], 0) + 1
        if raw[:3] != b"ID3" or raw[3] != 4:
            problems.append(f"not ID3v2.4: {raw[:5]!r}")
        before, after = frames_of(original), frames_of(new)
        for key in before.keys() | after.keys():
            if before.get(key) != after.get(key):
                problems.append(f"{key}: {before.get(key, '(none)')[:90]} -> {after.get(key, '(none)')[:90]}")
        if after_tag(original, strip=True) != after_tag(new):
            problems.append("audio changed")
        if without_old_tags(raw) != raw:
            problems.append("an old tag is still there")
        if old_frames_left(new):
            problems.append(f"old frames left: {old_frames_left(new)}")
        if gain_values(new) != GAINS:
            problems.append(f"gain tags {gain_values(new)}")
        if problems:
            bad += 1
            if bad <= 15:
                print(original.name, (originals / (original.stem + ".src")).read_text())
                for problem in problems[:6]:
                    print("   ", problem)
    print(f"mutagen: {total} files, {bad} differ, versions {versions}")

    # FFmpeg and GStreamer on every 40th file: it's slower, and the tags are all alike to them.
    # A cut-down file may hold no audio if its original has a long gap after the tag, and
    # GStreamer stops before it reports tags if it finds no audio frames.
    def has_audio(path):
        data = path.read_bytes()
        rest = data[tag_len(data[:10]):]
        return len(rest) > 1 and rest[0] == 0xff and rest[1] & 0xe0 == 0xe0

    unread = 0
    picked = [path for path in sorted(tagged.glob("*.mp3"))[::40] if has_audio(path)]
    for path in picked:
        probe = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries", "format_tags", "-of", "default", str(path)],
            capture_output=True, text=True,
        ).stdout.lower()
        gst = subprocess.run(
            ["gst-launch-1.0", "-t", "filesrc", f"location={path}", "!", "decodebin", "!", "fakesink"],
            capture_output=True, text=True, timeout=60,
        ).stdout
        ffmpeg_ok = all(f"{key.lower()}={value.lower()}" in probe for key, value in GAINS.items())
        gst_ok = "replaygain track gain: -6.54" in gst and "replaygain album peak: 1.02" in gst
        if not (ffmpeg_ok and gst_ok):
            unread += 1
            print(f"unread by {'FFmpeg' if not ffmpeg_ok else 'GStreamer'}: {path}")
    print(f"readers: {len(picked)} files, {unread} failed")
    sys.exit(1 if bad or unread else 0)


def album(source, target):
    copy = target / source.name
    shutil.copytree(source, copy)
    env = dict(os.environ, DRAUDIO_MP3_ALBUMS=str(copy))
    run = subprocess.run(
        ["cargo", "test", "--release", "--test", "real_mp3", "--", "--ignored", "--nocapture", "pipeline"],
        env=env, capture_output=True, text=True,
    )
    if run.returncode != 0:
        print(run.stdout[-1500:], run.stderr[-1500:])
        sys.exit("the pipeline failed")

    bad = 0
    files = sorted(mp3s(copy))
    for new in files:
        original = source / new.relative_to(copy)
        problems = []
        raw = new.read_bytes()
        if raw[3] != 4:
            problems.append("not ID3v2.4")
        if without_old_tags(raw) != raw:
            problems.append("an old tag is still there")
        before, after = frames_of(original), frames_of(new)
        for key in before.keys() | after.keys():
            if before.get(key) != after.get(key):
                problems.append(f"{key} changed")
        if old_frames_left(new):
            problems.append(f"old frames left: {old_frames_left(new)}")
        if not same_audio(original, new):
            problems.append("audio changed")
        if after_tag(original, strip=True) != after_tag(new):
            problems.append("bytes after the tag changed")
        gains = gain_values(new)
        if sorted(gains) != sorted(GAINS) or not re.fullmatch(r"-?\d{1,2}\.\d{2} dB", gains["REPLAYGAIN_ALBUM_GAIN"]):
            problems.append(f"gain tags {gains}")
        if problems:
            bad += 1
            print(new.name, problems[:6])
    albums = {gain_values(new)["REPLAYGAIN_ALBUM_GAIN"] for new in files}
    print(f"{source.name}: {len(files)} files, {bad} bad, album gain {sorted(albums)}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    command, first, second = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])
    if command == "sample":
        second.mkdir(parents=True, exist_ok=True)
        sample(first, second)
    elif command == "album":
        second.mkdir(parents=True, exist_ok=True)
        album(first, second)
    else:
        check(first, second)
