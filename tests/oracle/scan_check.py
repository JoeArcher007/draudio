#!/usr/bin/env python3
"""`draudio scan`, for real, on local copies of real music, which are all it touches.

    scan_check.py SOURCE WORK

SOURCE is the test data's music/ folder, and the draudio-tests.toml above it names the album of
FLACs some checks take two tracks from.
Checks that a run does what its dry run said, that the audio and every other tag survive, that the
tags really bring music to -18 LUFS, and that interruptions, crashes and bad files are survivable.
"""

import hashlib
import json
import os
import re
import resource
import shutil
import signal
import struct
import subprocess
import sys
import time
from pathlib import Path

import mutagen
from mutagen.apev2 import APEv2
from mutagen.flac import FLAC
import mutagen.flac
import mutagen.oggopus
import mutagen.oggvorbis
from mutagen.id3 import RVA2, TALB, TIT2, TXXX
from mutagen.mp4 import MP4, MP4FreeForm
from mutagen.oggopus import OggOpus
from mutagen.wave import WAVE

from workdir import draudio, fresh, rsgain, test_albums

DRAUDIO = draudio()
RSGAIN = rsgain()
# The test data's flac_album, under SOURCE, which main fills in from its draudio-tests.toml.
FLAC_ALBUM = Path()
AUDIO = (".flac", ".m4a", ".mp3", ".ogg", ".opus", ".wav", ".aiff", ".wv", ".oga", ".spx")
failures = []
DAMAGED_LINE = re.compile(r"^ {4}damaged(, left alone)?: ")


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}{'' if ok else ': ' + str(detail)[:300]}", flush=True)
    if not ok:
        failures.append(name)


def fnv(data):
    value = 0xcbf29ce484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    return value


class Run:
    def __init__(self, work):
        self.state = work / "state"
        self.config = work / "config.toml"
        self.config.write_text(f'rsgain_command = "{RSGAIN}"\n')
        self.env = dict(os.environ, XDG_STATE_HOME=str(self.state))

    def scan(self, *args):
        command = [DRAUDIO, "scan", "--config", str(self.config), "--jobs", "4", *map(str, args)]
        return subprocess.run(command, capture_output=True, text=True, env=self.env)

    def journal_entries(self):
        folder = self.state / "draudio/journal"
        return list(folder.iterdir()) if folder.exists() else []

    def records(self):
        return sorted((self.state / "draudio/runs").glob("*.jsonl"))


def audio_files(root):
    return sorted(p for p in root.rglob("*") if p.is_file() and p.suffix.lower() in AUDIO)


def contents(root):
    return {p: hashlib.sha256(p.read_bytes()).hexdigest() for p in audio_files(root)}


def packets(path):
    lines = subprocess.run(
        ["ffmpeg", "-v", "quiet", "-i", str(path), "-map", "0:a", "-c", "copy", "-f", "framemd5", "-"],
        capture_output=True, text=True,
    ).stdout.splitlines()
    return [line.split(",")[5].strip() for line in lines if line and line[0] != "#"]


def text_of(value):
    """Text as text. Anything else, such as cover art, as a hash of its bytes."""
    if not isinstance(value, bytes):
        return str(value)
    try:
        return value.decode()
    except UnicodeDecodeError:
        return hashlib.sha256(value).hexdigest()


def tags_of(path):
    """Every tag, with values as text and keys upper case."""
    audio = mutagen.File(path)
    found = {}
    for key, value in (audio.tags or {}).items():
        key = key.replace("----:com.apple.iTunes:", "").replace("TXXX:", "").upper()
        if isinstance(value, list):
            value = [text_of(v) for v in value]
        found[key] = value[0] if isinstance(value, list) and len(value) == 1 else str(value)[:80]
    return found


def predicted(output, root):
    """What a verbose dry run says each file will end up with: {file name: {tag: value}}."""
    result = {}
    name = None
    for line in output.splitlines():
        match = re.match(r"^ {8}(\S+)\s+.* -> (.*) \[\w+\]$", line)
        if match and name:
            result[name][match[1].upper()] = match[2]
        elif line.startswith("    ") and not line.startswith("     ") and not DAMAGED_LINE.match(line):
            name = line.strip()
            result[name] = {}
    return result


def is_gain(key):
    return key.startswith("REPLAYGAIN_") or key.startswith("R128_")


def test_real_run(run, work, source):
    print("A real run on a copy of the real albums")
    music = work / "music"
    subprocess.run(["cp", "-a", "--reflink=auto", str(source), str(music)], check=True)
    files = audio_files(music)
    before_bytes = contents(music)
    before_packets = {p: packets(p) for p in files}
    before_tags = {p: tags_of(p) for p in files}

    dry = run.scan("--dry-run", "--verbose", music)
    check("the dry run finishes", dry.returncode == 0, dry.stderr or dry.stdout[-300:])
    check("the dry run changes nothing", contents(music) == before_bytes)
    plan = predicted(dry.stdout, music)

    real = run.scan(music)
    check("the run finishes", real.returncode == 0, real.stderr or real.stdout[-400:])
    check("it changes every file", f"Changed {len(files)} files" in real.stdout, real.stdout[-300:])

    wrong = []
    for path in files:
        tags = tags_of(path)
        for key, value in plan.get(path.name, {}).items():
            if tags.get(key) != value:
                wrong.append((path.name, key, tags.get(key), value))
    check("every tag is what the dry run said", not wrong and len(plan) == len(files), wrong[:3])

    moved = [p.name for p in files if packets(p) != before_packets[p]]
    check("every audio packet is unchanged", not moved, moved[:3])
    lost = []
    for path in files:
        now = {k: v for k, v in tags_of(path).items() if not is_gain(k)}
        then = {k: v for k, v in before_tags[path].items() if not is_gain(k)}
        if now != then:
            lost.append((path.name, set(now.items()) ^ set(then.items())))
    check("every other tag is unchanged", not lost, lost[:2])

    bad = [p.name for p in files if p.suffix == ".flac" and subprocess.run(
        ["flac", "--test", "--silent", str(p)], capture_output=True).returncode != 0]
    check("flac --test passes on every FLAC", not bad, bad[:3])
    health = subprocess.run([DRAUDIO, "check", str(music)], capture_output=True, text=True)
    check("draudio check passes", health.returncode == 0, health.stdout[-200:])
    check("no undo entries are left", not run.journal_entries())
    temp = [p for p in music.rglob(".*draudio*")]
    check("no temporary files are left", not temp, temp[:2])

    settled = contents(music)
    again = run.scan(music)
    check("a second run changes nothing", "Changed 0 files" in again.stdout, again.stdout[-200:])
    check("a second run leaves every byte", contents(music) == settled)
    only = run.scan("--missing-only", music)
    check("--missing-only skips complete albums", "Measuring 0 albums" in only.stdout, only.stdout[-200:])

    # What it's all for: with the tags applied, music should measure -18 LUFS.
    readings = []
    for path in [p for p in files if p.suffix == ".flac"][::9]:
        log = subprocess.run(
            ["ffmpeg", "-nostats", "-i", str(path), "-af", "volume=replaygain=track,ebur128=framelog=quiet",
             "-f", "null", "-"], capture_output=True, text=True).stderr
        match = re.findall(r"I:\s+(-?[\d.]+) LUFS", log)
        readings.append(float(match[-1]) if match else None)
    off = [r for r in readings if r is None or abs(r + 18) > 0.6]
    check(f"tracks measure -18 LUFS once applied ({readings})", readings and not off, readings)
    return music


def test_formats(run, work, music):
    print("The same two tracks in every format, as copies of one release")
    flacs = sorted((music / FLAC_ALBUM).rglob("*.flac"))[:2]
    formats = {
        "flac": (".flac", ["-c:a", "flac"]),
        "mp3": (".mp3", ["-c:a", "libmp3lame", "-q:a", "2"]),
        "m4a": (".m4a", ["-c:a", "aac", "-vn"]),
        "vorbis": (".ogg", ["-c:a", "libvorbis", "-vn"]),
        "opus": (".opus", ["-c:a", "libopus", "-vn"]),
        "wavpack": (".wv", ["-c:a", "wavpack", "-vn"]),
        "wav": (".wav", ["-c:a", "pcm_s16le", "-vn"]),
    }
    root = work / "formats"
    for name, (suffix, codec) in formats.items():
        folder = root / name
        folder.mkdir(parents=True)
        for index, flac in enumerate(flacs):
            subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-i", str(flac), "-t", "40", "-map", "0:a",
                            *codec, str(folder / f"{index + 1:02}{suffix}")], check=True)
    before = {p: packets(p) for p in audio_files(root)}
    real = run.scan(root)
    check("every format is tagged", real.returncode == 0 and "failed" in real.stdout, real.stdout[-500:])
    moved = [p.name for p in before if packets(p) != before[p]]
    check("every packet is unchanged", not moved, moved)

    opus = sorted((root / "opus").iterdir())
    tags = tags_of(opus[0])
    measured = subprocess.run([RSGAIN, "custom", "-O", "-s", "s", "-a", "-c", "n", "-l", "-23", *map(str, opus)],
                              capture_output=True, text=True).stdout.splitlines()
    gain = float(measured[1].split("\t")[2])
    check("Opus gets R128 tags from a -23 LUFS scan", tags.get("R128_TRACK_GAIN") == str(round(gain * 256)),
          (tags.get("R128_TRACK_GAIN"), gain))
    check("Opus has no REPLAYGAIN tags", not any(k.startswith("REPLAYGAIN") for k in tags), tags)
    print("   ", [line for line in real.stdout.splitlines() if " files" in line and "formats" not in line][:3])


