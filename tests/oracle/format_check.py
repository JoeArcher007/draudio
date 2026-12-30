#!/usr/bin/env python3
"""Every format draudio writes, on real audio from real encoders.

Each file is encoded by FFmpeg, given ordinary tags by mutagen, tagged by draudio, then judged by
code that shares nothing with it. Mutagen has to read every other tag the same, FFmpeg has to see
every packet unchanged and decode without an error, FFmpeg and GStreamer have to read the gain tags,
and `draudio check` has to pass the file, and fail it once it's damaged.

    format_check.py WORK

Monkey's Audio, Musepack and TAK have no encoder here, so their tags can only be tested on a
stand-in, not on real audio.
"""

import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

import mutagen
from mutagen.apev2 import APEv2
from mutagen.id3 import ID3, TALB, TIT2, TXXX

from workdir import draudio, fresh

GAINS = {"REPLAYGAIN_TRACK_GAIN": "-6.54 dB", "REPLAYGAIN_TRACK_PEAK": "0.988553",
         "REPLAYGAIN_ALBUM_GAIN": "-7.10 dB", "REPLAYGAIN_ALBUM_PEAK": "1.020000"}
R128 = {"R128_TRACK_GAIN": "-1674", "R128_ALBUM_GAIN": "-1818"}

# name: (file name, encoder arguments, sample rate)
FORMATS = {
    "flac": ("a.flac", ["-c:a", "flac"], 44100),
    "mp3": ("a.mp3", ["-c:a", "libmp3lame", "-id3v2_version", "0"], 44100),
    "mp2": ("a.mp2", ["-c:a", "mp2", "-id3v2_version", "0"], 44100),
    "m4a": ("a.m4a", ["-c:a", "aac"], 44100),
    "wav": ("a.wav", ["-c:a", "pcm_s16le"], 44100),
    "aiff": ("a.aiff", ["-c:a", "pcm_s16be"], 44100),
    "aif": ("a.aif", ["-c:a", "pcm_s16be", "-f", "aiff"], 44100),
    "vorbis": ("a.ogg", ["-c:a", "libvorbis"], 44100),
    "vorbis-oga": ("a.oga", ["-c:a", "libvorbis", "-f", "ogg"], 44100),
    "opus": ("a.opus", ["-c:a", "libopus"], 48000),
    "opus-in-ogg": ("a.ogg", ["-c:a", "libopus", "-f", "ogg"], 48000),
    "speex": ("a.spx", ["-c:a", "libspeex", "-f", "ogg"], 16000),
    "flac-in-ogg": ("a.oga", ["-c:a", "flac", "-f", "ogg"], 44100),
    "wavpack": ("a.wv", ["-c:a", "wavpack"], 44100),
}
# How each format is set up before tagging: plain, tagged, or tagged with a big tag.
SETUPS = ["plain", "tagged", "big"]
BIG = 100_000


def encode(path, codec, rate):
    channels = "1" if path.suffix == ".spx" else "2"
    subprocess.run(
        ["ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
         "sine=frequency=440:duration=4", "-ar", str(rate), "-ac", channels, *codec, str(path)],
        check=True,
    )


def set_up(path, setup):
    if setup == "plain":
        return
    if path.suffix in (".mp3", ".mp2"):
        tags = ID3()
        tags.add(TIT2(encoding=3, text=["Song"]))
        tags.add(TALB(encoding=3, text=["An Album"]))
        if setup == "big":
            tags.add(TXXX(encoding=3, desc="Notes", text=["x" * BIG]))
        tags.save(path, v2_version=3)
        return
    audio = mutagen.File(path)
    if path.suffix == ".m4a":
        audio["\xa9nam"] = ["Song"]
        audio["\xa9alb"] = ["An Album"]
        if setup == "big":
            audio["\xa9cmt"] = ["x" * BIG]
        audio.save()
    elif path.suffix == ".wv":
        tags = APEv2()
        tags["Title"] = "Song"
        tags["Album"] = "An Album"
        if setup == "big":
            tags["Notes"] = "x" * BIG
        tags.save(path)
    elif path.suffix in (".wav", ".aiff", ".aif"):
        audio.add_tags()
        audio.tags.add(TIT2(encoding=3, text=["Song"]))
        audio.tags.add(TALB(encoding=3, text=["An Album"]))
        if setup == "big":
            audio.tags.add(TXXX(encoding=3, desc="Notes", text=["x" * BIG]))
        audio.save()
    else:
        if audio.tags is None:
            audio.add_tags()
        audio.tags["TITLE"] = ["Song, by Björk"]
        audio.tags["ALBUM"] = ["An Album"]
        if setup == "big":
            audio.tags["NOTES"] = ["x" * BIG]
        audio.save()


def tags_of(path):
    if path.suffix in (".mp3", ".mp2"):
        try:
            return {key: repr(value) for key, value in ID3(path).items()
                    if not re.search(r"(?i)replaygain|r128", key)}
        except mutagen.id3.ID3NoHeaderError:
            return {}
    audio = mutagen.File(path)
    if audio is None or audio.tags is None:
        return {}
    if path.suffix == ".wv":
        items = {key: str(value) for key, value in APEv2(path).items()}
    else:
        items = {key: repr(value) for key, value in audio.tags.items()}
    keep = {}
    for key, value in items.items():
        if re.search(r"(?i)replaygain|r128", key):
            continue
        keep[key.lower()] = value
    return keep