def test_interrupted(run, work, source):
    print("Ctrl-C partway through")
    music = work / "interrupted"
    subprocess.run(["cp", "-a", "--reflink=auto", str(source), str(music)], check=True)
    process = subprocess.Popen(
        [DRAUDIO, "scan", "--config", str(run.config), "--jobs", "1", str(music)],
        env=run.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True,
    )
    time.sleep(3)
    os.killpg(process.pid, signal.SIGINT)
    output, _ = process.communicate(timeout=120)
    check("it exits with 130", process.returncode == 130, (process.returncode, output[-200:]))

    albums = {}
    for path in audio_files(music):
        tagged = any(is_gain(key) for key in tags_of(path))
        albums.setdefault(path.parent, set()).add(tagged)
    mixed = [folder.name for folder, states in albums.items() if len(states) > 1]
    check("no album is half tagged", not mixed, mixed)
    done = sum(states == {True} for states in albums.values())
    print(f"    {done} of {len(albums)} albums were finished when it stopped")
    check("no undo entries are left", not run.journal_entries())
    rest = run.scan(music)
    check("running it again finishes the job", rest.returncode == 0, rest.stdout[-200:])
    untagged = [p.name for p in audio_files(music) if not any(is_gain(k) for k in tags_of(p))]
    check("every file ends up tagged", not untagged, untagged[:3])


def id3v23(frames, padding):
    """An ID3v2.3 tag by hand, because mutagen won't write RGAD or upgrade-worthy frames."""
    body = b"".join(name + struct.pack(">I", len(data)) + b"\0\0" + data for name, data in frames)
    size = len(body) + padding
    return b"ID3\x03\0\0" + bytes((size >> shift) & 0x7f for shift in (21, 14, 7, 0)) + body + bytes(padding)


def text_frame(name, value):
    return name, b"\0" + value.encode()


def user_frame(key, value):
    return b"TXXX", b"\0" + key.encode() + b"\0" + value.encode()


def id3v1(title):
    field = lambda text: text.encode().ljust(30, b"\0")
    return b"TAG" + field(title) + field("Old Artist") + field("Messy MP3s") + b"1999" + field("old comment") + b"\x11"


def lyrics3(text):
    block = b"LYRICSBEGIN" + b"LYR%05d" % len(text) + text.encode()
    return block + b"%06dLYRICS200" % len(block)


def encode(flac, target, *codec):
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-t", "30", "-i", str(flac), "-map", "0:a",
                    "-map_metadata", "-1", *codec, str(target)], check=True)


def make_messy(root, flacs):
    """Every kind of mess a real library holds, in six formats, each its own album. Returns what
    the audio was before junk went on the end of it, since FFmpeg reads that junk as audio."""
    baseline = {}
    for name in ("flac", "mp3", "m4a", "opus", "wavpack", "wav"):
        (root / name).mkdir(parents=True)

    for index, source in enumerate(flacs):
        target = root / "flac" / f"{index + 1:02}.flac"
        subprocess.run(["cp", "--reflink=auto", str(source), str(target)], check=True)
        target.chmod(0o644)
        subprocess.run(["metaflac",
                        "--set-tag=replaygain_track_gain=-12.5",
                        "--set-tag=REPLAYGAIN_TRACK_GAIN=-3.50 dB",
                        "--set-tag=Replaygain_Track_Peak=0.98855591",
                        "--set-tag=REPLAYGAIN_ALBUM_GAIN=+1.20 dB",
                        "--set-tag=REPLAYGAIN_REFERENCE_LOUDNESS=89.0 dB",
                        "--set-tag=REPLAYGAIN_TRACK_RANGE=12.00 dB",
                        "--set-tag=REPLAYGAIN_ALGORITHM=ITU-R BS.1770",
                        "--set-tag=replaygain_track_minmax=100,200",
                        "--set-tag=R128_TRACK_GAIN=-1234", str(target)], check=True)
    first = root / "flac" / "01.flac"
    baseline[first] = packets(first)
    first.write_bytes(first.read_bytes() + id3v1("Old Title"))

    for index, source in enumerate(flacs):
        plain = root / "mp3" / f"plain{index}.mp3"
        encode(source, plain, "-c:a", "libmp3lame", "-b:a", "192k", "-id3v2_version", "0")
        frames = [
            text_frame(b"TIT2", f"Track {index}"), text_frame(b"TPE1", "Someone"), text_frame(b"TALB", "Messy MP3s"),
            user_frame("replaygain_track_gain", "+0.99 dB"),
            user_frame("REPLAYGAIN_TRACK_PEAK", "0.98855591"),
            user_frame("REPLAYGAIN_TRACK_RANGE", "9.00 dB"),
            user_frame("REPLAYGAIN_ALGORITHM", "ITU-R BS.1770"),
            user_frame("MP3GAIN_UNDO", "+003,+003,N"),
            (b"RGAD", bytes(8)),
            (b"RVA2", b"track\0\x01\xfa\x00\x00"),
            (b"RVA2", b"mine\0\x01\x06\x00\x00"),
        ]
        # One with room in its tag and one without, so that both ways of writing get used.
        tag = id3v23(frames, 8192 if index == 0 else 0)
        audio = plain.read_bytes()
        target = root / "mp3" / f"{index + 1:02}.mp3"
        baseline[target] = packets(plain)
        plain.unlink()
        tail = lyrics3("Some old lyrics") + id3v1(f"Track {index}")
        target.write_bytes(tag + audio + tail)

    for index, source in enumerate(flacs):
        target = root / "m4a" / f"{index + 1:02}.m4a"
        encode(source, target, "-c:a", "aac", "-b:a", "192k", "-vn")
        audio = MP4(target)
        audio["\xa9alb"] = ["Messy M4As"]
        audio["----:com.apple.iTunes:replaygain_track_gain"] = [MP4FreeForm(b"+0.99 dB")]
        audio["----:com.apple.iTunes:REPLAYGAIN_TRACK_MINMAX"] = [MP4FreeForm(b"100,200")]
        audio["----:com.apple.iTunes:iTunNORM"] = [MP4FreeForm(b" 00000100 00000100")]
        audio.save()

        target = root / "opus" / f"{index + 1:02}.opus"
        encode(source, target, "-c:a", "libopus", "-b:a", "128k", "-vn")
        audio = OggOpus(target)
        audio["ALBUM"] = "Messy Opus"
        audio["REPLAYGAIN_TRACK_GAIN"] = "-3.00 dB"
        audio["r128_track_gain"] = "999"
        audio.save()

        target = root / "wavpack" / f"{index + 1:02}.wv"
        encode(source, target, "-c:a", "wavpack", "-vn")
        audio = APEv2()
        audio["Album"] = "Messy WavPack"
        audio["replaygain_track_gain"] = "+0.99 dB"
        audio["Replaygain_Algorithm"] = "ITU-R BS.1770"
        audio.save(target)

        target = root / "wav" / f"{index + 1:02}.wav"
        encode(source, target, "-c:a", "pcm_s16le", "-vn")
        audio = WAVE(target)
        audio.add_tags()
        audio.tags.add(TALB(encoding=3, text=["Messy WAVs"]))
        audio.tags.add(TIT2(encoding=3, text=[f"Track {index}"]))
        audio.tags.add(TXXX(encoding=3, desc="replaygain_track_gain", text=["+0.99 dB"]))
        audio.tags.add(RVA2(desc="album", channel=1, gain=-3, peak=1))
        audio.save(v2_version=3)
    return baseline


def raw_id3(path):
    data = path.read_bytes()
    size = 0
    for byte in data[6:10]:
        size = (size << 7) | byte
    return data[:10 + size]


STANDARD = {"REPLAYGAIN_TRACK_GAIN", "REPLAYGAIN_TRACK_PEAK", "REPLAYGAIN_ALBUM_GAIN", "REPLAYGAIN_ALBUM_PEAK"}


def test_messy_library(run, work, music):
    print("Scan, clean, write and prove a messy library")
    flacs = sorted((music / FLAC_ALBUM).rglob("*.flac"))[:2]
    root = work / "messy"
    baseline = make_messy(root, flacs)
    files = audio_files(root)
    before_packets = {p: packets(p) for p in files}
    before_tags = {p: tags_of(p) for p in files}
    before_health = subprocess.run([DRAUDIO, "check", str(root)], capture_output=True, text=True).stdout

    dry = run.scan("--dry-run", root)
    check("the dry run says it would clean", "Would clean:" in dry.stdout, dry.stdout[-500:])
    check("the dry run writes nothing", {p: packets(p) for p in files} == before_packets)

    real = run.scan(root)
    print("\n".join("    " + line for line in real.stdout.splitlines()[-16:]))
    check("the run finishes", real.returncode == 0, real.stderr or real.stdout[-500:])
    check("it reports its stages", all(word in real.stdout for word in ("Written:", "Cleaned:", "Proved:")))
    check(f"every one of the {len(files)} files is proved",
          re.search(rf"\b{len(files)} files as healthy after writing", real.stdout), real.stdout[-500:])

    for path in files:
        tags = tags_of(path)
        gain = {key for key in tags if is_gain(key)}
        if path.suffix == ".opus":
            wanted = {"R128_TRACK_GAIN", "R128_ALBUM_GAIN"}
        elif path.suffix == ".flac":
            wanted = STANDARD | {"R128_TRACK_GAIN"}  # outside Opus, it isn't ours to touch
        else:
            wanted = STANDARD
        check(f"{path.parent.name}/{path.name} ends up with exactly the right tags", gain == wanted, gain ^ wanted)
    first_flac = tags_of(root / "flac" / "01.flac")
    check("a value with no unit becomes the standard form", first_flac["REPLAYGAIN_TRACK_GAIN"].endswith(" dB"), first_flac)
    check("R128 outside Opus is left alone", first_flac["R128_TRACK_GAIN"] == "-1234", first_flac)
    check("the two disagreeing gains are now one", isinstance(first_flac["REPLAYGAIN_TRACK_GAIN"], str))

    for name in ("01.mp3", "02.mp3"):
        path = root / "mp3" / name
        tags, raw = tags_of(path), raw_id3(path)
        check(f"{name}: the tag is v2.4", raw[3] == 4, raw[3])
        check(f"{name}: RGAD is gone", b"RGAD" not in raw)
        check(f"{name}: the track RVA2 is gone, and someone's own stays",
              "RVA2:TRACK" not in tags and "RVA2:MINE" in tags, list(tags))
        check(f"{name}: MP3GAIN_UNDO stays", tags.get("MP3GAIN_UNDO") == "+003,+003,N", list(tags))
        data = path.read_bytes()
        check(f"{name}: ID3v1 and Lyrics3 are gone", data[-128:-125] != b"TAG" and b"LYRICS200" not in data[-300:])
        check(f"{name}: the lyrics moved into the tag", any("USLT" in key for key in tags), list(tags))
    check("the ID3v1 tag on a FLAC is gone", (root / "flac" / "01.flac").read_bytes()[-128:-125] != b"TAG")
    check("iTunes' own tag stays", "ITUNNORM" in tags_of(root / "m4a" / "01.m4a"))
    check("the RVA2 in a WAV is gone", not any("RVA2" in key for key in tags_of(root / "wav" / "01.wav")))

    moved = [p.name for p in files if packets(p) != baseline.get(p, before_packets[p])]
    check("every audio packet is what was encoded", not moved, moved)
    lost = []
    for path in files:
        now = {k: v for k, v in tags_of(path).items() if not is_gain(k)}
        then = {k: v for k, v in before_tags[path].items() if not is_gain(k)}
        gone = {k: v for k, v in then.items() if now.get(k) != v and not k.startswith("RVA2:") and k not in ("TDRC", "COMM", "TYER")}
        if gone:
            lost.append((path.name, gone))
    check("no other tag was lost", not lost, lost[:2])

    after_health = subprocess.run([DRAUDIO, "check", str(root)], capture_output=True, text=True)
    check("draudio check passes", after_health.returncode == 0, after_health.stdout[-300:])
    levels = lambda text: [line.strip() for line in text.splitlines() if line.startswith("    ")]
    check("every file is proved as far as it was", levels(after_health.stdout) == levels(before_health),
          (levels(before_health), levels(after_health.stdout)))
    check("no undo entries are left", not run.journal_entries())
    check("no temporary files are left", not list(root.rglob(".*draudio*")))

    settled = contents(root)
    again = run.scan(root)
    check("a second run changes nothing", "Changed 0 files" in again.stdout, again.stdout[-300:])
    check("a second run leaves every byte", contents(root) == settled)