def packets(path):
    lines = subprocess.run(
        ["ffmpeg", "-v", "quiet", "-i", str(path), "-map", "0", "-c", "copy", "-f", "framemd5", "-"],
        capture_output=True, text=True,
    ).stdout.splitlines()
    # The sixth field is the audio's hash. What can follow it is side data, such as the metadata
    # FFmpeg hands along with Vorbis, which is meant to change with the tags.
    return [line.split(",")[5].strip() for line in lines if line and line[0] != "#"]


def decode_errors(path):
    return subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(path), "-f", "null", "-"], capture_output=True, text=True,
    ).stderr.strip()


def ffmpeg_gains(path):
    run = subprocess.run(
        ["ffprobe", "-v", "error", "-show_entries", "format_tags:stream_tags", "-of", "default", str(path)],
        capture_output=True, text=True,
    ).stdout
    found = {}
    for line in run.splitlines():
        match = re.match(r"TAG:(\S+?)=(.*)", line)
        if match and re.match(r"(?i)replaygain|r128", match[1]):
            found[match[1].upper()] = match[2]
    return found


def gstreamer_gain(path):
    run = subprocess.run(
        ["gst-launch-1.0", "-t", "filesrc", f"location={path}", "!", "decodebin", "!", "fakesink"],
        capture_output=True, text=True, timeout=60,
    )
    match = re.search(r"replaygain track gain: (-?[\d.]+)", run.stdout)
    return match[1][:5] if match else None


def draudio_check(path):
    return subprocess.run([draudio(), "check", str(path)], capture_output=True, text=True)


def tag_folder(folder, gain=None):
    env = dict(os.environ, DRAUDIO_FORMATS_DIR=str(folder))
    if gain:
        env["DRAUDIO_GAIN"] = gain
    run = subprocess.run(
        ["cargo", "test", "--release", "--test", "real_formats", "tags_every_file_in_a_local_folder", "--", "--ignored", "--nocapture"],
        env=env, capture_output=True, text=True,
    )
    if run.returncode != 0:
        print(run.stdout[-2000:], run.stderr[-1500:])
        sys.exit("the writer failed")


def judge(original, new, name, gains):
    problems = []
    before, after = tags_of(original), tags_of(new)
    for key in before.keys() | after.keys():
        if before.get(key) != after.get(key):
            problems.append(f"{key} changed: {str(before.get(key))[:50]} / {str(after.get(key))[:50]}")
    one, two = packets(original), packets(new)
    if not one or one != two:
        problems.append(f"packets differ ({len(one)} and {len(two)})")
    errors = decode_errors(new)
    if errors:
        problems.append(f"decode: {errors[:100]}")
    seen = ffmpeg_gains(new)
    if {key: seen.get(key) for key in gains} != gains:
        problems.append(f"FFmpeg read {seen}")
    if "opus" not in name and new.suffix != ".wav":
        if gstreamer_gain(new) != "-6.54":
            problems.append(f"GStreamer read {gstreamer_gain(new)}")
    health = draudio_check(new)
    if health.returncode != 0:
        problems.append(f"check: {health.stdout.strip()[:120]}")
    return problems


def damage(data, kind):
    data = bytearray(data)
    if kind == "cut":
        del data[len(data) * 7 // 10:]
    return bytes(data)


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    work = fresh(sys.argv[1])
    originals, tagged = work / "originals", work / "tagged"
    originals.mkdir(parents=True)
    tagged.mkdir()
    made = {}
    for name, (file_name, codec, rate) in FORMATS.items():
        for setup in SETUPS:
            suffix = Path(file_name).suffix
            path = originals / f"{name}-{setup}{suffix}"
            encode(path, codec, rate)
            set_up(path, setup)
            shutil.copy(path, tagged / path.name)
            made[path.name] = name
    tag_folder(tagged)

    bad = 0
    for file_name, name in sorted(made.items()):
        original, new = originals / file_name, tagged / file_name
        gains = R128 if "opus" in name else GAINS
        problems = judge(original, new, name, gains)
        print(f"{file_name:28}{original.stat().st_size:>9}{new.stat().st_size:>9}  {'ok' if not problems else problems[:3]}")
        bad += bool(problems)

    # A second run with a different length of value, which padding should absorb.
    tag_folder(tagged, gain="-10.54")
    moved = 0
    for file_name, name in sorted(made.items()):
        new = tagged / file_name
        one, two = packets(originals / file_name), packets(new)
        if one != two or decode_errors(new) or draudio_check(new).returncode != 0:
            print("second run:", file_name, decode_errors(new)[:80])
            moved += 1
    print(f"second run with a longer value: {len(made)} files, {moved} with problems")

    missed = 0
    # MP2 has nothing to say how long it should be, so a clean cut can't be seen.
    for file_name, name in sorted(made.items()):
        if "plain" not in file_name or name == "mp2":
            continue
        cut = tagged / ("cut-" + file_name)
        cut.write_bytes(damage((tagged / file_name).read_bytes(), "cut"))
        if draudio_check(cut).returncode == 0:
            print("cut not found:", file_name)
            missed += 1
    print(f"cut-off copies: {sum('plain' in f and 'mp2' not in f for f in made)} files, {missed} missed")

    shutil.rmtree(work)
    sys.exit(1 if bad or moved or missed else 0)


if __name__ == "__main__":
    main()