def damaged_album(work, source, name):
    """A three-track album whose first track has one bit flipped halfway through its audio."""
    folders = sorted({p.parent for p in source.rglob("*.flac")})
    folder = next(f for f in folders if len(list(f.glob("*.flac"))) >= 3)
    album = work / name / "album"
    album.mkdir(parents=True)
    for flac in sorted(folder.glob("*.flac"))[:3]:
        shutil.copy2(flac, album)
        (album / flac.name).chmod(0o644)
    tracks = audio_files(album)
    data = bytearray(tracks[0].read_bytes())
    data[len(data) // 2] ^= 0x10
    tracks[0].write_bytes(data)
    return album, tracks


def album_gain_of(paths):
    """rsgain's album gain for these files, run here the way draudio runs it."""
    out = subprocess.run([RSGAIN, "custom", "-O", "-s", "s", "-a", "-l", "-18", "-c", "p", "-m", "0", *map(str, paths)],
                         capture_output=True, text=True, check=True).stdout
    row = next(line for line in out.splitlines() if line.startswith("Album\t"))
    return f"{float(row.split(chr(9))[2]):.2f} dB"


def ending_of(run, album):
    """How each file of `album` ended in the latest record, by name."""
    lines = lines_of(run.records()[-1])
    finished = [line for line in lines if line["type"] == "finished" and line["album"].endswith(str(album))]
    return {Path(f["path"]).name: f for f in finished[-1]["files"]} if finished else {}


def test_damaged(run, work, source):
    print("A damaged file under each skip_damaged: left alone, its album left alone, or tagged")
    for mode in ("file", "album", "nothing"):
        album, tracks = damaged_album(work, source, f"damaged-{mode}")
        before = {path: path.read_bytes() for path in tracks}
        config = work / f"damaged-{mode}.toml"
        config.write_text(run.config.read_text() + f'skip_damaged = "{mode}"\n')
        real = subprocess.run([DRAUDIO, "scan", "--config", str(config), "--jobs", "4", str(album)],
                              capture_output=True, text=True, env=run.env)
        endings = ending_of(run, album)
        hurt = endings.get(tracks[0].name, {})
        gains = {(FLAC(path).get("REPLAYGAIN_ALBUM_GAIN") or [None])[0] for path in tracks[1:]}
        check(f"{mode}: the run doesn't fail", real.returncode == 0, real.stdout[-300:] + real.stderr[-300:])
        check(f"{mode}: the record names the damage", "damaged" in hurt and hurt["damaged"], hurt)
        if mode == "file":
            check("file: it's left exactly as it was", tracks[0].read_bytes() == before[tracks[0]])
            check("file: and said so", f"damaged, left alone: {tracks[0].name}" in real.stdout, real.stdout[-400:])
            check("file: the rest are tagged", all(any(is_gain(k) for k in tags_of(t)) for t in tracks[1:]))
            check("file: their album gain leaves it out", gains == {album_gain_of(tracks[1:])},
                  (gains, album_gain_of(tracks[1:]), album_gain_of(tracks)))
            check("file: it's on record as skipped", hurt.get("outcome") == "skipped", hurt)
        elif mode == "album":
            check("album: every file is left as it was", all(path.read_bytes() == before[path] for path in tracks))
            check("album: and said why", "files, left alone, because 1 has damaged audio" in real.stdout,
                  real.stdout[-400:])
            check("album: all of them are on record as skipped",
                  [endings.get(t.name, {}).get("outcome") for t in tracks] == ["skipped"] * 3, endings)
        else:
            check("nothing: every file is tagged", all(any(is_gain(k) for k in tags_of(t)) for t in tracks))
            check("nothing: it's reported as damaged", f"damaged: {tracks[0].name}" in real.stdout, real.stdout[-400:])
            check("nothing: the album gain is all three's", gains == {album_gain_of(tracks)},
                  (gains, album_gain_of(tracks)))
            check("nothing: it's on record as written", hurt.get("outcome") == "written", hurt)
            check("nothing: it isn't put back", "put back" not in real.stdout, real.stdout[-300:])


def box_set(work, source, name, release, flat=False):
    """Four real tracks as a release of two discs, two tracks each, in DISC folders, or all in one
    folder when `flat`. Returns the folder and each disc's files."""
    box = work / name / "Paper Lanterns Box"
    flacs = sorted((source / FLAC_ALBUM).rglob("*.flac"))[:4]
    assert len(flacs) == 4
    discs = {1: [], 2: []}
    for index, flac in enumerate(flacs):
        disc, track = index // 2 + 1, index % 2 + 1
        folder = box if flat else box / f"DISC 0{disc}"
        folder.mkdir(parents=True, exist_ok=True)
        target = folder / f"0{disc}-0{track}.flac"
        shutil.copy2(flac, target)
        target.chmod(0o644)
        tags = FLAC(target)
        for key in list(tags.keys()):
            if is_gain(key.upper()) or key.upper().startswith("MUSICBRAINZ_") or key.upper() in (
                    "DISCNUMBER", "DISCTOTAL", "TOTALDISCS", "TRACKNUMBER", "TRACKTOTAL", "TOTALTRACKS"):
                del tags[key]
        tags["ALBUM"] = "Paper Lanterns Box"
        tags["ALBUMARTIST"] = "Paper Lanterns"
        tags["MUSICBRAINZ_ALBUMID"] = release
        tags["DISCNUMBER"] = f"{disc}/2"
        tags["TRACKNUMBER"] = str(track)
        tags.save()
        discs[disc].append(target)
    return box, discs


def album_gains(paths):
    return {(FLAC(path).get("REPLAYGAIN_ALBUM_GAIN") or [None])[0] for path in paths}


def test_discs_apart(run, work, source):
    print("A release whose discs are apart: an album gain a disc, set and taken back by command")
    release = "5d3a4f0e-1c2b-4a5d-9e8f-00000000b0c5"
    config = work / "discs-apart.toml"
    config.write_text(run.config.read_text())

    def settings(*args):
        return subprocess.run([DRAUDIO, "settings", "--config", str(config), *map(str, args)],
                              capture_output=True, text=True, env=run.env)

    def scan(*args):
        return subprocess.run([DRAUDIO, "scan", "--config", str(config), "--jobs", "4", *map(str, args)],
                              capture_output=True, text=True, env=run.env)

    # As every release is: one album, all discs.
    box, discs = box_set(work, source, "discs-together", release)
    both = discs[1] + discs[2]
    whole = album_gain_of(both)
    apart = {disc: album_gain_of(files) for disc, files in discs.items()}
    check("the two discs measure apart differently from together", whole not in apart.values(), (whole, apart))
    real = scan(box)
    check("together: the run finishes", real.returncode == 0, real.stdout[-300:] + real.stderr[-300:])
    check("together: one album", "Measuring 1 albums" in real.stdout, real.stdout[-300:])
    check("together: every track has the album gain of all four", album_gains(both) == {whole},
          (album_gains(both), whole))

    # Set apart by command, by the release ID the files hold.
    before = config.read_text()
    said = settings("discs-apart", box)
    check("discs-apart finishes", said.returncode == 0, said.stdout[-300:] + said.stderr[-300:])
    check("and saves the release, on one line", config.read_text() == before + f'discs_apart = ["{release}"]\n',
          config.read_text()[-200:])
    check("and says what it did", f"Each disc of Paper Lanterns Box ({release})" in said.stdout, said.stdout)
    again = settings("discs-apart", discs[2][0])
    check("a second time, it's already so", again.returncode == 0 and "is already an album a disc" in again.stdout
          and config.read_text().count(release) == 1, again.stdout + again.stderr)
    shown = settings()
    check("settings shows it", release in shown.stdout and "discs_apart" in shown.stdout, shown.stdout[-400:])

    # Each disc is now an album of its own, and the tags written before change to match.
    real = scan("--verbose", box)
    check("apart: the run finishes", real.returncode == 0, real.stdout[-300:] + real.stderr[-300:])
    check("apart: two albums", "Measuring 2 albums" in real.stdout, real.stdout[-300:])
    check("apart: each named with its disc", ", disc 1:" in real.stdout and ", disc 2:" in real.stdout,
          real.stdout[-600:])
    for disc, files in discs.items():
        check(f"apart: disc {disc}'s album gain is its own tracks'", album_gains(files) == {apart[disc]},
              (album_gains(files), apart[disc], whole))
    settled = contents(box)
    check("apart: a second run changes nothing", "Changed 0 files" in scan(box).stdout and contents(box) == settled)

    # A dry run of the same release with both discs in one folder agrees.
    flat, flat_discs = box_set(work, source, "discs-flat", release, flat=True)
    dry = scan("--dry-run", "--verbose", flat)
    check("flat: two albums in one folder", "Measuring 2 albums" in dry.stdout, dry.stdout[-300:])
    plan = predicted(dry.stdout, flat)
    for disc, files in flat_discs.items():
        gains = {plan.get(f.name, {}).get("REPLAYGAIN_ALBUM_GAIN") for f in files}
        check(f"flat: disc {disc} would get its own album gain", gains == {apart[disc]}, (gains, apart[disc]))

    # And back together, by command: the next scan gives all four one album gain again.
    said = settings("discs-together", box / "DISC 01")
    check("discs-together finishes", said.returncode == 0, said.stdout[-300:] + said.stderr[-300:])
    # Taken out, a setting goes back to a comment, as any setting does.
    back = before + "# discs_apart = []\n"
    check("and takes the release out, leaving it a comment", config.read_text() == back,
          config.read_text()[-200:])
    check("and says so", "are one album again" in said.stdout, said.stdout)
    real = scan(box)
    check("together again: one album gain", real.returncode == 0 and album_gains(both) == {whole},
          (album_gains(both), whole, real.stdout[-300:]))

    # What isn't a release of several discs is left as it was, and said why.
    single = work / "discs-single"
    single.mkdir()
    for index, flac in enumerate(discs[1]):
        target = single / f"0{index + 1}.flac"
        shutil.copy2(flac, target)
        tags = FLAC(target)
        tags["MUSICBRAINZ_ALBUMID"] = "5d3a4f0e-1c2b-4a5d-9e8f-0000000051e1"
        tags["DISCNUMBER"] = "1/1"
        if index == 1:
            del tags["MUSICBRAINZ_ALBUMID"]
        tags.save()
    said = settings("discs-apart", single)
    check("one disc: nothing changes", said.returncode == 0 and config.read_text() == back,
          said.stdout + said.stderr)
    check("one disc: and it's said why", "has one disc, so it's one album either way" in said.stdout
          and "1 file has no MusicBrainz release ID" in said.stdout, said.stdout)
    said = settings("set", "discs_apart", "Paper Lanterns Box")
    check("a name isn't an ID", said.returncode != 0 and config.read_text() == back and "isn't one" in said.stderr,
          said.stdout + said.stderr)
    said = settings("set", "discs_apart", f"{release.upper()}, 5d3a4f0e-1c2b-4a5d-9e8f-0000000051e1")
    check("set takes IDs, in any case", said.returncode == 0 and f'"{release}", ' in config.read_text(),
          said.stdout + said.stderr + config.read_text()[-200:])
    said = settings("reset", "discs_apart")
    check("and reset takes them out", said.returncode == 0 and config.read_text() == back,
          said.stdout + said.stderr)
    nothing = work / "discs-none"
    nothing.mkdir()
    said = settings("discs-apart", nothing)
    check("a folder with no audio is an error", said.returncode != 0 and config.read_text() == back,
          said.stdout + said.stderr)


def flac_gains(path):
    """A FLAC's gain tags, by upper-case name, as a list of values."""
    found = {}
    for key, value in FLAC(path).tags or []:
        if key.upper().startswith(("REPLAYGAIN_", "R128_")):
            found.setdefault(key.upper(), []).append(value)
    return found


def flac_others(path):
    return sorted((k.upper(), v) for k, v in FLAC(path).tags or [] if not k.upper().startswith(("REPLAYGAIN_", "R128_")))


def test_undo(run, work, source):
    print("Undo puts back every value a run changed, and nothing else")
    music = small_library(work, source, "undo", albums=2)
    tracks = audio_files(music)
    planted = [
        {"replaygain_track_gain": ["-9.99 dB"]},
        {"REPLAYGAIN_TRACK_GAIN": ["-1.00 dB", "-1.00 dB"], "REPLAYGAIN_REFERENCE_LOUDNESS": ["89.0 dB"]},
        {"REPLAYGAIN_ALBUM_GAIN": ["-2.00 dB", "-3.00 dB"]},
    ]
    for track, tags in zip(tracks, planted):
        flac = FLAC(track)
        for key, values in tags.items():
            flac[key] = values
        flac.save()
    before = {track: flac_gains(track) for track in tracks}
    others = {track: flac_others(track) for track in tracks}
    sound = {track: packets(track) for track in tracks}

    real = run.scan(music)
    check("the scan writes them all", real.returncode == 0 and all(flac_gains(t) != before[t] for t in tracks),
          real.stdout[-300:])
    scan_record = run.records()[-1]
    undo = subprocess.run([DRAUDIO, "undo", "--config", str(run.config), scan_record.name],
                          capture_output=True, text=True, env=run.env)
    check("the undo runs", undo.returncode == 0, undo.stdout[-400:] + undo.stderr[-300:])
    expected = dict(before)
    # Held twice over with the same value, it comes back once; with two values, the first comes back.
    expected[tracks[1]] = {**before[tracks[1]], "REPLAYGAIN_TRACK_GAIN": ["-1.00 dB"]}
    expected[tracks[2]] = {**before[tracks[2]], "REPLAYGAIN_ALBUM_GAIN": ["-2.00 dB"]}
    check("every old value is back", all(flac_gains(t) == expected[t] for t in tracks),
          [(t.name, flac_gains(t), expected[t]) for t in tracks if flac_gains(t) != expected[t]][:2])
    check("and it says which got only their first", "1 held a tag more than once before" in undo.stdout,
          undo.stdout[-400:])
    check("no other tag moved", all(flac_others(t) == others[t] for t in tracks))
    check("the audio is untouched", all(packets(t) == sound[t] for t in tracks))
    check("each write was proved", f"{len(tracks)} files as healthy after writing as before" in undo.stdout,
          undo.stdout[-300:])
    check("no undo entries are left", not run.journal_entries())
    resumed = run.scan("--resume", "--dry-run", music)
    check("--resume measures the albums again", "Measuring 2 albums" in resumed.stdout, resumed.stdout[-300:])

    print("Undo leaves alone a file changed since, and can itself be undone")
    redo = subprocess.run([DRAUDIO, "undo", "--config", str(run.config), run.records()[-1].name],
                          capture_output=True, text=True, env=run.env)
    scanned = {track: flac_gains(track) for track in tracks}
    check("undoing the undo puts the scan's values back", redo.returncode == 0
          and all(scanned[t] != expected[t] for t in tracks), redo.stdout[-300:])
    flac = FLAC(tracks[3])
    flac["REPLAYGAIN_TRACK_GAIN"] = "+1.00 dB"
    flac.save()
    mine = subprocess.run([DRAUDIO, "undo", "--config", str(run.config), scan_record.name],
                          capture_output=True, text=True, env=run.env)
    check("a file changed since is left alone", f"changed since: {tracks[3].name}" in mine.stdout
          and flac_gains(tracks[3])["REPLAYGAIN_TRACK_GAIN"] == ["+1.00 dB"], mine.stdout[-400:])
    check("which fails the undo", mine.returncode == 1)
    check("and the rest are put back", all(flac_gains(t) == expected[t] for t in tracks[:3]))


def test_everything(run, work, source):
    print("One run that does everything: --graphs --inspect -v")
    plain = small_library(work, source, "plain", albums=1)
    full = small_library(work, source, "everything", albums=1)
    planned = predicted(run.scan("--dry-run", "-v", plain).stdout, plain)
    dry = run.scan("--dry-run", "--inspect", "-v", full)
    check("--inspect doesn't change what a dry run plans", predicted(dry.stdout, full) == planned,
          (predicted(dry.stdout, full), planned))
    real = run.scan("--graphs", "--inspect", "-v", full)
    tracks = audio_files(full)
    check("it runs", real.returncode == 0, real.stdout[-300:])
    check("every file is tagged", all(any(is_gain(k) for k in tags_of(t)) for t in tracks))
    check("every file gets a graph", all(graph_of(t).is_file() for t in tracks))
    blocks = real.stdout.count("        Whole: ")
    check("every file gets inspect's report", blocks == len(tracks), f"{blocks} of {len(tracks)}")
    check("with its graph named in it", real.stdout.count("        Graph: ") == len(tracks), real.stdout[-400:])
    check("and its changes under the same name", all(real.stdout.count(f"    {t.name}\n") == 1 for t in tracks),
          real.stdout[-600:])


def flac_blocks(path):
    """A FLAC's metadata block kinds, and where its audio starts, read without any draudio code."""
    data = path.read_bytes()
    at = data.index(b"fLaC") + 4
    kinds = []
    while True:
        head, length = data[at], int.from_bytes(data[at + 1:at + 4], "big")
        kinds.append(head & 0x7F)
        at += 4 + length
        if head & 0x80:
            return kinds, at


def test_tidy(run, work, source):
    print("force_tidy lays out files whose tags are already right, and changes nothing else")
    music = small_library(work, source, "tidy", albums=2)
    tracks = audio_files(music)
    first = run.scan(music)
    check("a first scan writes the tags", first.returncode == 0, first.stdout[-300:])
    # As Picard leaves them: a picture, and the padding saved back at the end.
    for track in tracks:
        flac = FLAC(track)
        picture = mutagen.flac.Picture()
        picture.type, picture.mime, picture.data = 3, "image/png", bytes(range(256)) * 400
        flac.add_picture(picture)
        flac.save()
    kinds = {track: flac_blocks(track)[0] for track in tracks}
    check("the padding is apart from the tags", all(k[k.index(4) + 1] != 1 for k in kinds.values()), kinds)
    before = {track: (track.read_bytes()[flac_blocks(track)[1]:], FLAC(track).tags.as_dict(),
                      [p.data for p in FLAC(track).pictures]) for track in tracks}
    plain = run.scan(music)
    check("with force_tidy off, nothing is written", "Changed 0 files" in plain.stdout, plain.stdout[-300:])
    config = work / "tidy.toml"
    config.write_text(run.config.read_text() + "force_tidy = true\n")
    scan = lambda *args: subprocess.run([DRAUDIO, "scan", "--config", str(config), *map(str, args)],
                                        capture_output=True, text=True, env=run.env)
    dry = scan("--dry-run", music)
    check("a dry run says what it would tidy", f"{len(tracks)} files tidied" in dry.stdout, dry.stdout[-400:])
    tidied = scan(music)
    check("with it on, every file is tidied", tidied.returncode == 0
          and f"{len(tracks)} files tidied" in tidied.stdout, tidied.stdout[-400:])
    after = {track: (track.read_bytes()[flac_blocks(track)[1]:], FLAC(track).tags.as_dict(),
                     [p.data for p in FLAC(track).pictures]) for track in tracks}
    kinds = {track: flac_blocks(track)[0] for track in tracks}
    check("its padding is right after the tags", all(k[k.index(4) + 1] == 1 for k in kinds.values()), kinds)
    check("and its audio, tags and picture are as they were", after == before)
    check("each tidy was proved", f"{len(tracks)} files as healthy after writing as before" in tidied.stdout,
          tidied.stdout[-300:])
    again = scan(music)
    check("a tidy file is left alone", "Changed 0 files" in again.stdout, again.stdout[-300:])


def ogg_room(path):
    """How many bytes follow the comments in an Ogg Vorbis or Opus file, read without draudio."""
    data = path.read_bytes()
    packets, packet, at = [], b"", 0
    while at < len(data) and len(packets) < 2:
        count = data[at + 26]
        laces = data[at + 27:at + 27 + count]
        body = at + 27 + count
        for lace in laces:
            packet += data[body:body + lace]
            body += lace
            if lace < 255:
                packets.append(packet)
                packet = b""
        at = body
    comments = packets[1]
    start = 7 if comments.startswith(b"\x03vorbis") else 8
    vendor = int.from_bytes(comments[start:start + 4], "little")
    at = start + 4 + vendor
    count = int.from_bytes(comments[at:at + 4], "little")
    at += 4
    for _ in range(count):
        at += 4 + int.from_bytes(comments[at:at + 4], "little")
    framing = 1 if start == 7 else 0
    return len(comments) - at - framing


def test_moving_audio(run, work, source):
    print("tidy_moves_audio gives room to files that have none, and changes nothing else")
    music = small_library(work, source, "moving", albums=1)
    flacs = audio_files(music)
    oggs = work / "moving-ogg"
    oggs.mkdir()
    for index, flac in enumerate(flacs):
        for suffix, codec in ((".ogg", ["-c:a", "libvorbis"]), (".opus", ["-c:a", "libopus"])):
            subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-i", str(flac), "-t", "40", "-map", "0:a",
                            "-map_metadata", "0", *codec, str(oggs / f"{index + 1:02}{suffix}")], check=True)
    first = run.scan(music, oggs)
    check("a first scan tags them all", first.returncode == 0, first.stdout[-300:])
    for flac in flacs:
        subprocess.run(["metaflac", "--remove", "--block-type=PADDING", "--dont-use-padding", str(flac)], check=True)
    for path in audio_files(oggs):
        (mutagen.oggvorbis.OggVorbis if path.suffix == ".ogg" else mutagen.oggopus.OggOpus)(path).save(
            padding=lambda info: 0)
    files = audio_files(music) + audio_files(oggs)
    check("the FLACs have no padding", all(1 not in flac_blocks(f)[0] for f in flacs))
    check("and the Ogg files no room", all(ogg_room(p) == 0 for p in audio_files(oggs)),
          [ogg_room(p) for p in audio_files(oggs)])

    def state(path):
        if path.suffix == ".flac":
            return (path.read_bytes()[flac_blocks(path)[1]:], FLAC(path).tags.as_dict(),
                    [p.data for p in FLAC(path).pictures])
        return (packets(path), sorted(mutagen.File(path).tags.items()))

    before = {path: state(path) for path in files}

    def scan_with(name, settings, *args):
        config = work / f"{name}.toml"
        config.write_text(run.config.read_text() + settings)
        return subprocess.run([DRAUDIO, "scan", "--config", str(config), *map(str, args)],
                              capture_output=True, text=True, env=run.env)

    in_place = scan_with("in-place", "force_tidy = true\n", music, oggs)
    check("force_tidy alone can't tidy them, so it writes nothing", "Changed 0 files" in in_place.stdout,
          in_place.stdout[-300:])
    moving = scan_with("moving", "force_tidy = true\ntidy_moves_audio = true\n", music, oggs)
    check("with tidy_moves_audio, every one is tidied", moving.returncode == 0
          and f"{len(files)} files tidied" in moving.stdout, moving.stdout[-400:])
    kinds = [flac_blocks(f)[0] for f in flacs]
    check("each FLAC has padding right after its tags", all(k[k.index(4) + 1] == 1 for k in kinds), kinds)
    check("each Ogg file has room after its tags", all(ogg_room(p) > 0 for p in audio_files(oggs)))
    moved = [path.name for path in files if state(path) != before[path]]
    check("and its audio, tags and pictures are as they were", not moved, moved)
    check("each move was proved", f"{len(files)} files as healthy after writing as before" in moving.stdout,
          moving.stdout[-300:])
    again = scan_with("moving", "force_tidy = true\ntidy_moves_audio = true\n", music, oggs)
    check("a second run leaves them alone", "Changed 0 files" in again.stdout, again.stdout[-300:])
    health = subprocess.run([DRAUDIO, "check", str(music), str(oggs)], capture_output=True, text=True)
    check("draudio check passes them", health.returncode == 0, health.stdout[-300:])
    refused = scan_with("unproved", "force_tidy = true\ntidy_moves_audio = true\nprove_writes = false\n", music)
    check("moving audio without its proof is refused", refused.returncode != 0 and "prove_writes" in refused.stderr,
          refused.stderr[-300:])


def sabotage(work, name, passing):
    """A `flac` that passes the first `passing` checks and fails the rest, as if a write broke the audio."""
    calls = work / f"{name}-calls"
    fake = work / f"{name}-flac"
    fake.write_text(f"""#!/bin/sh
if [ "$1" = "--version" ]; then echo "flac 1.5.0"; exit 0; fi
cat > /dev/null
n=$(($(cat {calls} 2>/dev/null || echo 0) + 1))
echo $n > {calls}
if [ $n -gt {passing} ]; then echo "-: ERROR, MD5 signature mismatch" >&2; exit 1; fi
""")
    fake.chmod(0o755)
    config = work / f"{name}.toml"
    config.write_text(f'rsgain_command = "{RSGAIN}"\nflac_command = "{fake}"\npreserve_timestamps = true\n')
    return config, calls


def test_failed_proof(run, work, source):
    print("A write that fails its proof")
    music = work / "sabotaged"
    folders = sorted({p.parent for p in source.rglob("*.flac")})[:2]
    for index, folder in enumerate(folders):
        target = music / f"album{index}"
        target.mkdir(parents=True)
        for flac in sorted(folder.glob("*.flac"))[:2]:
            shutil.copy2(flac, target)
            (target / flac.name).chmod(0o644)
    before = contents(music)
    times = {p: p.stat().st_mtime_ns for p in audio_files(music)}
    config, calls = sabotage(work, "in-place", 2)
    command = [DRAUDIO, "scan", "--config", str(config), "--jobs", "1", str(music)]
    real = subprocess.run(command, capture_output=True, text=True, env=run.env)
    check("the run stops with a failure", real.returncode == 1 and "Stopped, because" in real.stdout, real.stdout[-400:])
    check("it says the file was put back", "put back, because" in real.stdout, real.stdout[-400:])
    check("every file is byte for byte what it was", contents(music) == before)
    check("every timestamp is what it was", {p: p.stat().st_mtime_ns for p in audio_files(music)} == times)
    check("the next album was never started", calls.read_text().strip() == "4", calls.read_text())
    check("no undo entries are left", not run.journal_entries())
    check("no temporary files are left", not list(music.rglob(".*draudio*")))

    print("A whole new file that fails its proof")
    tight = work / "tight"
    tight.mkdir()
    target = tight / "song.flac"
    shutil.copy(sorted(source.rglob("*.flac"))[0], target)
    target.chmod(0o644)
    subprocess.run(["metaflac", "--remove", "--block-type=PADDING", "--dont-use-padding", str(target)], check=True)
    original = target.read_bytes()
    config, _ = sabotage(work, "swap", 1)
    real = subprocess.run([DRAUDIO, "scan", "--config", str(config), str(tight)],
                          capture_output=True, text=True, env=run.env)
    check("the run stops with a failure", real.returncode == 1, real.stdout[-400:])
    check("it says the write was abandoned", "write abandoned" in real.stdout, real.stdout[-400:])
    check("the old file was never replaced", target.read_bytes() == original)
    check("the new file is gone", not list(tight.rglob(".*draudio*")))

    print("With proving turned off")
    config.write_text(f'rsgain_command = "{RSGAIN}"\nprove_writes = false\n')
    real = subprocess.run([DRAUDIO, "scan", "--config", str(config), str(tight)],
                          capture_output=True, text=True, env=run.env)
    check("it still writes", real.returncode == 0 and any(is_gain(k) for k in tags_of(target)), real.stdout[-300:])
    check("and doesn't claim a proof", "Proved:" not in real.stdout, real.stdout[-300:])


def lines_of(record):
    return [json.loads(line) for line in record.read_text().splitlines()]


def small_library(work, source, name, albums=3):
    """A few two-track albums in a folder of their own."""
    music = work / name
    folders = sorted({p.parent for p in source.rglob("*.flac")})[:albums]
    for index, folder in enumerate(folders):
        target = music / f"album{index}"
        target.mkdir(parents=True)
        for flac in sorted(folder.glob("*.flac"))[:2]:
            shutil.copy2(flac, target)
            (target / flac.name).chmod(0o644)
    assert len(folders) == albums
    return music


def measured(result):
    found = re.search(r"Measuring (\d+) albums", result.stdout)
    return int(found.group(1)) if found else None


def wrapped_flac(work, name, hang_at, before=""):
    """The real `flac`, which hangs on call `hang_at` and runs `before` first on every call."""
    calls = work / f"{name}-calls"
    fake = work / f"{name}-flac"
    fake.write_text(f"""#!/bin/sh
if [ "$1" = "--version" ]; then exec flac --version; fi
n=$(($(cat {calls} 2>/dev/null || echo 0) + 1))
echo $n > {calls}
{before}
if [ $n -ge {hang_at} ]; then sleep 120; fi
exec flac "$@"
""")
    fake.chmod(0o755)
    config = work / f"{name}.toml"
    config.write_text(f'rsgain_command = "{RSGAIN}"\nflac_command = "{fake}"\n')
    return config, calls


def wait_for(ready, seconds=60):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if ready():
            return True
        time.sleep(0.02)
    return False


def test_run_record(run, work, source):
    print("The record of a run")
    music = small_library(work, source, "recorded")
    files = sorted(audio_files(music))
    seeded = FLAC(files[0])
    seeded["replaygain_track_gain"] = "-1.234"
    seeded.save()

    known = run.records()
    dry = run.scan("--dry-run", music)
    check("a dry run leaves no record", dry.returncode == 0 and run.records() == known, dry.stdout[-200:])

    old_tags = {path: tags_of(path) for path in files}
    real = run.scan(music)
    new = [record for record in run.records() if record not in known]
    check("a real run leaves one record", real.returncode == 0 and len(new) == 1, real.stdout[-300:])
    record = new[0]
    check("the report says where it is", f"Record of this run: {record}" in real.stdout, real.stdout[-300:])
    check("its name has no colons", ":" not in record.name, record.name)
    lines = lines_of(record)
    check("it starts by saying what the run was", lines[0]["type"] == "run" and lines[0]["paths"] == [str(music)], lines[0])
    check("the basis names the settings and rsgain",
          "target_loudness" in lines[0]["basis"]["settings"] and "3.8" in lines[0]["basis"]["rsgain"], lines[0]["basis"])

    writing = {file["path"]: file for line in lines if line["type"] == "writing" for file in line["files"]}
    check("every file's changes were saved", sorted(writing) == sorted(map(str, files)), sorted(writing))
    saved = {change["tag"]: change for change in writing[str(files[0])]["changes"]}
    check("the old value is there", saved["replaygain_track_gain"]["old"] == "-1.234", saved)
    check("so is the new one", saved["replaygain_track_gain"]["new"].endswith(" dB"), saved)
    wrong_new, wrong_old = [], []
    for path in files:
        after = tags_of(path)
        for change in writing[str(path)]["changes"]:
            key = change["tag"].upper()
            if change["new"] is not None and after.get(key) != change["new"]:
                wrong_new.append((path.name, key, change["new"], after.get(key)))
            if change["old"] != old_tags[path].get(key):
                wrong_old.append((path.name, key, change["old"], old_tags[path].get(key)))
    check("every new value is what the file now holds", not wrong_new, wrong_new[:3])
    check("every old value is what the file held", not wrong_old, wrong_old[:3])

    positions = [i for i, line in enumerate(lines) if line["type"] in ("writing", "finished")]
    kinds = [lines[i]["type"] for i in positions]
    check("each album says it's writing, then that it's finished",
          kinds.count("writing") == 3 and kinds.count("finished") == 3, kinds)
    ended = {file["path"]: file for line in lines if line["type"] == "finished" for file in line["files"]}
    check("every file ended written", {file["outcome"] for file in ended.values()} == {"written"}, ended)
    stale = [path.name for path in files
             if (stat := path.stat(), stamp := ended[str(path)]["stamp"])
             and (stamp["size"], stamp["mtime"], stamp["mtime_ns"]) != (stat.st_size, int(stat.st_mtime), stat.st_mtime_ns % 10 ** 9)]
    check("its size and time are as the file now has them", not stale, stale)

    print("Picking up where a run left off")
    before = contents(music)
    held = {path: tags_of(path) for path in files}
    resumed = run.scan("--resume", music)
    check("a finished run leaves nothing to measure", measured(resumed) == 0, resumed.stdout[-300:])
    check("it says why", "3 albums skipped, finished by an earlier run" in resumed.stdout, resumed.stdout[-300:])
    check("nothing changes", contents(music) == before)
    plain = run.scan(music)
    check("without --resume everything is measured again", measured(plain) == 3, plain.stdout[-300:])
    ended = [file for line in lines_of(run.records()[-1]) if line["type"] == "finished" for file in line["files"]]
    check("files with nothing to do end unchanged", {file["outcome"] for file in ended} == {"unchanged"}, ended[:1])
    check("and those albums count as finished too", measured(run.scan("--resume", music)) == 0)

    other_way = subprocess.run(
        [DRAUDIO, "scan", "--config", str(run.config), "--jobs", "1", "--resume", music.name],
        capture_output=True, text=True, env=run.env, cwd=music.parent,
    )
    check("another --jobs and a relative path change nothing", measured(other_way) == 0, other_way.stdout[-300:])

    touched = files[2]
    stat = touched.stat()
    os.utime(touched, ns=(stat.st_atime_ns, stat.st_mtime_ns + 1000))
    again = run.scan("--resume", music)
    check("a file with a new time sends its album back", measured(again) == 1, again.stdout[-300:])
    check("only that album", "2 albums skipped" in again.stdout, again.stdout[-300:])
    check("and then it's finished again", measured(run.scan("--resume", music)) == 0)

    added = music / "album1" / "extra.flac"
    shutil.copy2(files[0], added)
    tags = FLAC(added)
    tags["tracknumber"] = "99"
    tags.save()
    grown = run.scan("--resume", music)
    check("a new track sends its album back", measured(grown) >= 1, grown.stdout[-300:])
    added.unlink()
    run.scan(music)

    louder = work / "louder.toml"
    louder.write_text(f'rsgain_command = "{RSGAIN}"\ntarget_loudness = -16.0\n')
    command = [DRAUDIO, "scan", "--jobs", "4", "--resume"]
    changed = subprocess.run([*command, "--config", str(louder), str(music)], capture_output=True, text=True, env=run.env)
    check("other settings measure everything", measured(changed) == 3, changed.stdout[-300:])
    back = run.scan("--resume", music)
    check("and going back can't skip albums those settings rewrote", measured(back) == 3, back.stdout[-300:])
    now = {path: tags_of(path) for path in files}
    check("which puts the tags back", now == held, [p.name for p in files if now[p] != held[p]])

    print("A forced kill halfway through an album")
    music = small_library(work, source, "killed")
    files = sorted(audio_files(music))
    # Two checks and two proofs for the first album, two checks and one proof for the second.
    config, calls = wrapped_flac(work, "hang", 7)
    known = run.records()
    process = subprocess.Popen(
        [DRAUDIO, "scan", "--config", str(config), "--jobs", "1", str(music)],
        env=run.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
    )
    reached = wait_for(lambda: calls.exists() and calls.read_text().strip() == "7")
    os.killpg(process.pid, signal.SIGKILL)
    process.wait()
    check("it reached the second album's first proof", reached, calls.read_text() if calls.exists() else "no calls")
    record = next(record for record in run.records() if record not in known)
    kinds = [line["type"] for line in lines_of(record)]
    check("one album finished, and one was still writing", kinds == ["run", "writing", "finished", "writing"], kinds)
    wrapped_flac(work, "hang", 10 ** 6)
    rest = subprocess.run([DRAUDIO, "scan", "--config", str(config), "--jobs", "1", "--resume", str(music)],
                          capture_output=True, text=True, env=run.env)
    check("resuming skips only the finished album",
          rest.returncode == 0 and measured(rest) == 2 and "1 albums skipped" in rest.stdout, rest.stdout[-400:])
    untagged = [p.name for p in files if not any(is_gain(k) for k in tags_of(p))]
    check("every file ends up tagged", not untagged, untagged)
    check("no undo entries are left", not run.journal_entries())
    last = subprocess.run([DRAUDIO, "scan", "--config", str(config), "--jobs", "1", "--resume", str(music)],
                          capture_output=True, text=True, env=run.env)
    check("and nothing's left to measure", measured(last) == 0, last.stdout[-300:])

    print("A write that fails its proof isn't finished")
    music = small_library(work, source, "unproved", albums=1)
    config, _ = sabotage(work, "unproved", 2)
    command = [DRAUDIO, "scan", "--config", str(config), "--jobs", "1", "--resume", str(music)]
    first = subprocess.run(command, capture_output=True, text=True, env=run.env)
    check("the run stops", first.returncode == 1, first.stdout[-300:])
    ended = [file for line in lines_of(run.records()[-1]) if line["type"] == "finished" for file in line["files"]]
    check("the record says what went wrong", all(file["outcome"] == "failed" and "put back" in file["error"] for file in ended), ended)
    sabotage(work, "unproved", 10 ** 6)
    second = subprocess.run(command, capture_output=True, text=True, env=run.env)
    check("resuming tries it again", second.returncode == 0 and measured(second) == 1, second.stdout[-300:])

    print("A record that can't be started")
    music = small_library(work, source, "unrecorded", albums=1)
    before = contents(music)
    blocked = work / "blocked-state"
    (blocked / "draudio/runs").mkdir(parents=True)
    (blocked / "draudio/runs").chmod(0o555)
    env = dict(run.env, XDG_STATE_HOME=str(blocked))
    refused = subprocess.run([DRAUDIO, "scan", "--config", str(run.config), str(music)],
                             capture_output=True, text=True, env=env)
    (blocked / "draudio/runs").chmod(0o755)
    check("the run is refused", refused.returncode == 1 and "can't start a record" in refused.stderr, refused.stderr[-300:])
    check("nothing is written", contents(music) == before)

    print("A record that fills up before an album's first write")
    # Writes past this size fail with EFBIG for a process that ignores SIGXFSZ, as if the disk were full.
    config, calls = wrapped_flac(work, "full", 2, 'if [ $n -eq 1 ]; then touch ' + str(work / "reached") + '; sleep 1; fi')
    known = run.records()
    process = subprocess.Popen(
        [DRAUDIO, "scan", "--config", str(config), "--jobs", "1", str(music)],
        env=run.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        preexec_fn=lambda: signal.signal(signal.SIGXFSZ, signal.SIG_IGN),
    )
    wait_for((work / "reached").exists)
    resource.prlimit(process.pid, resource.RLIMIT_FSIZE, (1, resource.RLIM_INFINITY))
    wrapped_flac(work, "full", 10 ** 6)
    output, _ = process.communicate(timeout=120)
    check("the run stops with a failure", process.returncode == 1, (process.returncode, output[-300:]))
    check("it says why", "the run record can't be added to" in output, output[-400:])
    check("the album is left exactly as it was", contents(music) == before)
    check("no undo entries are left", not run.journal_entries())

    print("A record that fills up after an album's last write")
    # util-linux's prlimit, which busybox and Fedora's minimal util-linux-core leave out.
    check("prlimit is installed, to fill the record", shutil.which("prlimit") is not None)
    command = 'if [ $n -eq 4 ]; then prlimit --pid $PPID --fsize=1:unlimited; fi'
    config, calls = wrapped_flac(work, "late", 10 ** 6, command)
    process = subprocess.Popen(
        [DRAUDIO, "scan", "--config", str(config), "--jobs", "1", str(music)],
        env=run.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        preexec_fn=lambda: signal.signal(signal.SIGXFSZ, signal.SIG_IGN),
    )
    output, _ = process.communicate(timeout=120)
    check("the run stops with a failure", process.returncode == 1, (process.returncode, output[-300:]))
    check("it names the album", "not recorded:" in output, output[-400:])
    check("the writes stand", all(any(is_gain(k) for k in tags_of(p)) for p in audio_files(music)))
    resumed = subprocess.run([DRAUDIO, "scan", "--config", str(config), "--jobs", "1", "--resume", str(music)],
                             capture_output=True, text=True, env=run.env)
    check("resuming measures it again, because no finish was recorded", measured(resumed) == 1, resumed.stdout[-300:])


def undo_entry(run, name, path, offset, old, new, file_len):
    folder = run.state / "draudio/journal"
    folder.mkdir(parents=True, exist_ok=True)
    raw = os.fsencode(path)
    entry = b"RGUNDO3\n" + struct.pack("<Q", len(raw)) + raw + struct.pack("<QQQ", file_len, file_len, 1)
    entry += struct.pack("<QQQQ", offset, len(old), len(new), fnv(new)) + old
    (folder / f"{name}.undo").write_bytes(entry)


def test_crash(run, work, source):
    print("A crash in the middle of an edit, found at the next start")
    flac = sorted(source.rglob("*.flac"))[0]
    folder = work / "crash"
    folder.mkdir()
    target = folder / "song.flac"
    shutil.copy(flac, target)
    original = target.read_bytes()
    offset, length = 42, 300
    new = b"\xaa" * length
    undo_entry(run, "1-1", target, offset, original[offset:offset + length], new, len(original))
    target.write_bytes(original[:offset] + new[:100] + original[offset + 100:])  # half of it landed

    real = run.scan(folder)
    check("it says what it put back", "Restored after a crash" in real.stdout, real.stdout[:300])
    check("the undo entry is gone", not run.journal_entries())
    ok = subprocess.run(["flac", "--test", "--silent", str(target)], capture_output=True).returncode == 0
    check("the file is whole, and tagged", ok and any(is_gain(k) for k in tags_of(target)))

    print("An edit that can't be undone yet")
    other = work / "pending"
    other.mkdir()
    safe = other / "song.flac"
    shutil.copy(flac, safe)
    before = safe.read_bytes()
    undo_entry(run, "2-2", Path("/no/such/share/song.flac"), 0, b"old!", b"new!", 100)
    blocked = run.scan(other)
    check("the run stops", blocked.returncode == 1 and "can't be undone yet" in blocked.stderr,
          blocked.stderr[-200:])
    check("nothing was written", safe.read_bytes() == before)
    for entry in run.journal_entries():
        entry.unlink()


def test_bad_files(run, work, source):
    print("A file that can't be written and a file that can't be read")
    folder = work / "bad"
    shutil.copytree(sorted(source.rglob("*.flac"))[0].parent, folder)
    files = sorted(folder.glob("*.flac"))
    files[1].chmod(0o444)
    (folder / "broken.flac").write_bytes(b"not a flac file at all")
    real = run.scan(folder)
    check("it reports failure, for the broken file", real.returncode == 1, real.stdout[-300:])
    check("it names the broken file", "broken.flac" in real.stdout, real.stdout[-300:])
    tagged = [any(is_gain(k) for k in tags_of(p)) for p in files]
    check("the read-only file is left alone", not tagged[1])
    # Known before anything is measured, so the album isn't left half tagged (docs/SPEC.md §3).
    check("so is the rest of its album, and it says why",
          not any(tagged) and "left alone, because 1 is read-only" in real.stdout
          and f"read-only: {files[1].name}: left alone, with its album" in real.stdout,
          (tagged, real.stdout[-300:]))


def graph_of(path):
    return path.with_name(f"{path.stem}-spectrograph.png")


def png_size(path):
    return struct.unpack(">II", path.read_bytes()[16:24])


def test_graphs(run, work, source):
    print("Graphs beside each file")
    music = small_library(work, source, "graphs")
    files = audio_files(music)
    drawn = lambda: sorted(p for p in music.rglob("*") if "spectrograph" in p.name)
    before = contents(music)

    dry = run.scan("--dry-run", "--graphs", music)
    check("a dry run draws nothing", dry.returncode == 0 and not drawn() and contents(music) == before, dry.stdout[-300:])
    check("and says so", "draws no graphs" in dry.stdout, dry.stdout[-300:])

    real = run.scan("--graphs", music)
    check("a run draws one graph beside each file", drawn() == sorted(map(graph_of, files)), drawn())
    check("and they're PNGs", all(p.read_bytes()[1:4] == b"PNG" for p in drawn()))
    check("and counts them", f"{len(files)} graphs drawn" in real.stdout, real.stdout[-300:])
    check("and they aren't taken for music", audio_files(music) == files)

    plain = small_library(work, source, "no-graphs")
    run.scan(plain)
    same = {p.relative_to(music): h for p, h in contents(music).items()}
    check("the music comes out the same as without graphs",
          same == {p.relative_to(plain): h for p, h in contents(plain).items()})

    stamps = {p: p.stat().st_mtime_ns for p in drawn()}
    time.sleep(0.05)
    again = run.scan("--graphs", music)
    check("a second run replaces them", set(drawn()) == set(stamps)
          and all(p.stat().st_mtime_ns > stamps[p] for p in stamps), again.stdout[-300:])
    check("and leaves nothing half done", not list(music.rglob("*.part")))
    check("and reads the same number of files", f"Reading the tags of {len(files)} files" in again.stdout,
          again.stdout[:200])

    stamps = {p: p.stat().st_mtime_ns for p in drawn()}
    run.scan("--graphs", "--resume", music)
    check("an album that gets skipped gets no new graphs",
          all(p.stat().st_mtime_ns == stamps[p] for p in stamps))

    print("Graphs of damaged files, and graphs that can't be saved")
    hurt = small_library(work, source, "graphs-hurt", albums=1)
    tracks = audio_files(hurt)
    data = tracks[0].read_bytes()
    tracks[0].write_bytes(data[: len(data) // 3])
    graph_of(tracks[1]).mkdir()
    real = run.scan("--graphs", hurt)
    check("a damaged file still gets a graph", graph_of(tracks[0]).is_file(), real.stdout[-300:])
    check("a graph that can't be saved is reported", "no graph:" in real.stdout
          and "1 files got no graph" in real.stdout, real.stdout[-300:])
    check("and fails the run", real.returncode == 1)
    check("by default the album is left alone, graphs and all",
          not any(is_gain(k) for track in tracks for k in tags_of(track)))
    alone = work / "graphs-hurt.toml"
    alone.write_text(run.config.read_text() + 'skip_damaged = "file"\n')
    real = subprocess.run([DRAUDIO, "scan", "--config", str(alone), "--jobs", "4", "--graphs", str(hurt)],
                          capture_output=True, text=True, env=run.env)
    check("left alone by itself, the other file is still tagged though its graph can't be saved",
          any(is_gain(k) for k in tags_of(tracks[1])), real.stdout[-300:])

    print("Graphs with the health check turned off")
    quick = small_library(work, source, "graphs-quick", albums=1)
    config = work / "graphs.toml"
    config.write_text(f'rsgain_command = "{RSGAIN}"\ncheck_health = false\n')
    real = subprocess.run([DRAUDIO, "scan", "--config", str(config), "--graphs", str(quick)],
                          capture_output=True, text=True, env=run.env)
    tracks = audio_files(quick)
    check("they're still drawn", all(graph_of(p).is_file() for p in tracks), real.stdout[-300:])
    check("and no proof is claimed", "Proved:" not in real.stdout, real.stdout[-300:])

    print("Graphs of other sizes")
    check("the default is 1920x1080", all(png_size(p) == (1920, 1080) for p in drawn()))
    config = work / "graphs-big.toml"
    config.write_text(f'rsgain_command = "{RSGAIN}"\n[graphs]\nwidth = 1280\nheight = 720\n')
    bigger = small_library(work, source, "graphs-big", albums=1)
    real = subprocess.run([DRAUDIO, "scan", "--config", str(config), "--graphs", str(bigger)],
                          capture_output=True, text=True, env=run.env)
    tracks = audio_files(bigger)
    check("the setting sizes them", all(png_size(graph_of(p)) == (1280, 720) for p in tracks), real.stdout[-300:])
    check("and the run says so", "Drawing graphs at 1280x720" in real.stdout, real.stdout[:300])
    plain = small_library(work, source, "graphs-small", albums=1)
    run.scan(plain)
    same = {p.relative_to(bigger): h for p, h in contents(bigger).items()}
    check("the music comes out the same at any size",
          same == {p.relative_to(plain): h for p, h in contents(plain).items()})
    resized = subprocess.run([DRAUDIO, "scan", "--config", str(run.config), "--resume", str(bigger)],
                             capture_output=True, text=True, env=run.env)
    check("a new size alone doesn't undo --resume", "Measuring 0 albums" in resized.stdout, resized.stdout[-300:])
    bad = work / "graphs-bad.toml"
    bad.write_text('[graphs]\nwidth = 100\n')
    refused = subprocess.run([DRAUDIO, "scan", "--config", str(bad), "--dry-run", str(bigger)],
                             capture_output=True, text=True, env=run.env)
    check("a size that can't work is refused", refused.returncode != 0
          and "graphs.width must be from 640" in refused.stderr, refused.stderr[-300:])

    print("Inspect uses the same setting, and shares a folder safely")
    twins = work / "twins"
    for number in range(16):
        twin = twins / f"album {number}" / tracks[0].name
        twin.parent.mkdir(parents=True)
        shutil.copy2(tracks[0], twin)
    home = work / "graphs-home"
    (home / "draudio").mkdir(parents=True)
    (home / "draudio" / "config.toml").write_text('[graphs]\nwidth = 800\nheight = 300\n')
    folder = work / "inspected"
    seen = subprocess.run([DRAUDIO, "inspect", "--graphs", str(folder), "--jobs", "16", str(twins)],
                          capture_output=True, text=True, env=dict(run.env, XDG_CONFIG_HOME=str(home)))
    pictures = sorted(folder.iterdir())
    check("tracks with the same name all get a graph", seen.returncode == 0 and len(pictures) == 16,
          f"{len(pictures)}: {seen.stdout[-300:]}")
    check("at the size in the settings", all(png_size(p) == (800, 300) for p in pictures))


def test_old_tools(run, work, source):
    """rsgain, flac and FFmpeg older than the newest releases won't do, and each command says
    which copy is too old, what it is, and what's needed."""
    print("tools older than the newest releases")
    folder = work / "old-tools"
    folder.mkdir()
    printed = {
        "rsgain": 'printf "\\033[1;32mrsgain\\033[0m 3.7 - using:\\n"',
        "flac": 'echo "flac 1.4.3"',
        "ffmpeg": 'echo "ffmpeg version 8.1.3 Copyright (c) 2000-2026 the FFmpeg developers"\n'
                  'echo "libavcodec     62. 28.100 / 62. 28.100"',
    }
    for name, body in printed.items():
        fake = folder / name
        fake.write_text(f"#!/bin/sh\n{body}\n")
        fake.chmod(0o755)
    config = folder / "config.toml"
    config.write_text("".join(f'{name}_command = "{folder / name}"\n' for name in printed))
    music = small_library(work, source, "old-tools-music", albums=1)
    before = contents(music)

    def draudio(*args):
        result = subprocess.run([DRAUDIO, *args, "--config", str(config)], capture_output=True,
                                text=True, env=run.env)
        return result, result.stdout + result.stderr

    too_old = {
        "rsgain": f"`{folder / 'rsgain'}` is rsgain 3.7, and Dr. Audiofile needs rsgain 3.8 or newer",
        "flac": f"`{folder / 'flac'}` is flac 1.4.3, and Dr. Audiofile needs flac 1.5.0 or newer",
        "ffmpeg": f"`{folder / 'ffmpeg'}` is ffmpeg 8.1.3, and Dr. Audiofile needs ffmpeg 9.0 or newer",
    }
    scanned, said = draudio("scan", music)
    check("scan won't measure with an rsgain older than 3.8", scanned.returncode == 2 and too_old["rsgain"] in said,
          said[-300:])
    checked, said = draudio("check", music)
    check("check won't decode with a flac older than 1.5.0, and says so", too_old["flac"] in said, said[-300:])
    check("or with an FFmpeg older than 9.0", too_old["ffmpeg"] in said, said[-300:])
    cut, said = draudio("cue-medic", "--dry-run", music)
    check("CUE Medic won't start with an old flac", cut.returncode != 0 and too_old["flac"] in said, said[-300:])
    logged, said = draudio("logs", music)
    check("logs won't compare with an old flac", too_old["flac"] in said, said[-300:])
    shown, said = draudio("settings")
    check("settings shows each one too old", all(f"{name}: {why}" in said for name, why in too_old.items()),
          said[:600])
    check("and nothing was written", contents(music) == before)


def main():
    global FLAC_ALBUM
    source, work = Path(sys.argv[1]), Path(sys.argv[2]).resolve()
    assert not str(work).startswith("/mnt") and not str(source).startswith("/mnt"), "local files only"
    root, albums = test_albums(source)
    FLAC_ALBUM = (root / albums["flac_album"]).relative_to(source.resolve())
    work = fresh(work)
    run = Run(work)
    music = test_real_run(run, work, source)
    test_formats(run, work, music)
    test_interrupted(run, work, source)
    test_crash(run, work, source)
    test_bad_files(run, work, source)
    test_messy_library(run, work, music)
    test_damaged(run, work, source)
    test_discs_apart(run, work, source)
    test_undo(run, work, source)
    test_everything(run, work, source)
    test_tidy(run, work, source)
    test_moving_audio(run, work, source)
    test_failed_proof(run, work, source)
    test_run_record(run, work, source)
    test_graphs(run, work, source)
    test_old_tools(run, work, source)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
