#!/usr/bin/env python3
"""Proves `draudio cue-medic` (docs/SPEC.md §10) on local copies. Disc images are cut by their CUE
sheets in every form a sheet comes in, and bad splits are healed, made the way the Microsoft Store's
CUE Splitter cut real albums, and healed from the image they were cut from when a track was
damaged since. Every track has to come out bit for bit as ripped, by the real EAC log and by
Python's own CRCs, and every kill has to leave each album all old or all new.

    cue_check.py TESTDATA WORK

TESTDATA is the test data folder, whose draudio-tests.toml names an album ripped track by track
beside its EAC log, and whose packed/ holds FFmpeg's samples of TAK and Monkey's Audio. Making images needs `mac` and `wavpack`.
Nothing is written outside WORK, which is deleted before and after. Build first with
`cargo build --release`.
"""

import functools
import http.server
import json
import os
import random
import re
import signal
import shutil
import subprocess
import struct
import sys
import threading
import time
import urllib.parse
import zlib
from pathlib import Path

import mutagen
import mutagen.apev2
from mutagen.flac import FLAC, Picture

from workdir import draudio, fresh, test_albums

DRAUDIO = draudio()
RAW = ["--force-raw-format", "--endian=little", "--sign=signed"]
SECTOR = 2352  # bytes of CD audio in a sector: 588 frames of 4 bytes
REPORT = "draudio-heal-report.txt"

failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}", flush=True)
    if not ok:
        failures.append(name)
        if detail:
            print(f"        {str(detail)[:1500]}")
    return ok


class Draudio:
    """draudio with its own settings, state and trash, all inside WORK."""

    def __init__(self, work, name, settings=""):
        self.home = work / "xdg" / name
        self.env = dict(os.environ, XDG_CONFIG_HOME=str(self.home / "config"),
                        XDG_STATE_HOME=str(self.home / "state"), XDG_DATA_HOME=str(self.home / "data"),
                        XDG_CACHE_HOME=str(self.home / "cache"))
        if settings:
            (self.home / "config/draudio").mkdir(parents=True, exist_ok=True)
            (self.home / "config/draudio/config.toml").write_text(settings)

    def args(self, *args):
        return [DRAUDIO, *map(str, args)]

    def run(self, *args):
        return subprocess.run(self.args(*args), capture_output=True, text=True, env=self.env)

    def start(self, *args):
        return subprocess.Popen(self.args(*args), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                env=self.env)

    def journal(self):
        folder = self.home / "state/draudio/journal"
        return sorted(p.name for p in folder.iterdir() if p.suffix in (".swap", ".temp", ".undo", ".partial")) \
            if folder.exists() else []

    def runs(self):
        folder = self.home / "state/draudio/runs"
        return sorted(folder.iterdir(), key=lambda path: path.stat().st_mtime_ns) if folder.exists() else []

    def trash(self):
        return self.home / "data/Trash"


def pcm(path):
    return subprocess.run(["flac", "-s", "-d", "-c", *RAW, str(path)], capture_output=True, check=True).stdout


def encode(samples, path, level="-0", rate=44100, bits=16, extra=()):
    subprocess.run(["flac", "-s", "-f", level, *RAW, "--channels=2", f"--bps={bits}", f"--sample-rate={rate}",
                    *extra, "-o", str(path), "-"], input=samples, check=True)


def wav(samples, path, rate=44100, bits=16):
    frame = 2 * bits // 8
    header = (b"RIFF" + (36 + len(samples)).to_bytes(4, "little") + b"WAVEfmt " + (16).to_bytes(4, "little")
              + (1).to_bytes(2, "little") + (2).to_bytes(2, "little") + rate.to_bytes(4, "little")
              + (rate * frame).to_bytes(4, "little") + frame.to_bytes(2, "little") + bits.to_bytes(2, "little")
              + b"data" + len(samples).to_bytes(4, "little"))
    path.write_bytes(header + samples)


def msf(sectors):
    return f"{sectors // 75 // 60:02}:{sectors // 75 % 60:02}:{sectors % 75:02}"


def sheet(file_name, starts, titles, performer="Somebody", album="Long Mix", gaps=None,
          hidden=None):
    """A CUE sheet with each track's INDEX 01 at `starts`, in sectors. `gaps` gives some tracks an
    INDEX 00 that many sectors before, and `hidden` a track 1 whose INDEX 01 comes after audio."""
    gaps = gaps or {}
    lines = ["REM GENRE Hardcore", "REM DATE 2001", f'PERFORMER "{performer}"', f'TITLE "{album}"',
             f'FILE "{file_name}" WAVE']
    for number, (start, title) in enumerate(zip(starts, titles), 1):
        lines += [f"  TRACK {number:02} AUDIO", f'    TITLE "{title}"']
        if number == 1 and hidden:
            lines.append("    INDEX 00 00:00:00")
        elif number in gaps:
            lines.append(f"    INDEX 00 {msf(start - gaps[number])}")
        lines.append(f"    INDEX 01 {msf(start)}")
    return "\r\n".join(lines) + "\r\n"


def eac_image_log(sectors, crc, first=0):
    """An EAC log of a disc ripped as one image, with its TOC, like riplog_check's."""
    lines = ["Exact Audio Copy V1.0 beta 3 from 29. August 2011", "", "EAC extraction logfile from 1. May 2012, 10:00",
             "", "Somebody / Long Mix", "", "TOC of the extracted CD", "",
             "     Track |   Start  |  Length  | Start sector | End sector ",
             "    ---------------------------------------------------------"]
    start = first
    for number, length in enumerate(sectors, 1):
        lines.append(f"       {number:2}  |  0:00.00 |  0:00.00 |   {start:8}   |   {start + length - 1:8}   ")
        start += length
    lines += ["", "Range status and errors", "", "Selected range", "", "     Filename D:\\Image.wav", "",
              f"     Test CRC {crc:08X}", f"     Copy CRC {crc:08X}", "     Copy OK", "", "No errors occurred", "",
              "End of status report"]
    return b"\xff\xfe" + ("\r\n".join(lines) + "\r\n").encode("utf-16-le")


def eac_track_log(tracks):
    """An EAC log of a disc ripped track by track, laid out as a real one is. `tracks` holds
    each one's sectors and CRC."""
    lines = ["Exact Audio Copy V1.3 from 2. September 2016", "", "EAC extraction logfile from 29. March 2018, 7:51",
             "", "Somebody / Quiet Places", "", "Used drive  : ASUS    SDRW-08D2S-U   Adapter: 1  ID: 0", "",
             "Null samples used in CRC calculations       : Yes",
             "Gap handling                                : Not detected, thus appended to previous track", "",
             "TOC of the extracted CD", "",
             "     Track |   Start  |  Length  | Start sector | End sector ",
             "    ---------------------------------------------------------"]
    start = 0
    for number, (sectors, _) in enumerate(tracks, 1):
        lines.append(f"       {number:2}  |  0:00.00 |  0:00.00 |   {start:8}   |   {start + sectors - 1:8}   ")
        start += sectors
    lines.append("")
    for number, (_, track_crc) in enumerate(tracks, 1):
        lines += ["", f"Track {number:2}", "", f"     Filename C:\\Rip\\{number:02}. Track{number:02}.wav", "",
                  "     Peak level 96.3 %", "     Extraction speed 2.0 X", "     Track quality 100.0 %",
                  f"     Copy CRC {track_crc:08X}", "     Copy OK"]
    lines += ["", "No errors occurred", "", "End of status report"]
    return b"\xff\xfe" + ("\r\n".join(lines) + "\r\n").encode("utf-16-le")


def crc(data):
    return zlib.crc32(data)


def listing(folder):
    return sorted(p.name for p in folder.iterdir()) if folder.exists() else []


def flacs(folder):
    return sorted(p for p in folder.iterdir() if p.suffix == ".flac")


def stamps(folder):
    return {p: (p.stat().st_size, p.stat().st_mtime_ns) for p in sorted(folder.rglob("*")) if p.is_file()}


def tracks_are(folder, wanted):
    """True if the folder's FLACs, in name order, decode to exactly `wanted`'s samples. One that
    doesn't decode isn't them, and fails the check rather than stopping the script."""
    try:
        got = [pcm(path) for path in flacs(folder)]
    except subprocess.CalledProcessError:
        return False
    return len(got) == len(wanted) and all(crc(a) == crc(b) and len(a) == len(b) for a, b in zip(got, wanted))


def noise(seconds, seed, rate=44100, frame=4):
    """Audio nobody could mistake for silence, the same every time."""
    rng = random.Random(seed)
    return rng.randbytes(int(seconds * rate) * frame)


class Album:
    """The tracks of the test data's EAC rip, its log, and their titles, read once."""

    def __init__(self, testdata):
        root, albums = test_albums(testdata)
        self.folder = root / albums["eac_rip"]
        self.log = next(self.folder.glob("*.log"))
        raw = self.log.read_bytes()
        text = raw.decode("utf-16") if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else raw.decode("utf-8", "replace")
        # As the report names it, "EAC V1.3".
        self.ripper = "EAC " + re.search(r"Exact Audio Copy (V\S+(?: (?:pre)?beta \d+)?)", text)[1]
        self.paths = flacs(self.folder)
        self.tracks = [pcm(path) for path in self.paths]
        self.titles = [FLAC(path).get("title", ["?"])[0] for path in self.paths]
        self.sectors = [len(t) // SECTOR for t in self.tracks]
        assert all(len(t) % SECTOR == 0 for t in self.tracks)
        self.image = b"".join(self.tracks)
        self.starts = [sum(self.sectors[:n]) for n in range(len(self.sectors))]
        self.count = len(self.tracks)


def test_image(album, work):
    print("A FLAC image and its CUE sheet, beside the real EAC log")
    folder = work / "image"
    folder.mkdir()
    encode(album.image, folder / "Long Mix.flac", "-0")
    # EAC names the .wav it ripped to; the FLAC made from it has another extension.
    (folder / "Long Mix.cue").write_text(sheet("Long Mix.wav", album.starts, album.titles), encoding="utf-8")
    shutil.copy(album.log, folder / album.log.name)
    runner = Draudio(work, "image")
    before = stamps(folder)
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a dry run proves every track by the log",
          dry.returncode == 0 and f"Would be cut into {album.count} tracks, every one proved" in dry.stdout
          and f"every track is the rip {album.ripper} has: {album.count} bit for bit" in dry.stdout, dry.stdout[-800:])
    check("and writes nothing", stamps(folder) == before and not runner.runs() and not runner.trash().exists())
    result = runner.run("cue-medic", "--no-scan", folder)
    out = result.stdout
    check("it cuts", result.returncode == 0 and f"Cut into {album.count} tracks, proved and in place; the old audio went into "
          "the trash" in out, out[-800:] + result.stderr[-400:])
    check("every track is the original's audio, by Python's CRCs", tracks_are(folder, album.tracks))
    names = [p.name for p in flacs(folder)]
    check("named by the sheet", names[0].startswith("01. ") and album.titles[0].replace("/", "∕") in names[0], names[:3])
    logs = runner.run("logs", folder)
    check("draudio logs agrees", logs.returncode == 0 and f"{album.count} tracks: all bit for bit as ripped" in logs.stdout,
          logs.stdout[-400:])
    trash = runner.trash()
    infos = sorted((trash / "info").glob("*.trashinfo"))
    check("the image and its sheet are in the trash",
          sorted(p.name for p in (trash / "files").iterdir()) == ["Long Mix.cue", "Long Mix.flac"], infos)
    text = infos[1].read_text() if len(infos) == 2 else ""
    check("each with its .trashinfo, as the spec writes it",
          re.fullmatch(r"\[Trash Info\]\nPath=/\S+/image/Long%20Mix\.flac\nDeletionDate="
                       r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\n", text) is not None, text)
    check("the journal is empty", runner.journal() == [], runner.journal())
    record = runner.runs()[0].read_text() if runner.runs() else ""
    check("the run's record has the swap", '"type":"cutting"' in record and '"outcome":"done"' in record, record[:300])
    tags = FLAC(flacs(folder)[1])
    check("tagged from the sheet", tags.get("title") == [album.titles[1]] and tags.get("tracknumber") == ["2"]
          and tags.get("tracktotal") == [str(album.count)] and tags.get("album") == ["Long Mix"]
          and tags.get("genre") == ["Hardcore"], dict(tags))
    blocks = subprocess.run(["metaflac", "--list", str(flacs(folder)[0])], capture_output=True, text=True).stdout
    kinds = re.findall(r"type: \d+ \((\w+)\)", blocks)
    check("a seek table, and padding right after the tags", kinds == ["STREAMINFO", "SEEKTABLE", "VORBIS_COMMENT",
                                                                      "PADDING"], kinds)
    tested = subprocess.run(["flac", "-t", "-s", *map(str, flacs(folder))], capture_output=True)
    check("flac --test passes", tested.returncode == 0, tested.stderr[-300:])

    print("Undone, and the undo undone")
    undo = runner.run("undo")
    check("undo puts the image back", undo.returncode == 0 and (folder / "Long Mix.flac").exists()
          and (folder / "Long Mix.cue").exists() and not flacs(folder)[1:], undo.stdout[-600:])
    check("and the tracks go to the trash", len(listing(trash / "files")) == album.count, listing(trash / "files")[:3])
    check("the image is the same file", pcm(folder / "Long Mix.flac") == album.image)
    again = runner.run("undo", runner.runs()[-1].name)
    check("undoing the undo brings the tracks back", again.returncode == 0 and tracks_are(folder, album.tracks),
          again.stdout[-600:])
    check("the trash holds the image again, and nothing else",
          sorted(p.name for p in (trash / "files").iterdir()) == ["Long Mix.cue", "Long Mix.flac"]
          and len(list((trash / "info").iterdir())) == 2)
    check("plain undo has nothing left to undo", runner.run("undo").returncode == 1)


def test_sheet_forms(album, work):
    print("Sheets in every form: UTF-16 with gaps, Shift-JIS, Windows-1251, and inside the FLAC")
    runner = Draudio(work, "forms")
    titles = list(album.titles)

    def dry(folder, needle=None):
        result = runner.run("cue-medic", "--no-scan", "--dry-run", "-v", folder)
        ok = result.returncode == 0 and f"every track is the rip {album.ripper} has: {album.count} bit for bit" in result.stdout
        return ok and (needle is None or needle in result.stdout), result.stdout[-700:]

    folder = work / "gaps"
    folder.mkdir()
    wav(album.image, folder / "image.wav")
    shutil.copy(album.log, folder / album.log.name)
    gaps = {5: 150, 9: 150, 20: 750}
    (folder / "image.cue").write_bytes(b"\xff\xfe" + sheet("image.wav", album.starts, titles, gaps=gaps)
                                       .encode("utf-16-le"))
    check("a WAV image, a UTF-16 sheet, and gaps that end the track before", *dry(folder))

    for name, encoding, title in (("sjis", "shift_jis", "日本の歌"), ("cp1251", "cp1251", "Русская песня")):
        folder = work / name
        folder.mkdir()
        wav(album.image, folder / "image.wav")
        shutil.copy(album.log, folder / album.log.name)
        named = [title] + titles[1:]
        (folder / "image.cue").write_bytes(sheet("image.wav", album.starts, named, album=title).encode(encoding))
        check(f"a sheet in {encoding} is read as its own text", *dry(folder, f"01. {title}.flac"))

    folder = work / "inside-block"
    folder.mkdir()
    image = folder / "image.flac"
    encode(album.image, image)
    cue = work / "import.cue"
    cue.write_text(sheet("image.wav", album.starts, titles))
    subprocess.run(["metaflac", f"--import-cuesheet-from={cue}", str(image)], check=True)
    shutil.copy(album.log, folder / album.log.name)
    check("a CUESHEET block inside the FLAC", *dry(folder))
    folder2 = work / "inside-tag"
    folder2.mkdir()
    image2 = folder2 / "image.flac"
    encode(album.image, image2)
    subprocess.run(["metaflac", f"--set-tag-from-file=CUESHEET={cue}", str(image2)], check=True)
    shutil.copy(album.log, folder2 / album.log.name)
    check("a CUESHEET tag inside the FLAC", *dry(folder2))
    fast = Draudio(work, "forms-fast", "[cue_medic]\ncompression_level = 0\n")
    result = fast.run("cue-medic", "--no-scan", folder2)
    check("cut, the tracks carry no sheet of their own",
          result.returncode == 0 and tracks_are(folder2, album.tracks)
          and not any("cuesheet" in FLAC(p) for p in flacs(folder2)), result.stdout[-500:])


def test_hidden_and_hires(work):
    print("A hidden track before track 1, silent or not, and audio that isn't a CD's")
    runner = Draudio(work, "hidden", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(3, seed) for seed in range(5)]
    sectors = [len(song) // SECTOR for song in songs]
    for name, before in (("silent", bytes(2 * 75 * SECTOR)), ("music", noise(2, 99))):
        folder = work / f"hidden-{name}"
        folder.mkdir()
        wav(before + b"".join(songs), folder / "image.wav")
        lead = len(before) // SECTOR
        starts = [lead + sum(sectors[:n]) for n in range(5)]
        (folder / "image.cue").write_text(sheet("image.wav", starts, [f"Song {n}" for n in range(1, 6)], hidden=True))
        result = runner.run("cue-medic", "--no-scan", folder)
        if name == "silent":
            check("2 s of silence is left out, and said", result.returncode == 0
                  and "2.00 s of silence before track 1 is left out" in result.stdout
                  and tracks_are(folder, songs), result.stdout[-600:])
        else:
            check("audio before track 1 is track 00", result.returncode == 0
                  and (folder / "00. Hidden track.flac").exists() and tracks_are(folder, [before] + songs),
                  result.stdout[-600:])
            hidden = FLAC(folder / "00. Hidden track.flac") if (folder / "00. Hidden track.flac").exists() else {}
            check("titled as it's named, with its album's tags", hidden.get("title") == ["Hidden track"]
                  and hidden.get("tracknumber") == ["0"] and hidden.get("album") == ["Long Mix"], dict(hidden))
    folder = work / "hires"
    folder.mkdir()
    rate, frame = 96000, 6
    songs = [noise(2, seed, rate, frame) for seed in range(3)]
    encode(b"".join(songs), folder / "image.flac", rate=rate, bits=24)
    # 1,280 samples to a CD frame at 96 kHz.
    starts = [sum(len(s) for s in songs[:n]) // frame // 1280 for n in range(3)]
    (folder / "image.cue").write_text(sheet("image.flac", starts, ["A", "B", "C"]))
    result = runner.run("cue-medic", "--no-scan", folder)
    check("24-bit audio at 96 kHz, cut at its own frames", result.returncode == 0 and tracks_are(folder, songs)
          and "24-bit stereo at 96 kHz, not a CD's" in result.stdout, result.stdout[-600:])


def bad_split(album, folder, shifted=()):
    """Splits the album the way CUE Splitter did: each cut moved to FLAC's 4,096-frame grid, the block
    at each cut in both tracks beside it, and some cut at the gap before the track rather than the
    track itself. Each file gets the original's tags, a gain tag and a picture."""
    grid = 4096 * 4
    cuts = []
    for number, start in enumerate(album.starts[1:], 2):
        at = (start - (450 if number in shifted else 0)) * SECTOR
        cuts.append(-(-at // grid) * grid)
    edges = [0] + cuts + [len(album.image)]
    picture = Picture()
    picture.type, picture.mime, picture.data = 3, "image/png", b"\x89PNG\r\n\x1a\n" + bytes(range(256)) * 4
    for index, (begin, end) in enumerate(zip(edges, edges[1:])):
        if index:
            begin -= grid
        path = folder / album.paths[index].name
        encode(album.image[begin:end], path, "-8")
        tags = FLAC(path)
        for key, value in FLAC(album.paths[index]).items():
            tags[key] = value
        tags["REPLAYGAIN_TRACK_GAIN"] = "-7.00 dB"
        tags.add_picture(picture)
        tags.save()
    return picture.data


def test_heal(album, work):
    print("A bad split, cut on FLAC's frames with a block doubled at each cut, healed by an image log")
    folder = work / "split"
    folder.mkdir()
    picture = bad_split(album, folder, shifted=(5, 12, 30))
    (folder / "Long Mix.log").write_bytes(eac_image_log(album.sectors, crc(album.image)))
    runner = Draudio(work, "heal")
    before = runner.run("logs", folder)
    check("draudio logs finds it wrong", before.returncode == 1, before.stdout[-400:])
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a dry run sees the doubled blocks and proves the heal",
          dry.returncode == 0 and f"{album.count} tracks cut wrongly, healed by the EAC V1.0 beta 3 log" in dry.stdout
          and f"once the block doubled at each of {album.count - 1} cuts is left out" in dry.stdout
          and f"Would be cut into {album.count} tracks" in dry.stdout, dry.stdout[-800:])
    result = runner.run("cue-medic", "--no-scan", folder)
    check("healed", result.returncode == 0 and f"Cut into {album.count} tracks" in result.stdout, result.stdout[-800:])
    check("every track is the original's audio, by Python's CRCs", tracks_are(folder, album.tracks))
    after = runner.run("logs", folder)
    check("draudio logs agrees", after.returncode == 0 and "all bit for bit as ripped" in after.stdout,
          after.stdout[-400:])
    tags = FLAC(folder / album.paths[3].name)
    original = FLAC(album.paths[3])
    check("each keeps its tags but the gain tags", all(tags.get(k) == v for k, v in original.items())
          and "replaygain_track_gain" not in tags, sorted(tags.keys())[:8])
    check("and its picture, byte for byte", [p.data for p in tags.pictures] == [picture])
    blocks = subprocess.run(["metaflac", "--list", str(folder / album.paths[3].name)], capture_output=True,
                            text=True).stdout
    kinds = re.findall(r"type: \d+ \((\w+)\)", blocks)
    check("padding right after the tags, before the picture, as force tidy leaves it",
          kinds == ["STREAMINFO", "SEEKTABLE", "VORBIS_COMMENT", "PADDING", "PICTURE"], kinds)
    tidy = Draudio(work, "heal-tidy", "force_tidy = true\n").run("scan", "--dry-run", folder)
    check("so a scan with force tidy on has nothing to tidy", tidy.returncode == 0
          and f"Would change {album.count} files" in tidy.stdout and "tidied" not in tidy.stdout, tidy.stdout[-600:])
    check("the bad split is in the trash", len(listing(runner.trash() / "files")) == album.count)
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    record = runner.runs()[-1].name if runner.runs() else "no record"
    rows = report.splitlines()
    missing = [path.name for track, path in zip(album.tracks, album.paths)
               if not any(row.startswith(f"    {crc(track):08X}  ") and row.endswith(f"  {path.name}") for row in rows)]
    check("the heal report says what was healed, how it was proved, and by which log",
          report.startswith("Dr. Audiofile heal report\n") and "\n== Healed, " in report
          and f"{album.count} tracks cut wrongly, healed by the EAC V1.0 beta 3 log." in report
          and "The old tracks join into the image Long Mix.log is of once the block doubled at each of "
          f"{album.count - 1} cuts" in report
          and f"Every track is the rip EAC V1.0 beta 3 has: {album.count} bit for bit." in report
          and "Rip logs its tracks were compared with:\n    Long Mix.log\n" in report, report[:1500])
    check("each track's CRC on its own line, as Python works it out from its audio", not missing, missing[:3])
    check("where each old track went, and the record that takes it back",
          all(f"into the trash, at {runner.trash() / 'files' / path.name}\n" in report for path in album.paths)
          and f"Run record: {record}\n" in report and f"To take this back: draudio undo {record}\n" in report,
          report[-700:])
    check("and it's said where it is", f"heal report: {folder / REPORT}" in result.stdout, result.stdout[-300:])

    folder = work / "split-wrong-log"
    folder.mkdir()
    bad_split(album, folder)
    (folder / "Long Mix.log").write_bytes(eac_image_log(album.sectors, crc(album.image) ^ 1))
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("with a log whose CRC no join gives, it's left alone", result.returncode == 0
          and "left alone: joined up" in result.stdout and stamps(folder) == before, result.stdout[-600:])


def test_junk_after_audio(album, work):
    print("A bad split with something after a track's audio, which flac fails once every sample is out")
    # Zeros after one track's last frame and an ID3v1 tag after another's: flac decodes every
    # sample, then fails. Their audio is whole, so the split heals as any other.
    folder = work / "split-junk"
    folder.mkdir()
    bad_split(album, folder, shifted=(5, 12))
    with open(folder / album.paths[2].name, "ab") as f:
        f.write(bytes(472))
    with open(folder / album.paths[6].name, "ab") as f:
        f.write(b"TAG" + b"Paper Lanterns".ljust(125, b"\0"))
    (folder / "Long Mix.log").write_bytes(eac_image_log(album.sectors, crc(album.image)))
    runner = Draudio(work, "junk")
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a dry run proves the heal", dry.returncode == 0
          and f"{album.count} tracks cut wrongly, healed by the EAC V1.0 beta 3 log" in dry.stdout
          and f"Would be cut into {album.count} tracks" in dry.stdout, dry.stdout[-800:])
    result = runner.run("cue-medic", "--no-scan", folder)
    check("healed", result.returncode == 0 and f"Cut into {album.count} tracks" in result.stdout,
          result.stdout[-800:])
    check("every track is the original's audio, by Python's CRCs", tracks_are(folder, album.tracks))


def test_track_log_split(album, work):
    print("A bad split of tracks ripped one by one, healed by the CRC of each track in its log")
    track_log = eac_track_log([(sectors, crc(track)) for sectors, track in zip(album.sectors, album.tracks)])
    runner = Draudio(work, "track-log")
    folder = work / "track-log split"
    folder.mkdir()
    bad_split(album, folder, shifted=(5, 12))
    (folder / "Quiet Places.log").write_bytes(track_log)
    before = runner.run("logs", folder)
    check("draudio logs finds every track wrong", before.returncode == 1
          and f"EAC V1.3, {album.count} tracks" in before.stdout, before.stdout[-400:])
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a dry run joins them by the log's CRC of each track, with the doubled blocks out",
          dry.returncode == 0 and f"{album.count} tracks cut wrongly, healed by the EAC V1.3 log" in dry.stdout
          and "the old tracks join into the tracks Quiet Places.log has CRCs of, end to end, once the block "
          f"doubled at each of {album.count - 1} cuts is left out" in dry.stdout
          and "joined, the tracks are the image the log's CRC of each track adds up to" in dry.stdout
          and f"every track is the rip EAC V1.3 has: {album.count} bit for bit" in dry.stdout, dry.stdout[-900:])
    result = runner.run("cue-medic", "--no-scan", folder)
    check("healed, every track the original's audio", result.returncode == 0
          and f"Cut into {album.count} tracks" in result.stdout and tracks_are(folder, album.tracks),
          result.stdout[-600:])
    after = runner.run("logs", folder)
    check("and draudio logs proves each by its own CRC", after.returncode == 0
          and "all bit for bit as ripped" in after.stdout, after.stdout[-400:])
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    check("the heal report says how", "Joined, the tracks are the image the log's CRC of each track adds up to"
          in report, report[:1200])

    good = work / "track-log rip"
    good.mkdir()
    for path in album.paths:
        shutil.copy(path, good / path.name)
    (good / "Quiet Places.log").write_bytes(track_log)
    before = stamps(good)
    result = runner.run("cue-medic", "--no-scan", "-v", good)
    check("tracks cut where the log's are aren't even looked at", result.returncode == 0
          and "No disc images with CUE sheets" in result.stdout and stamps(good) == before,
          result.stdout[-400:])

    wrong = work / "track-log wrong"
    wrong.mkdir()
    bad_split(album, wrong)
    tracks = [(sectors, crc(track)) for sectors, track in zip(album.sectors, album.tracks)]
    tracks[3] = (tracks[3][0], tracks[3][1] ^ 1)
    (wrong / "Quiet Places.log").write_bytes(eac_track_log(tracks))
    before = stamps(wrong)
    result = runner.run("cue-medic", "--no-scan", wrong)
    check("with a CRC of a track no join gives, it's left alone", result.returncode == 0
          and "left alone: joined up in the order of their names, with or without the blocks doubled at their "
          "cuts, they aren't the tracks the log has CRCs of, end to end" in result.stdout and stamps(wrong) == before,
          result.stdout[-600:])


def range_log(image_crc):
    """EAC 0.95's log of a range ripped to one file: an image CRC, and no table of contents."""
    lines = ["EAC extraction logfile for CD", "Somebody / Far Shore", "", "Used drive  : ", "", "",
             "Range status and errors", "Selected range", "     Filename Somebody - Far Shore.wav", "",
             "     Peak level 100.0 %", "     Range quality 100.0 %", f"     CRC {image_crc:08X}", "     Copy OK", "",
             "No errors occured", "", "End of status report"]
    return ("\r\n".join(lines) + "\r\n").encode("ascii")


def accuraterip_sums(track, first, last):
    """AccurateRip's v1 and v2 of a track, as its reference code adds them up."""
    frames = struct.unpack(f"<{len(track) // 4}I", track)
    begin, end = (2940 if first else 1), (len(frames) - 2940 if last else len(frames))
    v1 = v2 = 0
    for position in range(begin, end + 1):
        product = frames[position - 1] * position
        v1 = (v1 + product) & 0xFFFFFFFF
        v2 = (v2 + (product & 0xFFFFFFFF) + (product >> 32)) & 0xFFFFFFFF
    return v1, v2


def accuraterip_name(starts, leadout):
    """A disc's name in AccurateRip's database, from its tracks' first sectors and where it ends."""
    count = len(starts)
    id1 = (sum(starts) + leadout) & 0xFFFFFFFF
    id2 = (sum(max(start, 1) * number for number, start in enumerate(starts, 1)) + leadout * (count + 1)) & 0xFFFFFFFF
    sums = sum(sum(map(int, str((start + 150) // 75))) for start in starts)
    cddb = ((sums % 255) << 24) | (((leadout + 150) // 75 - (starts[0] + 150) // 75) << 8) | count
    name = f"dBAR-{count:03}-{id1:08x}-{id2:08x}-{cddb:08x}"
    return name, f"accuraterip/{id1 & 15:x}/{id1 >> 4 & 15:x}/{id1 >> 8 & 15:x}/{name}.bin"


class Services:
    """MusicBrainz and AccurateRip, played by a folder served on this machine, with every request
    it's asked. While `busy` is above 0, each request is answered 503, as MusicBrainz does when
    it's busy, and counts it down."""

    def __init__(self, root):
        self.root, self.asked, self.busy = root, [], 0
        asked, services = self.asked, self

        class Handler(http.server.SimpleHTTPRequestHandler):
            def do_GET(self):
                asked.append((self.path, self.headers.get("User-Agent", "")))
                if services.busy > 0:
                    services.busy -= 1
                    self.send_error(503, "busy")
                    return
                super().do_GET()

            def log_message(self, *args):
                pass

        root.mkdir(parents=True, exist_ok=True)
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0),
                                                      functools.partial(Handler, directory=str(root)))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}"

    def put(self, path, body):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_bytes(body)

    def stop(self):
        self.server.shutdown()


def test_no_toc_split(work):
    print("A bad split beside a log with no table of contents, cut where MusicBrainz, a TOC given or "
          "AccurateRip says")
    release = "00000000-0000-4000-8000-00000000f42e"
    seconds = (2.0, 2.4, 3.0, 2.2, 2.6)
    songs = [noise(length, 4200 + n) for n, length in enumerate(seconds)]
    sectors = [len(song) // SECTOR for song in songs]
    assert all(len(song) % SECTOR == 0 for song in songs)
    starts = [sum(sectors[:n]) for n in range(len(songs))]
    leadout = sum(sectors)
    joined = b"".join(songs)
    numbers = " ".join(map(str, [1, len(songs), leadout + 150, *(start + 150 for start in starts)]))
    services = Services(work / "services")
    runner = Draudio(work, "no-toc")
    runner.env.update(DRAUDIO_MUSICBRAINZ_URL=services.url, DRAUDIO_ACCURATERIP_URL=services.url)
    services.put(f"ws/2/release/{release}", json.dumps({"media": [{"position": 1, "discs": [
        {"id": "Far_Shore_disc-id-for-testing", "offsets": [start + 150 for start in starts],
         "sectors": leadout + 150}]}]}).encode())
    sums = [accuraterip_sums(song, n == 0, n == len(songs) - 1) for n, song in enumerate(songs)]
    name, path = accuraterip_name(starts, leadout)

    def pressing(crcs):
        return bytes([len(songs)]) + bytes(12) + b"".join(bytes([7]) + struct.pack("<I", crc) + bytes(4)
                                                          for crc in crcs)
    services.put(path, pressing([v1 for v1, _ in sums]) + pressing([v2 for _, v2 in sums]))

    def split(folder, early=()):
        """Cut on FLAC's 4,096-frame grid, each block at a cut in both tracks beside it; tracks in
        `early` cut 30 sectors before they start, at their gap."""
        grid = 4096 * 4
        folder.mkdir(parents=True)
        cuts = [-(-((start - (30 if number in early else 0)) * SECTOR) // grid) * grid
                for number, start in enumerate(starts[1:], 2)]
        edges = [0, *cuts, len(joined)]
        for index, (begin, end) in enumerate(zip(edges, edges[1:])):
            path = folder / f"{index + 1:02}. Song {index + 1}.flac"
            encode(joined[begin - (grid if index else 0):end], path, "-8")
            tags = FLAC(path)
            tags["MUSICBRAINZ_ALBUMID"] = release
            tags.save()
        (folder / "Far Shore.log").write_bytes(range_log(crc(joined)))
        return folder

    folder = split(work / "no-toc" / "plain")
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("with nothing to say where each track starts, it's left alone and asks nothing",
          result.returncode == 0 and "so they can't be cut again without one, found with --musicbrainz or given "
          "with --toc" in result.stdout and not services.asked and stamps(folder) == before, result.stdout[-600:])
    result = runner.run("cue-medic", "--no-scan", "--dry-run", "--toc", numbers, folder)
    check("a TOC given in MusicBrainz's numbers cuts it, held to the split's own cuts",
          result.returncode == 0 and "Would be cut into 5 tracks, every one proved" in result.stdout
          and "each track starts where the table of contents given puts it, inside the block the split doubled at "
          "its cut" in result.stdout and not services.asked, result.stdout[-900:])
    # Another rip's log with no table of contents either, first by name: nothing but the CRC says
    # which of the two the split is of.
    (folder / "Another.log").write_bytes(range_log(crc(joined) ^ 1))
    result = runner.run("cue-medic", "--no-scan", "--dry-run", "--toc", numbers, folder)
    check("beside another such log, it's healed by the one whose CRC it joins into", result.returncode == 0
          and "Would be cut into 5 tracks, every one proved" in result.stdout, result.stdout[-900:])
    (folder / "Another.log").unlink()
    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", folder)
    check("--musicbrainz finds the disc ID of the release in the tracks' tags, and heals it",
          result.returncode == 0 and "Cut into 5 tracks" in result.stdout
          and "each track starts where MusicBrainz's disc ID Far_Shore_disc-id-for-testing, of medium 1 of release "
          f"{release} puts it" in result.stdout and tracks_are(folder, songs), result.stdout[-900:])
    check("asking MusicBrainz once, by name, and AccurateRip not at all",
          [path for path, _ in services.asked] == [f"/ws/2/release/{release}?inc=discids&fmt=json"]
          and all(agent.startswith("draudio/") for _, agent in services.asked), services.asked)
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    check("the heal report says where each track's start came from",
          "MusicBrainz's disc ID Far_Shore_disc-id-for-testing" in report, report[:1500])

    services.asked.clear()
    folder = split(work / "no-toc" / "at the gaps", early=(3, 4))
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", folder)
    check("cut at two tracks' gaps, MusicBrainz's TOC isn't held up by the split, so it's left alone",
          result.returncode == 0 and "left alone" in result.stdout
          and "starts track 3 where the split didn't cut" in result.stdout and stamps(folder) == before,
          result.stdout[-700:])
    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", "--accuraterip", folder)
    check("but with AccurateRip agreeing with every track, it's healed",
          result.returncode == 0 and "Cut into 5 tracks" in result.stdout
          and f"AccurateRip's {name} agrees with every track MusicBrainz's disc ID" in result.stdout
          and "each with at least 7 rips" in result.stdout
          and f"cut, every track is still what AccurateRip's {name} has" in result.stdout
          and tracks_are(folder, songs), result.stdout[-900:])
    check("AccurateRip asked by the disc's name", f"/{path}" in [p for p, _ in services.asked], services.asked)

    folder = split(work / "no-toc" / "wrong toc")
    before = stamps(folder)
    wrong = numbers.split()
    wrong[5] = str(int(wrong[5]) + 20)
    result = runner.run("cue-medic", "--no-scan", "--toc", " ".join(wrong), "--accuraterip", folder)
    check("a TOC given that starts a track elsewhere, which AccurateRip hasn't, is left alone",
          result.returncode == 0 and "the table of contents given starts track 3 where the split didn't cut"
          in result.stdout and "AccurateRip has no disc laid out as the table of contents given has it"
          in result.stdout and stamps(folder) == before, result.stdout[-700:])

    services.put(path, pressing([v1 ^ (n == 2) for n, (v1, _) in enumerate(sums)]))
    folder = split(work / "no-toc" / "disagreed", early=(3, 4))
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", "--accuraterip", folder)
    check("and where AccurateRip has another track, it's left alone",
          result.returncode == 0 and f"AccurateRip's {name} has another track 3 than" in result.stdout
          and stamps(folder) == before, result.stdout[-700:])

    sheet_path = work / "no-toc" / "image.cue"
    sheet_path.write_text(sheet("image.wav", starts, [f"Song {n}" for n in range(1, 6)]))
    folder = split(work / "no-toc" / "by a sheet")
    result = runner.run("cue-medic", "--no-scan", "--toc", sheet_path, folder)
    check("a CUE sheet of the image given does as well", result.returncode == 0
          and "Cut into 5 tracks" in result.stdout and "where the CUE sheet given puts it" in result.stdout
          and tracks_are(folder, songs), result.stdout[-700:])
    result = runner.run("cue-medic", "--no-scan", "--toc", "1 2 nonsense", folder)
    check("and a TOC that's neither stops the run before anything", result.returncode == 1
          and "--toc: 1 2 nonsense is no file" in result.stderr, result.stderr[-300:])
    services.stop()


def test_search_by_lengths(work):
    print("A bad split tagged as another edition, or as none: MusicBrainz's search by the tracks' lengths "
          "finds the disc that fits, and the report names its release to tag them as")
    club, retail, later = ("00000000-0000-4000-8000-0000000c1ab0", "00000000-0000-4000-8000-0000000e7a11",
                           "00000000-0000-4000-8000-00000000a2e5")
    pregap = 32
    songs = [noise(length, 4300 + n) for n, length in enumerate((2.0, 2.4, 3.0, 2.2, 2.6))]
    # Track 1 opens with 0.43 s of digital silence, which one pressing's TOC has as a pregap.
    songs[0] = bytes(pregap * SECTOR) + songs[0]
    assert all(len(song) % SECTOR == 0 for song in songs)
    starts = [sum(len(song) for song in songs[:n]) // SECTOR for n in range(len(songs))]
    leadout = sum(len(song) for song in songs) // SECTOR
    joined = b"".join(songs)

    def disc(name, offsets, end):
        return {"id": name, "offsets": offsets, "sectors": end}

    exact = disc("Far_Shore_retail-disc-for-test", [start + 150 for start in starts], leadout + 150)
    twin = disc("Far_Shore_pregap-disc-for-test", [150 + pregap] + [start + 150 for start in starts[1:]],
                leadout + 150)
    club_disc = disc("Far_Shore_club-disc-for-test", [150] + [start + 141 for start in starts[1:]], leadout + 117)

    def release(mbid, discs, **about):
        return {"id": mbid, "title": "Far Shore", "artist-credit": [{"name": "Paper Lanterns", "joinphrase": ""}],
                "media": [{"position": 1, "format": "CD", "discs": discs}], **about}

    found = {"releases": [
        release(club, [club_disc], disambiguation="club edition", country="US", date="1994"),
        release(retail, [club_disc, exact, twin], country="US", date="1994-04-26", barcode="000000000042",
                **{"label-info": [{"catalog-number": "PL-0042", "label": {"name": "Paper Lanterns Records"}}]}),
        release(later, [twin], country="JP", date="2006-08-23")]}
    services = Services(work / "search-services")
    services.put(f"ws/2/release/{club}", json.dumps({"media": [{"position": 1, "discs": [club_disc]}]}).encode())
    services.put("ws/2/discid/-", json.dumps(found).encode())
    runner = Draudio(work, "search")
    runner.env.update(DRAUDIO_MUSICBRAINZ_URL=services.url, DRAUDIO_ACCURATERIP_URL=services.url)

    def split(folder, album=club):
        """Cut on FLAC's 4,096-frame grid, each block at a cut in both tracks beside it."""
        grid = 4096 * 4
        folder.mkdir(parents=True)
        cuts = [-(-(start * SECTOR) // grid) * grid for start in starts[1:]]
        edges = [0, *cuts, len(joined)]
        for index, (begin, end) in enumerate(zip(edges, edges[1:])):
            path = folder / f"{index + 1:02}. Song {index + 1}.flac"
            encode(joined[begin - (grid if index else 0):end], path, "-8")
            if album:
                tags = FLAC(path)
                tags["MUSICBRAINZ_ALBUMID"] = album
                tags.save()
        (folder / "Far Shore.log").write_bytes(range_log(crc(joined)))
        return folder

    def searched_with():
        """The search's request, and the numbers of the TOC sent in it."""
        search = next((path for path, _ in services.asked if path.startswith("/ws/2/discid/-?")), "")
        query = urllib.parse.parse_qs(urllib.parse.urlsplit(search).query)
        return query, [int(n) for n in query.get("toc", [""])[0].split()]

    site = services.url
    retail_source = ("MusicBrainz's disc ID Far_Shore_retail-disc-for-test, found by the tracks' lengths, of medium "
                     f"1 of release {retail}")
    twin_source = ("MusicBrainz's disc ID Far_Shore_pregap-disc-for-test, found by the tracks' lengths, of medium "
                   f"1 of release {retail} and 1 more")
    folder = split(work / "search" / "club tags")
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", "--dry-run", "--musicbrainz", folder)
    out = result.stdout
    check("tagged as another edition, the disc that fits is found by the tracks' lengths, and heals them",
          result.returncode == 0 and "Would be cut into 5 tracks, every one proved" in out
          and f"each track starts where {retail_source} puts it, inside the block the split doubled at its cut" in out
          and stamps(folder) == before, out[-1800:])
    check("the disc with the silence before track 1 as a pregap cuts alike, so it's the same answer, named beside it",
          f"{twin_source} cuts every track in the same place, but has the 0.43 s of silence before track 1 as a "
          "pregap" in out and "layouts that cut them in different places" not in out, out[-1800:])
    check("the report says the tags name another edition, and links each release the discs that fit are of",
          f"the tracks are tagged as {site}/release/{club} (Paper Lanterns, Far Shore, club edition, US 1994), but "
          "none of its discs is laid out as the tracks are, so they were most likely tagged as another edition than "
          "the one ripped: the discs that fit, MusicBrainz's disc IDs Far_Shore_retail-disc-for-test and "
          "Far_Shore_pregap-disc-for-test, which cut the tracks alike, are of the 2 releases below, one of which was "
          "ripped. To tag the tracks as that one, look it up in a tagger such as Picard by its link" in out
          and f"note: medium 1 of {site}/release/{retail} (Paper Lanterns, Far Shore, US 1994-04-26, Paper Lanterns "
          "Records PL-0042, barcode 000000000042)" in out
          and f"note: medium 1 of {site}/release/{later} (Paper Lanterns, Far Shore, JP 2006-08-23)" in out,
          out[-1800:])
    query, toc = searched_with()
    check("asking for the release tagged, then searching by the split's own layout, and nothing more",
          [path for path, _ in services.asked][:1] == [f"/ws/2/release/{club}?inc=discids&fmt=json"]
          and len(services.asked) == 2 and toc[:3] == [1, 5, leadout + 150] and len(toc) == 8
          and all(abs(guess - (start + 150)) <= 4 for guess, start in zip(toc[3:], starts))
          and query.get("cdstubs") == ["no"] and query.get("inc") == ["labels artist-credits"]
          and sorted(query) == ["cdstubs", "fmt", "inc", "toc"]
          and all(agent.startswith("draudio/") for _, agent in services.asked), services.asked)

    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", folder)
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    check("healed, every sample, with the silence kept at the start of track 1, where the split had it",
          result.returncode == 0 and "Cut into 5 tracks" in result.stdout and tracks_are(folder, songs),
          result.stdout[-900:])
    check("and the heal report keeps the release's link to tag them by",
          f"Medium 1 of {site}/release/{retail} (Paper Lanterns" in report
          and "most likely tagged as another edition than the one ripped" in report, report[:3000])

    services.asked.clear()
    folder = split(work / "search" / "no tags", album=None)
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", "--dry-run", "--musicbrainz", folder)
    check("with no release tagged, the search alone finds the disc, and says so",
          result.returncode == 0 and "Would be cut into 5 tracks, every one proved" in result.stdout
          and "note: the tracks have no MusicBrainz release ID, and the discs that fit" in result.stdout
          and [path.split("?")[0] for path, _ in services.asked] == ["/ws/2/discid/-"], result.stdout[-900:])

    services.asked.clear()
    services.busy = 1
    result = runner.run("cue-medic", "--no-scan", "--dry-run", "--musicbrainz", folder)
    check("MusicBrainz busy, it's asked again after a wait",
          result.returncode == 0 and "Would be cut into 5 tracks, every one proved" in result.stdout
          and [path.split("?")[0] for path, _ in services.asked] == ["/ws/2/discid/-"] * 2, result.stdout[-600:])

    result = runner.run("cue-medic", "--no-scan", "--dry-run", "--musicbrainz", "--accuraterip", folder)
    check("what AccurateRip said is in the report, though the split's cuts alone hold the layout up",
          result.returncode == 0 and "Would be cut into 5 tracks, every one proved" in result.stdout
          and f"note: AccurateRip has no disc laid out as {retail_source} has it, so the split's own cuts alone say "
          "where each track starts" in result.stdout, result.stdout[-1200:])

    # AccurateRip has the pregap disc, its track 1 starting after the silence: held up both ways, it's
    # taken, its silence kept in track 1, which is held to AccurateRip only before the cut.
    tracks = [songs[0][pregap * SECTOR:]] + songs[1:]
    sums = [accuraterip_sums(track, n == 0, n == len(tracks) - 1) for n, track in enumerate(tracks)]
    name, path = accuraterip_name([pregap] + starts[1:], leadout)

    def pressing(crcs):
        return bytes([len(crcs)]) + bytes(12) + b"".join(bytes([7]) + struct.pack("<I", c) + bytes(4) for c in crcs)

    services.put(path, pressing([v1 for v1, _ in sums]) + pressing([v2 for _, v2 in sums]))
    folder = split(work / "search" / "accuraterip", album=None)
    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", "--accuraterip", folder)
    out = result.stdout
    check("with AccurateRip agreeing with the pregap disc, that's the one taken, and every sample is kept",
          result.returncode == 0 and "Cut into 5 tracks" in out
          and f"AccurateRip's {name} agrees with every track {twin_source} gives" in out
          and f"the 0.43 s of silence before track 1 that {twin_source} has as a pregap is nothing but silence" in out
          and f"{retail_source} cuts every track in the same place" in out
          and f"cut, every track but track 1, which keeps the silence before it, is still what AccurateRip's {name} "
          "has" in out and tracks_are(folder, songs), out[-1800:])

    services.put("ws/2/discid/-", json.dumps({"releases": [found["releases"][0]]}).encode())
    folder = split(work / "search" / "nothing fits", album=None)
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", "--musicbrainz", folder)
    check("with no disc found that fits, it's left alone, and says what the search found",
          result.returncode == 0 and "left alone" in result.stdout
          and "MusicBrainz's search by the tracks' lengths found no other disc as long as the tracks joined, with as "
          "many tracks" in result.stdout and stamps(folder) == before, result.stdout[-900:])
    services.stop()


def pregap_split(folder, before, songs, form, frame_copy=True, shift=40):
    """A disc whose track 1 starts after `before`, its pregap, split one of the ways splitters do:
    the pregap at the start of track 1, left out, or in a file of its own. Cut like CUE Splitter on
    FLAC's grid with the block at each cut doubled, and at the gap `shift` sectors before each track,
    or cleanly at each track. Returns the log's TOC lengths and the image's CRC."""
    folder.mkdir()
    grid = 4096 * 4
    image = before + b"".join(songs)
    starts = [len(before) + sum(len(s) for s in songs[:n]) for n in range(len(songs))]
    if form == "left out":
        audio, cuts = image[len(before):], [start - len(before) for start in starts[1:]]
    elif form == "in track 1":
        audio, cuts = image, starts[1:]
    else:
        audio, cuts = image, starts
    names = ([] if form != "own file" else ["00. Pregap.flac"]) \
        + [f"{n:02}. Song {n}.flac" for n in range(1, len(songs) + 1)]
    if frame_copy:
        cuts = [-(-(cut - (shift * SECTOR if cut != len(before) else 0)) // grid) * grid for cut in cuts]
    edges = [0] + cuts + [len(audio)]
    for index, (begin, end) in enumerate(zip(edges, edges[1:])):
        if index and frame_copy:
            begin -= grid
        encode(audio[begin:end], folder / names[index], "-5")
        tags = FLAC(folder / names[index])
        tags["TITLE"] = names[index][4:-5]
        tags["ALBUM"] = "Pregaps"
        tags["REPLAYGAIN_TRACK_GAIN"] = "-3.00 dB"
        tags.save()
    log = eac_image_log([len(s) // SECTOR for s in songs], crc(image), first=len(before) // SECTOR)
    (folder / "Pregaps.log").write_bytes(log)


def dither(sectors, seed):
    """Audio no one could hear, but not silence: each sample -1, 0 or 1, as a mastering's dither."""
    rng = random.Random(seed)
    return b"".join(rng.choice((b"\xff\xff", b"\x00\x00", b"\x01\x00")) for _ in range(sectors * SECTOR // 2))


def test_quiet_pregap(work):
    print("A pregap of dither, as a real image rip has: kept, and named and titled as silence")
    runner = Draudio(work, "quiet", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(3, 60 + n) for n in range(3)]
    before = dither(33, 61)
    folder = work / "quiet-image"
    folder.mkdir()
    wav(before + b"".join(songs), folder / "image.wav")
    lead = len(before) // SECTOR
    starts = [lead + sum(len(s) for s in songs[:n]) // SECTOR for n in range(3)]
    (folder / "image.cue").write_text(sheet("image.wav", starts, ["Song 1", "Song 2", "Song 3"], hidden=True))
    result = runner.run("cue-medic", folder)
    quiet = folder / "00. [silence].flac"
    check("an image's is cut to 00. [silence].flac, every sample kept", result.returncode == 0
          and quiet.exists() and not (folder / "00. Hidden track.flac").exists()
          and tracks_are(folder, [before] + songs), result.stdout[-900:] + str(listing(folder)))
    tags = FLAC(quiet) if quiet.exists() else {}
    check("titled [silence], MusicBrainz's title for silence on purpose", tags.get("title") == ["[silence]"]
          and tags.get("tracknumber") == ["0"], dict(tags))
    check("and said", "the 0.44 s before track 1 isn't all zeros, so it's kept, but it's too quiet to hear, "
          "so it's named and titled [silence]" in result.stdout, result.stdout[-900:])
    check("so the scan after finds nothing wrong with it", "Changed 4 files" in result.stdout
          and "no sound in them" not in result.stdout, result.stdout[-600:])

    folder = work / "quiet-split"
    pregap_split(folder, before, songs, "in track 1")
    result = runner.run("cue-medic", "--no-scan", folder)
    tags = FLAC(folder / "00. [silence].flac") if (folder / "00. [silence].flac").exists() else {}
    check("a split that kept it at the start of track 1 is healed with it in 00. [silence].flac",
          result.returncode == 0 and tracks_are(folder, [before] + songs) and tags.get("title") == ["[silence]"],
          result.stdout[-900:] + str(listing(folder)))


def test_pregaps(work):
    print("A disc with a pregap before track 1, however the split kept it")
    runner = Draudio(work, "pregaps", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(3, 40 + n) for n in range(3)]
    silence, music = bytes(33 * SECTOR), random.Random(99).randbytes(33 * SECTOR)
    for name, before, form in (("silent, in track 1", silence, "in track 1"),
                               ("silent, left out", silence, "left out"),
                               ("silent, its own file", silence, "own file"),
                               ("music, its own file", music, "own file")):
        folder = work / f"pregap {name}"
        pregap_split(folder, before, songs, form)
        dry = runner.run("cue-medic", "--no-scan", "--dry-run", "-v", folder)
        result = runner.run("cue-medic", "--no-scan", "-v", folder)
        wanted = songs if before == silence else [music] + songs
        check(f"healed, the pregap {name}", result.returncode == 0 and "Would be cut into" in dry.stdout
              and "Cut into" in result.stdout and tracks_are(folder, wanted), dry.stdout[-900:])
        logs = runner.run("logs", "-v", folder)
        check(f"and draudio logs calls it whole ({name})", logs.returncode == 0
              and "all bit for bit as ripped" in logs.stdout and "in no log" not in logs.stdout,
              logs.stdout[-600:])
        if form == "left out":
            check("the silence no file holds is said", "0.44 s of silence before track 1, which the log's "
                  "CRC counts, is in no file" in result.stdout, result.stdout[-600:])
        if before == music:
            check("music before track 1 keeps its own file and name", (folder / "00. Pregap.flac").exists()
                  and FLAC(folder / "00. Pregap.flac").get("title") == ["Pregap"])
        else:
            check(f"silence before track 1 is no track ({name})", not (folder / "00. Pregap.flac").exists()
                  and not (folder / "00. Hidden track.flac").exists(), listing(folder))

    # Music before track 1 that a split left out is gone, and no CRC can say otherwise.
    folder = work / "pregap music, left out"
    pregap_split(folder, music, songs, "left out")
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("music a split left out can't be healed, so it's left alone", result.returncode == 0
          and "left alone: joined up" in result.stdout and stamps(folder) == before, result.stdout[-600:])

    # Split right, nothing needs doing, and draudio logs says so.
    for name, before, form in (("silent, left out", silence, "left out"), ("music, its own file", music, "own file")):
        folder = work / f"pregap split right, {name}"
        pregap_split(folder, before, songs, form, frame_copy=False)
        logs = runner.run("logs", "-v", folder)
        said = "pregap: the 0.44 s of silence before track 1 was left out" if before == silence \
            else "pregap: 00. Pregap.flac: what comes before track 1"
        check(f"split right, draudio logs proves it ({name})", logs.returncode == 0
              and "all bit for bit as ripped" in logs.stdout and said in logs.stdout, logs.stdout[-600:])
        stamped = stamps(folder)
        result = runner.run("cue-medic", "--no-scan", "-v", folder)
        check(f"and CUE Medic leaves it be ({name})", result.returncode == 0
              and "its tracks are already the rip" in result.stdout and stamps(folder) == stamped,
              result.stdout[-600:])

    # An image with a pregap of silence, cut by its CUE sheet, proved by its log.
    folder = work / "pregap image"
    folder.mkdir()
    image = silence + b"".join(songs)
    wav(image, folder / "image.wav")
    lead = len(silence) // SECTOR
    starts = [lead + sum(len(s) for s in songs[:n]) // SECTOR for n in range(3)]
    (folder / "image.cue").write_text(sheet("image.wav", starts, ["Song 1", "Song 2", "Song 3"], hidden=True))
    (folder / "image.log").write_bytes(eac_image_log([len(s) // SECTOR for s in songs], crc(image), first=lead))
    result = runner.run("cue-medic", "--no-scan", "-v", folder)
    check("an image with a pregap is cut, and its log proves the tracks", result.returncode == 0
          and "every track is the rip EAC V1.0 beta 3 has: 3 bit for bit" in result.stdout
          and tracks_are(folder, songs), result.stdout[-800:])


def small_album(folder, tracks=6, seconds=2.0, seed=7):
    folder.mkdir(parents=True)
    songs = [noise(seconds, seed * 100 + n) for n in range(tracks)]
    sectors = [len(song) // SECTOR for song in songs]
    wav(b"".join(songs), folder / "image.wav")
    starts = [sum(sectors[:n]) for n in range(tracks)]
    (folder / "image.cue").write_text(sheet("image.wav", starts, [f"Song {n}" for n in range(1, tracks + 1)]))
    return songs


def test_where_old_audio_goes(work):
    print("Where the old audio goes: a Wounded audio folder, deleted, or a trash at the top of its filesystem")
    level = "[cue_medic]\ncompression_level = 0\n"
    runner = Draudio(work, "folder", level + 'replaced = "folder"\n')
    folder = work / "to-folder"
    songs = small_album(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    wounded = folder / "Wounded audio"
    check("into Wounded audio, each name ending .woundedaudio", result.returncode == 0 and tracks_are(folder, songs)
          and sorted(p.name for p in wounded.iterdir()) == ["image.cue.woundedaudio", "image.wav.woundedaudio"],
          result.stdout[-500:])
    checked = runner.run("check", folder)
    check("and nothing takes them for music", "6 files" in checked.stdout, checked.stdout[-300:])
    # Undone with the trash in use, the tracks go there, and the folder they came out of is empty.
    (runner.home / "config/draudio/config.toml").write_text(level)
    undo = runner.run("undo")
    check("undo brings them back, and takes the empty folder away", undo.returncode == 0
          and (folder / "image.wav").exists() and not wounded.exists() and not flacs(folder)
          and len(listing(runner.trash() / "files")) == 6, undo.stdout[-400:])

    runner = Draudio(work, "delete", level + 'replaced = "delete"\n')
    folder = work / "to-delete"
    songs = small_album(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("deleted", result.returncode == 0 and tracks_are(folder, songs)
          and sorted(p.name for p in folder.iterdir()) == [f"0{n}. Song {n}.flac" for n in range(1, 7)] + [REPORT],
          sorted(p.name for p in folder.iterdir()))
    undo = runner.run("undo")
    check("and undo can't bring it back, and says so", undo.returncode == 1 and "was deleted" in undo.stdout
          and tracks_are(folder, songs), undo.stdout[-400:])

    volume = work / "volume"
    made = subprocess.run(["btrfs", "subvolume", "create", str(volume)], capture_output=True)
    if made.returncode != 0:
        print("    (no btrfs subvolume can be made here, so a trash at a filesystem's top isn't tested)")
        return
    try:
        runner = Draudio(work, "top", level)
        folder = volume / "album"
        songs = small_album(folder)
        result = runner.run("cue-medic", "--no-scan", folder)
        top = volume / f".Trash-{os.getuid()}"
        info = (top / "info/image.wav.trashinfo")
        check("on another filesystem, the trash at its top", result.returncode == 0 and tracks_are(folder, songs)
              and (top / "files/image.wav").exists() and info.exists(), result.stdout[-500:])
        check("its Path is from the top", info.exists() and "Path=album/image.wav\n" in info.read_text(),
              info.read_text() if info.exists() else "")
        check("which is 0700", (top.stat().st_mode & 0o777) == 0o700)
        undo = runner.run("undo")
        check("and undo takes it back out", undo.returncode == 0 and (folder / "image.wav").exists()
              and not info.exists(), undo.stdout[-400:])
        shutil.rmtree(top)
        top.write_text("not a folder")
        result = runner.run("cue-medic", "--no-scan", folder)
        check("where the trash can't be used, Wounded audio, and why", result.returncode == 0
              and "the trash can't be used" in result.stdout
              and (folder / "Wounded audio/image.wav.woundedaudio").exists(), result.stdout[-500:])
    finally:
        shutil.rmtree(volume / "album", ignore_errors=True)
        for leftover in volume.iterdir():
            if leftover.is_dir():
                shutil.rmtree(leftover)
            else:
                leftover.unlink()
        subprocess.run(["btrfs", "subvolume", "delete", str(volume)], capture_output=True)


def test_left_alone(album, work):
    print("Left alone: a name taken, a read-only image, a sheet whose audio isn't there, and tracks already right")
    runner = Draudio(work, "alone", "[cue_medic]\ncompression_level = 0\n")
    folder = work / "taken"
    small_album(folder)
    (folder / "03. Song 3.flac").write_bytes(b"someone else's")
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a name taken", result.returncode == 0 and "left alone: " in result.stdout
          and "03. Song 3.flac is already there" in result.stdout and stamps(folder) == before, result.stdout[-400:])
    folder = work / "locked"
    small_album(folder)
    (folder / "image.wav").chmod(0o444)
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a read-only image", result.returncode == 0 and "image.wav is read-only" in result.stdout
          and stamps(folder) == before, result.stdout[-400:])
    (folder / "image.wav").chmod(0o644)
    folder = work / "missing"
    small_album(folder)
    (folder / "image.wav").rename(folder / "elsewhere.flac.txt")
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a sheet whose audio isn't there", result.returncode == 0
          and "the audio it names, image.wav, isn't here" in result.stdout, result.stdout[-400:])
    folder = work / "past-end"
    small_album(folder, tracks=3)
    cue = folder / "image.cue"
    cue.write_text(cue.read_text().replace("INDEX 01 00:04:00", "INDEX 01 09:00:00"))
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a track past the end of the audio", result.returncode == 0 and "starts past the end" in result.stdout,
          result.stdout[-400:])
    folder = work / "already"
    folder.mkdir()
    for path in album.paths[:3]:
        shutil.copy(path, folder / path.name)
    (folder / "image.log").write_bytes(eac_image_log(album.sectors[:3], crc(b"".join(album.tracks[:3]))))
    result = runner.run("cue-medic", "--no-scan", "-v", folder)
    check("tracks already the rip need nothing", result.returncode == 0
          and "its tracks are already the rip" in result.stdout, result.stdout[-400:])


def test_two_images(work):
    print("Two images in one folder, two discs, each cut and undone on its own")
    runner = Draudio(work, "two", "[cue_medic]\ncompression_level = 0\n")
    folder = work / "two-discs"
    folder.mkdir()
    discs = []
    for disc in (1, 2):
        songs = [noise(1, disc * 10 + n) for n in range(3)]
        discs.append(songs)
        sectors = [len(song) // SECTOR for song in songs]
        wav(b"".join(songs), folder / f"CD{disc}.wav")
        starts = [sum(sectors[:n]) for n in range(3)]
        (folder / f"CD{disc}.cue").write_text(sheet(f"CD{disc}.wav", starts, ["One", "Two", "Three"]))
    result = runner.run("cue-medic", "--no-scan", "--jobs", "4", folder)
    names = [p.name for p in flacs(folder)]
    check("each disc's tracks carry its number", result.returncode == 0 and names == [
        "1-01. One.flac", "1-02. Two.flac", "1-03. Three.flac", "2-01. One.flac", "2-02. Two.flac",
        "2-03. Three.flac"], names + [result.stdout[-400:]])
    check("and are its audio", tracks_are(folder, discs[0] + discs[1]))
    check("with the right disc number", FLAC(folder / names[3]).get("discnumber") == ["2"]
          if len(names) > 3 else False)
    undo = runner.run("undo")
    check("undo puts both images back", undo.returncode == 0 and "2 albums put back" in undo.stdout
          and sorted(p.name for p in folder.iterdir()) == ["CD1.cue", "CD1.wav", "CD2.cue", "CD2.wav", REPORT],
          undo.stdout[-500:])
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    check("one heal report for the folder, with each disc's cut and undo", report.count("\n== Cut, ") == 2
          and report.count("\n== Undone, ") == 2 and "    1-01. One.flac" in report and "    CD2.wav" in report,
          report[-800:])


def test_whole_kit(work):
    print("Cut at the most flac does, then the whole kit: checked, measured, tagged, tidied and graphed")
    runner = Draudio(work, "kit")
    folder = work / "kit"
    songs = small_album(folder, tracks=4, seconds=3.0, seed=41)
    dry = runner.run("cue-medic", "--dry-run", folder)
    check("a dry run says the kit comes after", dry.returncode == 0
          and "Then each album cut gets the whole kit" in dry.stdout, dry.stdout[-400:])
    result = runner.run("cue-medic", "--graphs", folder)
    out = result.stdout
    check("cut, then scanned", result.returncode == 0 and "Now the whole kit for the 1 album cut" in out
          and "Changed 4 files" in out, out[-900:] + result.stderr[-300:])
    check("still the audio, bit for bit", tracks_are(folder, songs))
    tagged = [FLAC(path) for path in flacs(folder)]
    check("every track has its ReplayGain", all("replaygain_track_gain" in tags and "replaygain_album_gain" in tags
                                                for tags in tagged), [sorted(t.keys()) for t in tagged][:1])
    check("and its graph", len(list(folder.glob("*-spectrograph.png"))) == 4, listing(folder))
    check("each run has its record", len(runner.runs()) == 2, runner.runs())
    first = runner.run("undo")
    check("the first undo takes the tags back", first.returncode == 0
          and not any("replaygain_track_gain" in FLAC(path) for path in flacs(folder)), first.stdout[-400:])
    second = runner.run("undo")
    check("and the second the cut", second.returncode == 0 and (folder / "image.wav").exists()
          and not flacs(folder), second.stdout[-400:])


def test_whole_release(work):
    print("The whole kit takes in every disc of a release, whichever folder each is in (SPEC §4)")
    runner = Draudio(work, "release", "[cue_medic]\ncompression_level = 0\n")
    first = [noise(2, 900 + n) for n in range(3)]
    second = [noise(seconds, 950 + n) for n, seconds in enumerate((3, 2.4))]

    def tag(folder, disc, release="5d3a4f0e-1c2b-4a5d-9e8f-000000000001", total="2"):
        for n, path in enumerate(flacs(folder), 1):
            tags = FLAC(path)
            tags.update({"ALBUM": "Release", "ARTIST": "Somebody", "MUSICBRAINZ_ALBUMID": release,
                         "DISCNUMBER": str(disc), "TOTALDISCS": total, "TRACKNUMBER": str(n)})
            tags.save()

    def whole(folder, songs, disc, **tags):
        folder.mkdir(parents=True)
        for n, song in enumerate(songs, 1):
            encode(song, folder / f"{disc:02}-{n:02}. Song {n}.flac")
        tag(folder, disc, **tags)

    def bad_split(folder, songs, disc):
        cut_at_gaps(folder, songs, name=lambda n: f"{disc:02}-{n:02}. Song {n}.flac")
        tag(folder, disc)
        (folder / f"CD{disc}.log").write_bytes(eac_image_log([len(t) // SECTOR for t in songs], crc(b"".join(songs))))

    def album_gains(*folders):
        return [FLAC(path).get("replaygain_album_gain") for folder in folders for path in flacs(folder)]

    # Picard's layout: a folder for each disc. Beside them, a second copy of disc 2, which §4 keeps
    # apart, and another release, which nothing reads past its first file.
    release = work / "release" / "Release"
    disc_one, disc_two = release / "DISC 01", release / "DISC 02"
    whole(disc_one, first, 1)
    bad_split(disc_two, second, 2)
    copy = release / "DISC 02 (a second copy)"
    whole(copy, second, 2)
    other = release / "Something Else"
    whole(other, first, 1, release="5d3a4f0e-1c2b-4a5d-9e8f-000000000002")
    beside = stamps(copy) | stamps(other)
    dry = runner.run("cue-medic", "--dry-run", disc_two)
    check("a dry run says the rest of the release is scanned with the disc cut", dry.returncode == 0
          and f"Each would be scanned with the rest of its release, since album gain covers every disc: 3 more "
              f"files, in\n    {disc_one}\n" in dry.stdout and str(copy) not in dry.stdout
          and str(other) not in dry.stdout, dry.stdout[-700:])
    result = runner.run("cue-medic", disc_two)
    check("cut, then scanned with the disc in the folder beside it", result.returncode == 0
          and "Cut into 2 tracks" in result.stdout
          and f"Each is scanned with the rest of its release, since album gain covers every disc: 3 more files, "
              f"in\n    {disc_one}\n" in result.stdout and "Changed 5 files" in result.stdout,
          result.stdout[-900:] + result.stderr[-300:])
    gains = album_gains(disc_one, disc_two)
    check("both discs have one album gain", len(gains) == 5 and gains[0] is not None
          and all(gain == gains[0] for gain in gains), gains)
    again = Draudio(work, "release-again").run("scan", "--dry-run", disc_one, disc_two)
    check("the very one a scan of the whole release gives", again.returncode == 0
          and "Would change 0 files" in again.stdout, again.stdout[-500:])
    check("the second copy and the other release are left as they were", stamps(copy) | stamps(other) == beside)
    undo = runner.run("undo")
    check("undo takes the scan's tags back from both discs", undo.returncode == 0
          and album_gains(disc_one, disc_two) == [None] * 5, undo.stdout[-400:])

    # Disc 1 in the release's own folder, and disc 2 in one inside it.
    release = work / "release" / "Release 2"
    whole(release, first, 1)
    bad_split(release / "CD2", second, 2)
    result = runner.run("cue-medic", release / "CD2")
    gains = album_gains(release, release / "CD2")
    check("a disc in a folder inside its release's is scanned with the files around it", result.returncode == 0
          and f"3 more files, in\n    {release}\n" in result.stdout and len(gains) == 5 and gains[0] is not None
          and all(gain == gains[0] for gain in gains), result.stdout[-700:])

    # A disc whose tags say it's its release's only one: what's beside it isn't looked at, though a
    # disc 2 there would join it if it were.
    release = work / "release" / "Release 3"
    bad_split(release, second, 1)
    tag(release, 1, total="1")
    neighbour = work / "release" / "Release 3, disc 2"
    whole(neighbour, first, 2, total="1")
    before = stamps(neighbour)
    result = runner.run("cue-medic", release)
    check("a disc its tags call the only one is scanned alone", result.returncode == 0
          and "Changed 2 files" in result.stdout and "more file" not in result.stdout
          and stamps(neighbour) == before, result.stdout[-500:])

    # A release whose discs are apart, as a box set of albums can be: a disc cut is scanned alone,
    # and its album gain is its own.
    boxed = "5d3a4f0e-1c2b-4a5d-9e8f-000000000003"
    apart = Draudio(work, "release-apart",
                    f'discs_apart = ["{boxed.upper()}"]\n[cue_medic]\ncompression_level = 0\n')
    release = work / "release" / "Box"
    disc_one, disc_two = release / "DISC 01", release / "DISC 02"
    whole(disc_one, first, 1, release=boxed)
    cut_at_gaps(disc_two, second, name=lambda n: f"02-{n:02}. Song {n}.flac")
    tag(disc_two, 2, release=boxed)
    (disc_two / "CD2.log").write_bytes(eac_image_log([len(t) // SECTOR for t in second], crc(b"".join(second))))
    before = stamps(disc_one)
    dry = apart.run("cue-medic", "--dry-run", disc_two)
    check("discs apart: a dry run says nothing of the rest of the release", dry.returncode == 0
          and "rest of its release" not in dry.stdout and str(disc_one) not in dry.stdout, dry.stdout[-500:])
    result = apart.run("cue-medic", disc_two)
    check("discs apart: the disc cut is scanned alone", result.returncode == 0
          and "Cut into 2 tracks" in result.stdout and "Changed 2 files" in result.stdout
          and "more file" not in result.stdout and ", disc 2:" in result.stdout, result.stdout[-700:])
    check("discs apart: the other disc is left as it was", stamps(disc_one) == before)
    alone = Draudio(work, "release-apart-alone").run("scan", "--dry-run", "--verbose", disc_two)
    gains = album_gains(disc_two)
    check("discs apart: its album gain is the one a scan of it alone gives", alone.returncode == 0
          and "Would change 0 files" in alone.stdout and len(gains) == 2 and gains[0] is not None
          and gains[0] == gains[1], (gains, alone.stdout[-500:]))


def test_silent_tracks(work):
    print("Silent tracks: each one its own file, and one nobody kept made again, bit for bit")
    runner = Draudio(work, "silent", "[cue_medic]\ncompression_level = 0\n")
    folder = work / "silent"
    folder.mkdir()
    songs = {n: noise(2.0, 900 + n) for n in (1, 2, 6)}
    # Three silent tracks alike, as some albums have, and one at the end, after an Enhanced CD's data.
    silence = bytes(31 * SECTOR)
    audio = {n: songs.get(n, silence) for n in range(1, 8)}
    album_id = "11111111-2222-3333-4444-555555555555"

    def name(n):
        return f"{n:02}. {'[silence]' if n not in songs else f'Song {n}'}.flac"

    for n, samples in audio.items():
        title = "[silence]" if n not in songs else f"Song {n}"
        encode(samples, folder / name(n), extra=[
            "-T", "ALBUM=Quiet Places", "-T", "ALBUMARTIST=Somebody", "-T", f"ARTIST=Somebody feat. {n}",
            "-T", f"TITLE={title}", "-T", f"TRACKNUMBER={n}", "-T", f"MUSICBRAINZ_ALBUMID={album_id}",
            "-T", f"MUSICBRAINZ_RELEASETRACKID=track-{n}", "-T", f"ISRC=XX0000000{n:03}"])
    (folder / "rip.log").write_bytes(eac_track_log([(len(a) // SECTOR, crc(a)) for a in audio.values()]))

    every = runner.run("logs", "-v", folder)
    check("silent tracks alike each have a file of their own", every.returncode == 0
          and "7 tracks: all bit for bit as ripped" in every.stdout and "in no log" not in every.stdout
          and all(f"ripped: {name(n)}: track {n}" in every.stdout for n in (3, 4, 5, 7)), every.stdout[-900:])

    # The silent ones the user didn't want, and a song gone too.
    for n in (4, 7):
        (folder / name(n)).unlink()
    aside = work / "song-aside.flac"
    (folder / name(6)).rename(aside)
    gone = runner.run("logs", "-v", folder)
    check("a silent track with no file loses nothing, and says so",
          "2 silent with no file, which loses nothing, 1 missing" in gone.stdout
          and "silent: track 4 (04. Track04.wav in the log): 0.41 s of silence" in gone.stdout
          and "silent: track 7" in gone.stdout and "2 were silence, which no file keeps" in gone.stdout,
          gone.stdout[-900:])
    check("a song with no file is still missing", "missing: track 6" in gone.stdout, gone.stdout[-900:])
    before = stamps(folder)
    dry = runner.run("cue-medic", "--dry-run", "-v", folder)
    check("a dry run would make the silent two again, and writes nothing", dry.returncode == 0
          and "2 silent tracks its EAC V1.3 log has but no file kept. Would be made again, every one proved"
          in dry.stdout and "each is nothing but silence" in dry.stdout and stamps(folder) == before
          and "04. [silence].flac  0:00.31 of silence" in dry.stdout, dry.stdout[-900:])
    check("and nothing for the song", not any(folder.glob("06*")), listing(folder))
    aside.rename(folder / name(6))

    made = runner.run("cue-medic", folder)
    check("made again, then given the whole kit with their album", made.returncode == 0
          and "2 silent tracks were made again, every one proved" in made.stdout
          and "Changed 7 files" in made.stdout, made.stdout[-900:] + made.stderr[-300:])
    check("each is the silence its log has, bit for bit",
          all(pcm(folder / name(n)) == silence for n in (4, 7)), listing(folder))
    tags = FLAC(folder / name(7))
    check("tagged with its album's tags, its own number, and silence's title",
          tags.get("title") == ["[silence]"] and tags.get("tracknumber") == ["7"]
          and tags.get("album") == ["Quiet Places"] and tags.get("artist") == ["Somebody"]
          and tags.get("musicbrainz_albumid") == [album_id] and "musicbrainz_releasetrackid" not in tags
          and "isrc" not in tags, dict(tags))
    gains = {FLAC(path).get("replaygain_album_gain", ["none"])[0] for path in flacs(folder)}
    check("measured as one album with the rest", len(gains) == 1 and "none" not in gains, gains)
    after = runner.run("logs", folder)
    check("and the log has every track, bit for bit", after.returncode == 0
          and "7 tracks: all bit for bit as ripped" in after.stdout, after.stdout[-600:])
    checked = runner.run("check", folder)
    check("check takes them as silent on purpose", checked.returncode == 0
          and "4 silent, as their titles say" in checked.stdout, checked.stdout[-400:])
    again = runner.run("cue-medic", "-v", "--no-scan", folder)
    check("a second run has nothing to make", again.returncode == 0
          and "every silent track its logs have is here" in again.stdout, again.stdout[-600:])

    listed = runner.run("undo", "--list")
    check("the run is on record as silent tracks made again",
          "CUE Medic made silent tracks again in 1 album" in listed.stdout, listed.stdout[-600:])
    # The first record is the run that made them; the scan after it has its own.
    undo = runner.run("undo", runner.runs()[0])
    check("undo takes them out, into the trash", undo.returncode == 0 and "1 album put back" in undo.stdout
          and not any((folder / name(n)).exists() for n in (4, 7))
          and len(listing(runner.trash() / "files")) == 2, undo.stdout[-600:])
    redo = runner.run("undo", runner.runs()[-1])
    check("and undoing that, which takes nothing out, puts them back", redo.returncode == 0
          and all(pcm(folder / name(n)) == silence for n in (4, 7)) and "went \n" not in redo.stdout
          and not listing(runner.trash() / "files"), redo.stdout[-600:] + redo.stderr[-300:])
    check("the journal is empty after", not runner.journal(), runner.journal())


def judge(folder, songs, trash):
    """All old, or all new: never between. Says which, or what's wrong. A heal report may or may not be
    there, since a kill can land after a swap and before its report, but it's never half written."""
    names = sorted(p.name for p in folder.iterdir())
    stray = [n for n in names if n.startswith(".draudio-")]
    if stray:
        return f"copies left: {stray[:3]}"
    if REPORT in names:
        names.remove(REPORT)
        report = (folder / REPORT).read_text()
        if not (report.startswith("Dr. Audiofile heal report\n") and report.endswith(".jsonl\n")
                and report.count("\n== ") == report.count("To take this back: draudio undo ")):
            return f"a heal report half written: {report[-200:]!r}"
    files = sorted(p.name for p in (trash / "files").iterdir()) if (trash / "files").exists() else []
    infos = sorted(p.name for p in (trash / "info").iterdir()) if (trash / "info").exists() else []
    if [f + ".trashinfo" for f in files] != infos:
        return f"the trash's files and entries don't pair: {files} {infos}"
    if names == ["image.cue", "image.wav"] and not files:
        return "old"
    if names == [f"{n:02}. Song {n}.flac" for n in range(1, len(songs) + 1)] and files == ["image.cue", "image.wav"]:
        return "new" if tracks_are(folder, songs) else "new, but not the audio"
    return f"between: {names[:4]}... and the trash {files}"


def test_heal_report(work):
    print("The heal report: an entry for every change, newest last, and never taken for a rip log")
    runner = Draudio(work, "report", "[cue_medic]\ncompression_level = 0\n")
    folder = work / "report"
    songs = small_album(folder, tracks=3)
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a dry run writes no report", dry.returncode == 0 and not (folder / REPORT).exists(), dry.stdout[-300:])
    result = runner.run("cue-medic", "--no-scan", folder)
    report = folder / REPORT
    text = report.read_text() if report.exists() else ""
    first = runner.runs()[-1].name
    check("a cut makes one, with each track's CRC", result.returncode == 0 and text.count("\n== Cut, ") == 1
          and all(f"    {crc(song):08X}  " in text for song in songs) and "    image.wav\n" in text
          and "    image.cue\n" in text and f"To take this back: draudio undo {first}\n" in text, text[-900:])
    undo = runner.run("undo")
    text = report.read_text() if report.exists() else ""
    second = runner.runs()[-1].name
    check("undo adds an entry, and the report stays", undo.returncode == 0 and (folder / "image.wav").exists()
          and text.index("\n== Cut, ") < text.index("\n== Undone, ")
          and f" by run {first}, now taken back by draudio undo.\nThe files that run took out are back in their places, "
              "and the files that run put in are taken out.\n" in text
          and "Put back:\n    image.wav\n    image.cue\n" in text and "Taken out:\n    01. Song 1.flac\n" in text
          and f"heal report: {report}" in undo.stdout, text[-900:] + undo.stdout[-300:])
    again = runner.run("undo", second)
    text = report.read_text() if report.exists() else ""
    check("and undoing that adds another", again.returncode == 0 and tracks_are(folder, songs)
          and text.count("\n== Undone, ") == 2 and f"An undo of CUE Medic by run {second}, now taken back by draudio undo.\n" in text, text[-600:])
    logs = runner.run("logs", "--log", report, folder)
    check("named as a rip log, it's refused", logs.returncode != 0 and "heal report" in logs.stderr + logs.stdout,
          logs.stdout[-300:] + logs.stderr[-300:])

    folder = work / "report-taken"
    songs = small_album(folder, tracks=3)
    (folder / REPORT).write_text("my own notes\n")
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a file of someone else's at its name is left alone, the cut stands, and the run says so",
          result.returncode == 1 and tracks_are(folder, songs) and (folder / REPORT).read_text() == "my own notes\n"
          and "WARNING: no heal report was written" in result.stdout and "isn't a heal report" in result.stdout
          and "1 heal report couldn't be written" in result.stdout
          and not [p for p in folder.iterdir() if p.name.startswith(".draudio-")], result.stdout[-600:])


def test_scans_in_heal_report(work):
    print("A heal report tells all that was done in its folder: the scan after a heal, and its undo")
    runner = Draudio(work, "scanned", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(seconds, 1300 + n) for n, seconds in enumerate((2, 2.6, 3.2))]
    folder = work / "scanned"
    cut_at_gaps(folder, songs)
    for path in flacs(folder):
        tags = FLAC(path)
        tags["ALBUM"] = "Album"
        tags.save()
    (folder / "Album.log").write_bytes(eac_image_log([len(s) // SECTOR for s in songs], crc(b"".join(songs))))
    result = runner.run("cue-medic", folder)
    records = [path.name for path in runner.runs()]
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    gain = FLAC(flacs(folder)[0]).get("replaygain_album_gain", ["?"])[0]
    track = FLAC(flacs(folder)[0]).get("replaygain_track_gain", ["?"])[0]
    check("the scan after a heal adds an entry after the heal's", result.returncode == 0 and len(records) == 2
          and report.index("\n== Healed, ") < report.find("\n== Scanned, ")
          and "\n3 files here written by a scan: their ReplayGain, and anything cleaned or tidied.\n"
              f"Album gain {gain}, measured over all 3 files of the album.\n" in report, report[-1500:])
    check("with each file's changes, and the record that takes them back",
          f"\n    01. Song 1.flac\n        replaygain_album_gain  (none) -> {gain}\n" in report
          and f"\n        replaygain_track_gain  (none) -> {track}\n" in report
          and f"Run record: {records[-1]}\n" in report
          and report.endswith(f"\nTo take this back: draudio undo {records[-1]}\n"), report[-1500:])
    check("and the scan says so", f"heal report: {folder / REPORT}" in result.stdout.split("Now the whole kit")[-1],
          result.stdout[-700:])
    undo = runner.run("undo")
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    check("undoing the scan adds an entry too", undo.returncode == 0
          and f"\n3 files here put back as they were before run {records[-1]}, by draudio undo.\n" in report
          and f"\n        replaygain_album_gain  {gain} -> (none)\n" in report
          and f"heal report: {folder / REPORT}" in undo.stdout, report[-900:] + undo.stdout[-400:])

    plain = work / "scanned-plain"
    small = [noise(2, 1350 + n) for n in range(2)]
    plain.mkdir()
    for n, song in enumerate(small, 1):
        encode(song, plain / f"{n:02}. Song {n}.flac")
    scanned = runner.run("scan", plain)
    check("a scan where CUE Medic did nothing begins no report", scanned.returncode == 0
          and not (plain / REPORT).exists() and "heal report" not in scanned.stdout, scanned.stdout[-400:])


def test_kills(work, rounds):
    print(f"Killed {rounds} times, half of them the moment a swap starts")
    rng = random.Random(1105)
    empty = work / "kills-empty"
    empty.mkdir()
    landed = {"swap": 0, "anywhere": 0}
    bad = []
    for round_ in range(rounds):
        runner = Draudio(work, f"kill-{round_}", "[cue_medic]\ncompression_level = 0\n")
        folder = work / f"kill-{round_}"
        songs = small_album(folder, tracks=60, seconds=0.4, seed=round_)
        journal = runner.home / "state/draudio/journal"
        medic = runner.start("cue-medic", "--no-scan", folder)
        if round_ % 2:
            time.sleep(rng.uniform(0.05, 1.5))
        else:
            end = time.monotonic() + 30
            while time.monotonic() < end and medic.poll() is None:
                if journal.exists() and any(name.endswith(".swap") for name in os.listdir(journal)):
                    landed["swap"] += 1
                    break
        medic.send_signal(signal.SIGKILL)
        medic.wait()
        landed["anywhere"] += round_ % 2
        recovered = runner.run("cue-medic", "--no-scan", empty)
        state = judge(folder, songs, runner.trash())
        put = recovered.stdout.count("Restored after a crash")
        removed = recovered.stdout.count("Removed a copy a crash left half made")
        print(f"    round {round_}: {state}; recovery put back {put} swaps and removed {removed} copies", flush=True)
        if state not in ("old", "new") or recovered.returncode != 0 or runner.journal():
            bad.append((round_, state, runner.journal(), recovered.stdout[-200:]))
            continue
        finish = runner.run("cue-medic", "--no-scan", folder)
        if judge(folder, songs, runner.trash()) != "new" or finish.returncode != 0:
            bad.append((round_, "not finished", finish.stdout[-300:]))
        shutil.rmtree(folder)
    check(f"every kill left each album all old or all new, and a second run finished it", not bad, bad)
    check("some kills landed as a swap started", landed["swap"] > 0, landed)


def test_names(work):
    print("Any name: escapes, newlines and bytes that aren't text, in the folder and the sheet")
    runner = Draudio(work, "names", "[cue_medic]\ncompression_level = 0\n")
    folder = work / os.fsdecode(b"\x1b[31mred\nline \xff\xfe \xe6\x97\xa5")
    folder.mkdir()
    songs = [noise(1, n) for n in range(4)]
    sectors = [len(s) // SECTOR for s in songs]
    wav(b"".join(songs), folder / os.fsdecode(b"im\xffage.wav"))
    titles = ["AC/DC", "\x1b]0;title\x07 bell", "é" * 200, "   "]
    starts = [sum(sectors[:n]) for n in range(4)]
    # The sheet names the image as it was ripped; its own name isn't text.
    (folder / "image.cue").write_text(sheet("image.wav", starts, titles), encoding="utf-8")
    result = runner.run("cue-medic", "--no-scan", "-v", folder)
    names = sorted(p.name for p in flacs(folder))
    check("cut", result.returncode == 0 and tracks_are(folder, songs), result.stdout[-500:] + result.stderr[-300:])
    check("named safely", len(names) == 4 and names[0] == "01. AC∕DC.flac" and names[3] == "04. Track 04.flac"
          and all(len(os.fsencode(n)) <= 255 for n in names) and not any("\x1b" in n for n in names), names)
    check("the title keeps its slash", FLAC(folder / names[0]).get("title") == ["AC/DC"])
    check("no escape reaches the terminal", "\x1b" not in result.stdout and "\x07" not in result.stdout)
    report = (folder / REPORT).read_bytes() if (folder / REPORT).exists() else b""
    check("or the heal report, where every name is spelled out", report.startswith(b"Dr. Audiofile heal report\n")
          and not any(byte in report for byte in (b"\x1b", b"\x07", b"\xff", "\ufffd".encode()))
          and b"01. AC\xe2\x88\x95DC.flac" in report and b"im\\xFFage.wav" in report, report[-600:])


def test_review_fixes(work):
    print("What a review found: cuts at the gaps, WAV splits, two sheets, sheets of several "
          "files, and links")
    runner = Draudio(work, "review", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(2, 300 + n) for n in range(3)]
    image = b"".join(songs)
    sectors = [len(song) // SECTOR for song in songs]
    gap = 30 * SECTOR
    # Each gap at the start of the track after it, where the log has it end the track before.
    edges = [0, len(songs[0]) - gap, len(songs[0]) + len(songs[1]) - gap, len(image)]
    pieces = [image[begin:end] for begin, end in zip(edges, edges[1:])]

    folder = work / "cut at the gaps"
    folder.mkdir()
    for n, piece in enumerate(pieces, 1):
        encode(piece, folder / f"{n:02}. Song {n}.flac")
    (folder / "Gaps.log").write_bytes(eac_image_log(sectors, crc(image)))
    logs = runner.run("logs", "-v", folder)
    check("draudio logs doesn't call tracks cut at the gaps bit for bit", "all bit for bit" not in logs.stdout
          and "aren't cut where the log's are" in logs.stdout, logs.stdout[-800:])
    # Though the log has no checksum for any track, the join and its TOC prove the cuts wrong.
    check("and fails, with no checksum in the log for any track", logs.returncode == 1
          and "1 image whose every sample is here, but whose tracks aren't cut where their log's are" in logs.stdout,
          logs.stdout[-800:])
    result = runner.run("cue-medic", "--no-scan", "-v", folder)
    check("and CUE Medic cuts them again where the log's tracks are", result.returncode == 0
          and "Cut into 3 tracks" in result.stdout and tracks_are(folder, songs), result.stdout[-800:])
    logs = runner.run("logs", folder)
    check("which draudio logs then proves", logs.returncode == 0 and "all bit for bit as ripped" in logs.stdout,
          logs.stdout[-400:])

    folder = work / "a WAV split"
    folder.mkdir()
    for n, piece in enumerate(pieces, 1):
        wav(piece, folder / f"{n:02}. Song {n}.wav")
    (folder / "Gaps.log").write_bytes(eac_image_log(sectors, crc(image)))
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a split of WAVs heals into FLACs named as FLACs", result.returncode == 0
          and listing(folder) == ["01. Song 1.flac", "02. Song 2.flac", "03. Song 3.flac", "Gaps.log", REPORT]
          and tracks_are(folder, songs), listing(folder) + [result.stdout[-600:]])
    undo = runner.run("undo")
    check("and undo brings the WAVs back", undo.returncode == 0
          and listing(folder) == ["01. Song 1.wav", "02. Song 2.wav", "03. Song 3.wav", "Gaps.log", REPORT],
          listing(folder) + [undo.stdout[-600:]])

    folder = work / "two sheets"
    folder.mkdir()
    wav(image, folder / "Album.wav")
    starts = [sum(sectors[:n]) for n in range(3)]
    for name in ("Album.cue", "Album (CUETools).cue"):
        (folder / name).write_text(sheet("Album.wav", starts, ["One", "Two", "Three"]))
    result = runner.run("cue-medic", "--no-scan", folder)
    names = [p.name for p in flacs(folder)]
    check("two sheets of one image cut it once, as one disc", result.returncode == 0
          and names == ["01. One.flac", "02. Two.flac", "03. Three.flac"] and tracks_are(folder, songs)
          and "cut by another CUE sheet here, Album (CUETools).cue" in result.stdout
          and all("discnumber" not in FLAC(folder / name) for name in names), names + [result.stdout[-600:]])

    folder = work / "a sheet of several files"
    folder.mkdir()
    lines = ['PERFORMER "Various"', 'TITLE "Several"']
    for n, piece in enumerate(pieces, 1):
        path = folder / f"{n:02}. Song {n}.flac"
        encode(piece, path)
        tags = FLAC(path)
        tags["TITLE"], tags["ARTIST"], tags["MUSICBRAINZ_TRACKID"] = f"Song {n}", f"Artist {n}", f"id-{n}"
        tags["ALBUM"] = "Several"
        tags.save()
        lines += [f'FILE "{path.name}" WAVE', f"  TRACK {n:02} AUDIO"]
        lines += ["    INDEX 01 00:00:00"] if n == 1 else ["    INDEX 00 00:00:00", "    INDEX 01 00:00:30"]
    (folder / "Several.cue").write_text("\r\n".join(lines) + "\r\n")
    result = runner.run("cue-medic", "--no-scan", folder)
    names = [p.name for p in flacs(folder)]
    own = [(FLAC(folder / name).get("title"), FLAC(folder / name).get("artist"),
            FLAC(folder / name).get("musicbrainz_trackid")) for name in names]
    check("a sheet of several files: each track keeps its own file's tags and name", result.returncode == 0
          and names == ["01. Song 1.flac", "02. Song 2.flac", "03. Song 3.flac"] and tracks_are(folder, songs)
          and own == [([f"Song {n}"], [f"Artist {n}"], [f"id-{n}"]) for n in (1, 2, 3)],
          [names, own, result.stdout[-600:]])

    for mode in ("keep", "split"):
        folder = work / f"linked, {mode}"
        small_album(folder, tracks=3)
        outside = work / f"linked elsewhere, {mode}.wav"
        os.link(folder / "image.wav", outside)
        linked = Draudio(work, f"review-{mode}", f'hard_links = "{mode}"\n[cue_medic]\ncompression_level = 0\n')
        before = stamps(folder)
        result = linked.run("cue-medic", "--no-scan", folder)
        if mode == "keep":
            check("an image with another name is left alone under keep", result.returncode == 0
                  and "image.wav has other name" in result.stdout and stamps(folder) == before,
                  result.stdout[-400:])
        else:
            check("and cut under split, its other name keeping the image", result.returncode == 0
                  and "Cut into 3 tracks" in result.stdout and outside.stat().st_nlink == 2,
                  result.stdout[-400:])


def cut_at_gaps(folder, songs, gap=30 * SECTOR, name=lambda n: f"{n:02}. Song {n}.flac"):
    """Tracks that join into the image but each have their gap at the start of the next, written to
    `folder`. Returns what each file holds."""
    folder.mkdir(parents=True, exist_ok=True)
    image = b"".join(songs)
    edges = [0] + [sum(map(len, songs[:n])) - gap for n in range(1, len(songs))] + [len(image)]
    pieces = [image[begin:end] for begin, end in zip(edges, edges[1:])]
    for n, piece in enumerate(pieces, 1):
        encode(piece, folder / name(n))
    return pieces


def xld_image_log(tracks):
    """An XLD log of a disc ripped as one image, laid out as a real one is: the
    image's CRC under All Tracks, beside the file it was ripped to, and each track's CRC."""
    lines = ["X Lossless Decoder version 20210101 (153.1)", "", "XLD extraction logfile from 2021-06-15 13:12:34 +0300",
             "", "Somebody / Something", "", "TOC of the extracted CD",
             "     Track |   Start  |  Length  | Start sector | End sector ",
             "    ---------------------------------------------------------"]
    start = 0
    for number, track in enumerate(tracks, 1):
        sectors = len(track) // SECTOR
        lines.append(f"        {number}  | 00:00:00 | 00:00:00 |   {start:8}   |   {start + sectors - 1:8}   ")
        start += sectors
    lines += ["", "All Tracks", "    Filename : /Users/me/Desktop/Something.flac",
              f"    CRC32 hash               : {crc(b''.join(tracks)):08X}", "    Statistics", ""]
    for number, track in enumerate(tracks, 1):
        lines += [f"Track {number:02}", f"    CRC32 hash               : {crc(track):08X}", "    Statistics", ""]
    lines += ["No errors occurred", "", "End of status report"]
    return ("\n".join(lines) + "\n").encode()


def decode_to(paths, wanted):
    """True if each file decodes to exactly what `wanted` has for it, in turn."""
    got = [pcm(path) for path in paths]
    return len(got) == len(wanted) and all(a == b for a, b in zip(got, wanted))


def test_per_track_logs(work):
    print("Bad splits proved by more than one CRC: an XLD image rip's, and several discs' in one folder")
    runner = Draudio(work, "per-track", "[cue_medic]\ncompression_level = 0\n")
    root = work / "per-track"
    songs = [noise(2, 700 + n) for n in range(3)]
    # Of other lengths than the first disc's, as real discs' tracks are, so no log is taken for
    # a re-rip of the other disc.
    second = [noise(seconds, 800 + n) for n, seconds in enumerate((3, 2.4))]

    album = root / "XLD"
    cut_at_gaps(album, songs)
    (album / "Something.log").write_bytes(xld_image_log(songs))
    before = runner.run("logs", album)
    check("an XLD log that names its image under All Tracks is an image's", before.returncode == 1
          and "XLD 20210101, an image of 3 tracks" in before.stdout, before.stdout[-500:])
    healed = runner.run("cue-medic", "--no-scan", album)
    check("and its bad split is healed, each track proved by its own CRC too", healed.returncode == 0
          and "Cut into 3 tracks" in healed.stdout and "every track is the rip XLD 20210101 has: 3 bit for bit"
          in healed.stdout and tracks_are(album, songs), healed.stdout[-600:])

    def two_discs(name, disc_name, tags=False):
        folder = root / name
        pieces = cut_at_gaps(folder, songs, name=lambda n: disc_name(1, n))
        pieces += cut_at_gaps(folder, second, name=lambda n: disc_name(2, n))
        if tags:
            for path in flacs(folder):
                tags_of = FLAC(path)
                tags_of["DISCNUMBER"] = "1/2" if path.name in [disc_name(1, n) for n in (1, 2, 3)] else "2/2"
                tags_of.save()
        (folder / "CD1.log").write_bytes(eac_image_log([len(t) // SECTOR for t in songs], crc(b"".join(songs))))
        (folder / "CD2.log").write_bytes(eac_image_log([len(t) // SECTOR for t in second], crc(b"".join(second))))
        return folder, pieces

    album, pieces = two_discs("Two discs", lambda disc, n: f"{disc:02}-{n:02}. Song {n}.flac")
    healed = runner.run("cue-medic", "--no-scan", album)
    disc_one = [album / f"01-{n:02}. Song {n}.flac" for n in (1, 2, 3)]
    disc_two = [album / f"02-{n:02}. Song {n}.flac" for n in (1, 2)]
    check("two discs' tracks in one folder, with an image log each, are healed a disc at a time",
          healed.returncode == 0 and "disc 1: 3 tracks cut wrongly" in healed.stdout
          and "disc 2: 2 tracks cut wrongly" in healed.stdout and "2 albums cut, into 5 tracks" in healed.stdout
          and decode_to(disc_one, songs) and decode_to(disc_two, second), healed.stdout[-900:])
    logs_run = runner.run("logs", album)
    check("and draudio logs proves both discs, though their logs have nothing but the image's CRC",
          logs_run.returncode == 0 and logs_run.stdout.count("all bit for bit as ripped") == 2, logs_run.stdout[-600:])
    undo = runner.run("undo")
    check("undo puts both discs' old tracks back", undo.returncode == 0
          and decode_to(disc_one + disc_two, pieces), undo.stdout[-400:])

    album, _ = two_discs("Two discs, by their tags", lambda disc, n: f"Song {disc}{n}.flac", tags=True)
    healed = runner.run("cue-medic", "--no-scan", album)
    check("with no disc in their names, their DISCNUMBER tags tell the discs apart", healed.returncode == 0
          and "2 albums cut, into 5 tracks" in healed.stdout
          and decode_to([album / f"Song 1{n}.flac" for n in (1, 2, 3)], songs)
          and decode_to([album / f"Song 2{n}.flac" for n in (1, 2)], second), healed.stdout[-600:])

    album, _ = two_discs("Two discs, untold", lambda disc, n: f"{(disc - 1) * 3 + n:02}. Song.flac")
    before = stamps(album)
    left = runner.run("cue-medic", "--no-scan", album)
    check("with nothing to tell the discs apart, nothing is guessed", left.returncode == 0
          and "left alone: it has image logs of more than one disc" in left.stdout and stamps(album) == before,
          left.stdout[-400:])


def test_logs_beside(work):
    print("Every disc's log in the first disc's folder, as Picard leaves them: each disc proved by its own")
    runner = Draudio(work, "beside", "[cue_medic]\ncompression_level = 0\n")
    # Of lengths no two tracks share, so pairing by length can't put a file with the wrong track.
    first = [noise(seconds, 1100 + n) for n, seconds in enumerate((2, 2.6, 3.2))]
    second = [noise(seconds, 1150 + n) for n, seconds in enumerate((3, 2.4))]
    release_id = "5d3a4f0e-1c2b-4a5d-9e8f-000000000010"

    def disc(folder, songs, number, release=release_id, disc_tag=True):
        pieces = cut_at_gaps(folder, songs, name=lambda n: f"{n:02}. Song {number}{n}.flac")
        for n, path in enumerate(flacs(folder), 1):
            tags = FLAC(path)
            tags.update({"ALBUM": "Release", "MUSICBRAINZ_ALBUMID": release, "TOTALDISCS": "2",
                         "TRACKNUMBER": str(n)})
            if disc_tag:
                tags["DISCNUMBER"] = str(number)
            tags.save()
        return pieces

    def logs_of_both(folder):
        (folder / "CD1.log").write_bytes(eac_image_log([len(t) // SECTOR for t in first], crc(b"".join(first))))
        (folder / "CD2.log").write_bytes(eac_image_log([len(t) // SECTOR for t in second], crc(b"".join(second))))

    def picard(name):
        release = work / "beside" / name
        disc(release / "DISC 01", first, 1)
        disc(release / "DISC 02", second, 2)
        logs_of_both(release / "DISC 01")
        return release, release / "DISC 01", release / "DISC 02"

    release, disc_one, disc_two = picard("Release")
    # Beside DISC 02 too: another release's disc 2, a disc 2 with no disc number, and one with a
    # CUE sheet, none of which the logs are taken to cover.
    others = [release / "Another release", release / "No disc number", release / "A sheet"]
    disc(others[0], second, 2, release="5d3a4f0e-1c2b-4a5d-9e8f-000000000011")
    disc(others[1], second, 2, disc_tag=False)
    disc(others[2], second, 2)
    (others[2] / "Release.cue").write_text(sheet("Release.wav", [0, 225], ["Song 21", "Song 22"]))
    before = runner.run("logs", release)
    check("draudio logs finds disc 2's tracks in their own folder, beside disc 1's, and nothing else",
          before.returncode == 1 and "1 folder with rip logs, and 5 files in them to compare" in before.stdout
          and "CD1.log: EAC V1.0 beta 3, an image of 3 tracks: 3 can't be proved" in before.stdout
          and "CD2.log: EAC V1.0 beta 3, an image of 2 tracks: 2 can't be proved" in before.stdout
          and before.stdout.count("image: every sample of the disc is here, but its tracks aren't cut") == 2
          and "2 images whose every sample is here" in before.stdout and "missing" not in before.stdout and "in no log" not in before.stdout, before.stdout[-1500:])
    stamped = {other: stamps(other) for other in others}
    healed = runner.run("cue-medic", release)
    out = healed.stdout
    check("one run heals both discs, each in its own folder, by its own log", healed.returncode == 0
          and f"{disc_one}: disc 1: 3 tracks cut wrongly" in out and f"{disc_two}: disc 2: 2 tracks cut wrongly" in out
          and decode_to(flacs(disc_one), first) and decode_to(flacs(disc_two), second), out[-1500:])
    report = (disc_two / REPORT).read_text() if (disc_two / REPORT).exists() else ""
    check("disc 2's heal report is beside its tracks, and says where its logs are",
          f"Rip logs its tracks were compared with:\n    {disc_one / 'CD1.log'}\n    {disc_one / 'CD2.log'}\n"
          in report and (disc_one / REPORT).exists(), report[:900])
    gains = [FLAC(path).get("replaygain_album_gain") for path in flacs(disc_one) + flacs(disc_two)]
    check("and the scan after gives the release one album gain", len(gains) == 5 and gains[0] is not None
          and all(gain == gains[0] for gain in gains), gains)
    check("the folders beside it are left as they were", {other: stamps(other) for other in others} == stamped)
    after = runner.run("logs", release)
    check("draudio logs proves both discs after", after.returncode == 0
          and after.stdout.count("all bit for bit as ripped") == 2, after.stdout[-800:])

    _, disc_one, disc_two = picard("Release, its first disc named")
    healed = runner.run("cue-medic", "--no-scan", disc_one)
    check("the first disc's folder named alone is healed by whichever of its logs is its own",
          healed.returncode == 0 and "disc 1: 3 tracks cut wrongly, healed by the EAC V1.0 beta 3 log" in healed.stdout
          and decode_to(flacs(disc_one), first), healed.stdout[-800:])


def test_sheet_off_the_toc(work):
    print("An image whose CUE sheet cuts away from its log's TOC, and a log with no CRC for any track: never "
          "proved, as it isn't with one")
    runner = Draudio(work, "off the toc", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(2, 1200 + n) for n in range(3)]
    image = b"".join(songs)
    sectors = [len(song) // SECTOR for song in songs]
    # Track 2 starts ten sectors before the log's TOC has it: the join is the image either way.
    starts = [0, sectors[0] - 10, sectors[0] + sectors[1]]
    folder = work / "off the toc"
    folder.mkdir()
    wav(image, folder / "Image.wav")
    (folder / "Image.cue").write_text(sheet("Image.wav", starts, ["One", "Two", "Three"]))
    (folder / "Image.log").write_bytes(eac_image_log(sectors, crc(image)))
    before = stamps(folder)
    for run, args in (("a dry run", ["--dry-run"]), ("a real run", [])):
        result = runner.run("cue-medic", "--no-scan", *args, folder)
        check(f"{run} fails it: its tracks join into the image, but aren't the log's",
              result.returncode == 1
              and "failed: track 1 isn't cut where its log's table of contents puts it" in result.stdout
              and "into 0 tracks, every one proved, 1 failed" in result.stdout
              and "only as part of the image" not in result.stdout, result.stdout[-600:])
    check("and leaves it as it was, with nothing in the trash", stamps(folder) == before
          and not runner.trash().exists() and not (folder / REPORT).exists())

    # With no log to say otherwise, the sheet is what there is, and it's cut as it says.
    (folder / "Image.log").unlink()
    result = runner.run("cue-medic", "--no-scan", folder)
    check("with no log, the sheet is cut as it says", result.returncode == 0 and "Cut into 3 tracks" in result.stdout
          and "only its CRC proves the tracks" in result.stdout
          and tracks_are(folder, [image[a * SECTOR:b * SECTOR] for a, b in zip(starts, starts[1:] + [sum(sectors)])]),
          result.stdout[-600:])


def test_uncut_without_sheet(work):
    print("An image never cut, beside its log with no CUE sheet: said to be what it is, not a file too few")
    runner = Draudio(work, "uncut", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(2, 1400 + n) for n in range(3)]
    image = b"".join(songs)
    sectors = [len(song) // SECTOR for song in songs]
    spoilt = bytearray(image)
    spoilt[5000] ^= 1
    for name, audio in (("uncut", image), ("uncut, not the rip", bytes(spoilt))):
        folder = work / name
        folder.mkdir()
        wav(audio, folder / "Image.wav")
        (folder / "Image.log").write_bytes(eac_image_log(sectors, crc(image)))
    before = stamps(work / "uncut") | stamps(work / "uncut, not the rip")
    result = runner.run("cue-medic", "--no-scan", "-v", work / "uncut")
    check("the rip needs nothing, and says why", result.returncode == 0
          and "Image.wav is the whole disc in one file, never cut, bit for bit as ripped by its log, and it has no "
          "CUE sheet to cut it by" in result.stdout and "1 needed nothing" in result.stdout
          and "files for the log's" not in result.stdout, result.stdout[-600:])
    result = runner.run("cue-medic", "--no-scan", work / "uncut, not the rip")
    check("one that isn't the rip is left alone, and says why", result.returncode == 0
          and "left alone: Image.wav is the whole disc in one file, never cut, but not the rip its log has, and it "
          "has no CUE sheet to cut it by" in result.stdout, result.stdout[-600:])
    check("and both are as they were", stamps(work / "uncut") | stamps(work / "uncut, not the rip") == before
          and not runner.trash().exists())


def test_named_logs(work):
    print("Logs named by hand with --log: only they prove anything, and only the audio named is treated")
    runner = Draudio(work, "named", "[cue_medic]\ncompression_level = 0\n")
    songs = [noise(2, 500 + n) for n in range(3)]
    image = b"".join(songs)
    sectors = [len(song) // SECTOR for song in songs]
    root = work / "named"
    logs = root / "Logs"
    logs.mkdir(parents=True)
    right, wrong = logs / "Album.log", logs / "Another pressing.log"
    right.write_bytes(eac_image_log(sectors, crc(image)))
    wrong.write_bytes(eac_image_log(sectors, crc(image) ^ 1))

    # A log kept apart from its audio, as after the audio was moved.
    album = root / "Album"
    pieces = cut_at_gaps(album, songs)
    before = stamps(album)
    found = runner.run("cue-medic", "--no-scan", "--dry-run", album)
    check("with its log elsewhere, a search finds nothing to heal", found.returncode == 0
          and "No disc images with CUE sheets" in found.stdout and stamps(album) == before, found.stdout[-400:])
    logs_run = runner.run("logs", "--log", right, album)
    check("draudio logs --log reads the log named, and finds the tracks cut wrongly", logs_run.returncode == 1
          and f"Proving by the log named: {right}" in logs_run.stdout and "3 files named to compare" in logs_run.stdout
          and "aren't cut where the log's are" in logs_run.stdout, logs_run.stdout[-600:])
    healed = runner.run("cue-medic", "--no-scan", "--log", right, album)
    check("cue-medic --log heals it by the log named", healed.returncode == 0 and "Cut into 3 tracks" in healed.stdout
          and tracks_are(album, songs), healed.stdout[-600:])
    logs_run = runner.run("logs", "--log", right, album)
    check("which draudio logs --log then proves", logs_run.returncode == 0
          and "all bit for bit as ripped" in logs_run.stdout, logs_run.stdout[-400:])
    undo = runner.run("undo")
    check("and undo puts the old tracks back", undo.returncode == 0 and tracks_are(album, pieces), undo.stdout[-400:])

    # A log beside the audio that's wrong, and the right one named.
    album = root / "Wrong beside"
    cut_at_gaps(album, songs)
    (album / "Beside.log").write_bytes(eac_image_log(sectors, crc(image) ^ 1))
    healed = runner.run("cue-medic", "--no-scan", "--log", right, album)
    check("a log beside the audio isn't used when another is named, and says so", healed.returncode == 0
          and f"Not used, since logs were named: {album / 'Beside.log'}" in healed.stdout
          and "Cut into 3 tracks" in healed.stdout and tracks_are(album, songs), healed.stdout[-600:])

    # The right log beside the audio, and a wrong one named: the one named decides.
    album = root / "Right beside"
    cut_at_gaps(album, songs)
    (album / "Beside.log").write_bytes(eac_image_log(sectors, crc(image)))
    before = stamps(album)
    left = runner.run("cue-medic", "--no-scan", "--log", wrong, album)
    check("with a log named whose CRC no join gives, it's left alone, though the log beside would heal it",
          left.returncode == 0 and "left alone: joined up" in left.stdout and stamps(album) == before,
          left.stdout[-600:])

    # Two discs, each a bad split, with both image logs in the album's folder, which a search can't
    # tell apart. Naming one disc's log and folder heals that disc and nothing else.
    album = root / "Two discs"
    second = [noise(2, 600 + n) for n in range(2)]
    cut_at_gaps(album / "DISC 01", songs)
    second_pieces = cut_at_gaps(album / "DISC 02", second)
    (album / "Disc 1.log").write_bytes(eac_image_log(sectors, crc(image)))
    (album / "Disc 2.log").write_bytes(eac_image_log([len(s) // SECTOR for s in second], crc(b"".join(second))))
    before = stamps(album)
    found = runner.run("cue-medic", "--no-scan", "--dry-run", album)
    check("a search leaves two discs whose image logs share a folder alone", found.returncode == 0
          and "left alone: it has image logs of more than one disc" in found.stdout and stamps(album) == before,
          found.stdout[-400:])
    before_second = stamps(album / "DISC 02")
    healed = runner.run("cue-medic", "--no-scan", "--log", album / "Disc 1.log", album / "DISC 01")
    check("naming disc 1's log and folder heals disc 1", healed.returncode == 0 and "Cut into 3 tracks" in healed.stdout
          and tracks_are(album / "DISC 01", songs)
          and f"Not used, since logs were named: {album / 'Disc 2.log'}" in healed.stdout, healed.stdout[-600:])
    check("and leaves disc 2 as it was", stamps(album / "DISC 02") == before_second
          and tracks_are(album / "DISC 02", second_pieces))

    # An image whose sheet is beside it, and its log elsewhere: cut, and proved by the log too.
    folder = root / "Image"
    folder.mkdir()
    wav(image, folder / "Album.wav")
    starts = [sum(sectors[:n]) for n in range(3)]
    (folder / "Album.cue").write_text(sheet("Album.wav", starts, ["One", "Two", "Three"]))
    cut = runner.run("cue-medic", "--no-scan", "--log", right, folder / "Album.wav")
    check("an image named as a file is cut by its sheet, and proved by the log named", cut.returncode == 0
          and "Cut into 3 tracks" in cut.stdout and "every track is the rip EAC V1.0 beta 3 has" in cut.stdout
          and tracks_are(folder, songs), cut.stdout[-600:])

    # A search, with the image's log in the folder above it: the image is cut, and the log's
    # folder isn't also taken for a bad split of the image's one file.
    album = root / "Image below its log"
    (album / "DISC 01").mkdir(parents=True)
    wav(image, album / "DISC 01/Album.wav")
    (album / "DISC 01/Album.cue").write_text(sheet("Album.wav", starts, ["One", "Two", "Three"]))
    (album / "Album.log").write_bytes(eac_image_log(sectors, crc(image)))
    cut = runner.run("cue-medic", "--no-scan", album)
    check("an image below its log is cut once, and nothing else is tried", cut.returncode == 0
          and "Cut into 3 tracks" in cut.stdout and "left alone" not in cut.stdout and "failed" not in cut.stdout
          and tracks_are(album / "DISC 01", songs), cut.stdout[-600:])

    # What can't be used is refused before anything is read.
    album = root / "Refused"
    cut_at_gaps(album / "DISC 01", songs)
    (album / "notes.txt").write_text("Ripped in 2004\n")
    before = stamps(album)
    for args, needle in [(["--log", album / "notes.txt", album / "DISC 01"], "isn't a rip log"),
                         (["--log", right, album], "has no audio of its own"),
                         (["--log", right, album / "notes.txt"], "isn't audio"),
                         (["--log", logs / "Nope.log", album / "DISC 01"], "no such file or folder")]:
        for command in (["logs"], ["cue-medic", "--no-scan"]):
            result = runner.run(*command, *args)
            check(f"{command[0]} refuses what it can't use: {needle}", result.returncode == 1
                  and needle in result.stderr and stamps(album) == before, result.stderr[-300:])


def damage(path, length=16384):
    """Zeros `length` bytes 3/5 of the way into a file, in its audio, as storage gone bad does."""
    data = bytearray(path.read_bytes())
    at = len(data) * 3 // 5
    data[at:at + length] = bytes(length)
    path.write_bytes(bytes(data))


def contents(folder):
    """Each file's name and the CRC of its bytes."""
    return {p.name: crc(p.read_bytes()) for p in sorted(folder.iterdir()) if p.is_file()}


def test_from_image(album, work):
    print("Tracks healed from the image they were cut from, with --from: a bad split with a track damaged since")
    runner = Draudio(work, "from", "[cue_medic]\ncompression_level = 0\n")
    root = work / "from-image"
    downloads = root / "Downloads"
    downloads.mkdir(parents=True)
    image = downloads / "Long Mix.flac"
    encode(album.image, image, "-5")
    (downloads / "Long Mix.cue").write_text(sheet("Long Mix.flac", album.starts, album.titles))
    log = root / "Long Mix.log"
    log.write_bytes(eac_image_log(album.sectors, crc(album.image)))
    folder = root / "Album"
    folder.mkdir()
    picture = bad_split(album, folder, shifted=(5, 12, 30))
    damaged = folder / album.paths[5].name
    damage(damaged)
    tested = subprocess.run(["flac", "-t", "-s", str(damaged)], capture_output=True)
    check("the damaged track doesn't decode whole", tested.returncode != 0)
    itself = runner.run("cue-medic", "--no-scan", "--dry-run", "--log", log, folder)
    check("so the split can't heal from itself", itself.returncode == 0 and "left alone" in itself.stdout
          and "doesn't decode whole" in itself.stdout, itself.stdout[-500:])
    before, image_before, old = stamps(folder), stamps(downloads), contents(folder)
    old_tags = {p.name: dict(FLAC(p)) for p in flacs(folder)}
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", "--log", log, "--from", image, folder)
    check("a dry run proves the heal from the image", dry.returncode == 0
          and f"{album.count} tracks healed from the image Long Mix.flac, by the EAC V1.0 beta 3 log" in dry.stdout
          and f"Would be cut into {album.count} tracks, every one proved" in dry.stdout
          and f"every track is the rip EAC V1.0 beta 3 has: {album.count} bit for bit" in dry.stdout, dry.stdout[-900:])
    check("and says which old track was damaged",
          f"the old {damaged.name} was found in the image by what's left of its audio, since it doesn't decode whole"
          in dry.stdout, dry.stdout[-700:])
    check("and writes nothing", stamps(folder) == before and stamps(downloads) == image_before
          and not runner.runs() and not runner.trash().exists())
    result = runner.run("cue-medic", "--no-scan", "--log", log, "--from", image, folder)
    check("healed", result.returncode == 0 and f"Cut into {album.count} tracks, proved and in place; the old audio "
          "went into the trash" in result.stdout, result.stdout[-800:] + result.stderr[-300:])
    check("every track is the original's audio, by Python's CRCs", tracks_are(folder, album.tracks))
    check("under its old name", [p.name for p in flacs(folder)] == sorted(old_tags), listing(folder)[:4])
    gainless = {name: {k: v for k, v in tags.items() if not k.startswith("replaygain_")}
                for name, tags in old_tags.items()}
    check("each keeps its tags but the gain tags",
          all(dict(FLAC(folder / name)) == tags for name, tags in gainless.items()),
          dict(FLAC(folder / damaged.name)))
    check("and its picture, byte for byte", all([p.data for p in FLAC(path).pictures] == [picture]
                                                for path in flacs(folder)))
    check("the image and its sheet are as they were", stamps(downloads) == image_before)
    check("the old tracks are in the trash, and nothing else", len(listing(runner.trash() / "files")) == album.count)
    logs = runner.run("logs", "--log", log, folder)
    check("draudio logs agrees", logs.returncode == 0 and "all bit for bit" in logs.stdout, logs.stdout[-400:])
    report = (folder / REPORT).read_text() if (folder / REPORT).exists() else ""
    check("the heal report says it was healed from the image, and which track was damaged",
          "\n== Healed, " in report and f"Cut again from {image}, which is only read" in report
          and f"The old {damaged.name} was found in the image" in report, report[:1500])
    undo = runner.run("undo")
    check("undo puts every old track back as it was, the damaged one too", undo.returncode == 0
          and "tracks healed from an image, taken back" in undo.stdout
          and {k: v for k, v in contents(folder).items() if k != REPORT} == old, undo.stdout[-500:])
    check("and the image was never touched", stamps(downloads) == image_before)

    print("Cut at the gaps on samples, not on FLAC's grid, with a pregap of music in its own file")
    songs = [noise(3, 800 + n) for n in range(4)]
    music = random.Random(98).randbytes(33 * SECTOR)
    disc = music + b"".join(songs)
    disc_log = root / "Pregaps.log"
    disc_log.write_bytes(eac_image_log([len(s) // SECTOR for s in songs], crc(disc), first=len(music) // SECTOR))
    disc_image = root / "Pregaps.wav"
    wav(disc, disc_image)
    folder = root / "Gaps"
    cut_at_gaps(folder, [music] + songs, name=lambda n: f"{n - 1:02}. Song {n - 1}.flac")
    for path in flacs(folder):
        tags = FLAC(path)
        tags["TITLE"], tags["ALBUM"] = path.name[4:-5], "Pregaps"
        tags.save()
    damage(folder / "02. Song 2.flac", 4096)
    result = runner.run("cue-medic", "--no-scan", "--log", disc_log, "--from", disc_image, folder)
    check("healed from a WAV image, each track found at whatever sample it was cut", result.returncode == 0
          and "Cut into 5 tracks" in result.stdout and tracks_are(folder, [music] + songs), result.stdout[-800:])
    check("the pregap's own file keeps its name and tags", FLAC(folder / "00. Song 0.flac").get("title") == ["Song 0"]
          and FLAC(folder / "02. Song 2.flac").get("album") == ["Pregaps"], listing(folder))

    print("The image in the tracks' own folder is only read, and no track to heal")
    folder = root / "Beside"
    cut_at_gaps(folder, songs)
    beside = folder / "Album.wav"
    wav(b"".join(songs), beside)
    plain_log = root / "Plain.log"
    plain_log.write_bytes(eac_image_log([len(s) // SECTOR for s in songs], crc(b"".join(songs))))
    image_bytes = crc(beside.read_bytes())
    result = runner.run("cue-medic", "--no-scan", "--log", plain_log, "--from", beside, folder)
    check("healed, and the image stays", result.returncode == 0 and "Cut into 4 tracks" in result.stdout
          and tracks_are(folder, songs) and beside.exists() and crc(beside.read_bytes()) == image_bytes,
          result.stdout[-600:])

    print("Refused, with nothing changed")

    def refused(name, args, needle, make):
        folder = root / name
        make(folder)
        before = stamps(folder)
        result = runner.run("cue-medic", "--no-scan", *args(folder))
        check(f"{name}: {needle}", result.returncode == 0 and f"left alone: " in result.stdout
              and needle in result.stdout and stamps(folder) == before, result.stdout[-600:])

    plain_image = root / "Plain.wav"
    wav(b"".join(songs), plain_image)
    named = lambda folder: ["--log", plain_log, "--from", plain_image, folder]
    refused("another disc's tracks", named, "isn't in the image: none of its audio is there",
            lambda folder: cut_at_gaps(folder, [noise(3, 900 + n) for n in range(4)]))

    def swapped(folder):
        cut_at_gaps(folder, songs)
        (folder / "02. Song 2.flac").rename(folder / "swap")
        (folder / "03. Song 3.flac").rename(folder / "02. Song 2.flac")
        (folder / "swap").rename(folder / "03. Song 3.flac")
    refused("two tracks named the other way round", named,
            "02. Song 2.flac is in the image where track 3 is, not track 2", swapped)
    refused("a track left out", lambda folder: ["--log", plain_log, "--from", plain_image, *flacs(folder)[:3]],
            "3 tracks were named for the log's 4", lambda folder: cut_at_gaps(folder, songs))
    other = root / "Other.wav"
    wav(b"\x01\x00" + b"".join(songs)[2:], other)
    refused("an image that isn't the log's rip", lambda folder: ["--log", plain_log, "--from", other, folder],
            "it isn't the rip of any log named", lambda folder: cut_at_gaps(folder, songs))
    folder = root / "Already"
    folder.mkdir()
    for n, song in enumerate(songs, 1):
        encode(song, folder / f"{n:02}. Song {n}.flac")
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", *named(folder))
    check("tracks already the rip need nothing, and it's said without -v", result.returncode == 0
          and "its tracks are already the rip" in result.stdout and stamps(folder) == before, result.stdout[-400:])
    result = runner.run("cue-medic", "--no-scan", "--from", plain_image, folder)
    check("--from needs --log", result.returncode == 2 and "--log" in result.stderr, result.stderr[-300:])
    result = runner.run("cue-medic", "--no-scan", "--log", plain_log, "--from", root / "Nope.flac", folder)
    check("an image that isn't there is refused before anything is read", result.returncode == 1
          and "Nope.flac: no such file" in result.stderr and stamps(folder) == before, result.stderr[-300:])


def spoil(path, at):
    """Flips one bit `at` of the way into a file, where only a checksum can tell."""
    data = bytearray(path.read_bytes())
    data[int(len(data) * at)] ^= 1
    path.write_bytes(data)


def mac_decode(path, work):
    """The samples of a Monkey's Audio file by Monkey's own decoder, which owes nothing to FFmpeg."""
    out = work / "mac-reference.wav"
    subprocess.run(["mac", str(path), str(out), "-d"], capture_output=True, check=True)
    data = out.read_bytes()
    out.unlink()
    at = data.index(b"data")
    return data[at + 8:at + 8 + int.from_bytes(data[at + 4:at + 8], "little")]


def test_packed_images(testdata, work):
    print("Images in Monkey's Audio, WavPack and TAK, which FFmpeg decodes, held to every checksum in them")
    for tool in ("mac", "wavpack"):
        if not check(f"{tool} is installed, to make images with", shutil.which(tool) is not None):
            return
    samples = testdata / "packed"
    if not check("the test data has FFmpeg's samples in packed/", (samples / "luckynight-partial.tak").exists()):
        return
    runner = Draudio(work, "packed", "[cue_medic]\ncompression_level = 0\n")
    root = work / "packed"
    songs = [noise(3, 900 + n) for n in range(4)]
    sectors = [len(song) // SECTOR for song in songs]
    starts = [sum(sectors[:n]) for n in range(4)]
    titles = [f"Song {n}" for n in range(1, 5)]
    image = b"".join(songs)

    def album(name, make, log=True, cue=True, rate=44100, bits=16, audio=image, cuts=starts):
        folder = root / name
        folder.mkdir(parents=True)
        source = root / f"{name}.wav"
        wav(audio, source, rate, bits)
        make(source, folder)
        source.unlink()
        if cue:
            (folder / "image.cue").write_text(sheet("image.wav", cuts, titles))
        if log:
            (folder / "image.log").write_bytes(eac_image_log(sectors, crc(audio)))
        return folder

    def ape(tags=None):
        """Compressed by Monkey's own encoder, and tagged after: mac 13.18 writes no tag, whether
        given -t with -c2000 or on its own, though it says it did."""
        def make(source, folder):
            target = folder / "image.ape"
            subprocess.run(["mac", str(source), str(target), "-c2000"], capture_output=True, check=True)
            if not tags:
                return
            tag = mutagen.apev2.APEv2()
            for key, value in tags.items():
                tag[key] = value
            tag.save(target)
        return make

    def wavpack(*options, name="image.wv"):
        return lambda source, folder: subprocess.run(["wavpack", "-q", *options, str(source), "-o",
                                                      str(folder / name)], check=True)

    for kind, make in (("Monkey's Audio", ape({"Album": "Packed Album", "Year": "1999", "Album Artist": "Someone"})),
                       ("WavPack", wavpack("-w", "Album=Packed Album", "-w", "Year=1999",
                                           "-w", "Album Artist=Someone", "-w", "Disc=1/2"))):
        folder = album(kind, make)
        packed = next(p for p in folder.iterdir() if p.suffix in (".ape", ".wv"))
        kept = packed.read_bytes()
        before = stamps(folder)
        dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
        check(f"a {kind} image: a dry run proves every track by the log", dry.returncode == 0
              and f"a {kind} image of 4 tracks, cut by its CUE sheet image.cue" in dry.stdout
              and "Would be cut into 4 tracks, every one proved" in dry.stdout
              and "every track is the rip EAC V1.0 beta 3 has: 4 bit for bit" in dry.stdout, dry.stdout[-700:])
        check("and writes nothing", stamps(folder) == before)
        result = runner.run("cue-medic", "--no-scan", folder)
        check("cut, every track is the original's audio, by Python's CRCs", result.returncode == 0
              and "Cut into 4 tracks" in result.stdout and tracks_are(folder, songs),
              result.stdout[-600:] + result.stderr[-300:])
        tags = FLAC(flacs(folder)[1])
        wanted = {"album": ["Packed Album"], "date": ["1999"], "albumartist": ["Someone"], "title": ["Song 2"],
                  "tracknumber": ["2"]}
        if kind == "WavPack":
            wanted.update(discnumber=["1"], disctotal=["2"])
        check("the image's APEv2 tag comes with each track, the sheet adding the rest",
              all(tags.get(key) == value for key, value in wanted.items()), dict(tags))
        logs = runner.run("logs", folder)
        check("draudio logs agrees", logs.returncode == 0 and "4 tracks: all bit for bit as ripped" in logs.stdout,
              logs.stdout[-300:])
        undo = runner.run("undo")
        check("undo puts the image back as it was", undo.returncode == 0 and packed.read_bytes() == kept
              and not flacs(folder), undo.stdout[-400:])

    print("Not CD audio, and a sheet inside the image")
    rate, frame = 96000, 6
    high = [noise(2, 950 + n, rate, frame) for n in range(3)]
    # 1,280 samples to a CD frame at 96 kHz.
    cuts = [sum(len(s) for s in high[:n]) // frame // 1280 for n in range(3)]
    for kind, make in (("Monkey's Audio", ape()), ("WavPack", wavpack())):
        folder = album(f"{kind} 24-bit", make, log=False, rate=rate, bits=24, audio=b"".join(high), cuts=cuts)
        result = runner.run("cue-medic", "--no-scan", folder)
        check(f"24-bit {kind} at 96 kHz, cut at its own frames", result.returncode == 0
              and tracks_are(folder, high) and "24-bit stereo at 96 kHz, not a CD's" in result.stdout,
              result.stdout[-500:])
    inside = root / "inside.cue"
    inside.write_text(sheet("image.wav", starts, titles))
    folder = album("inside", wavpack("-w", f"Cuesheet=@{inside}"), cue=False)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a Cuesheet in a WavPack's APEv2 tag, as foobar2000 puts it", result.returncode == 0
          and "cut by the CUE sheet inside it" in result.stdout and tracks_are(folder, songs)
          and not any("cuesheet" in FLAC(p) for p in flacs(folder)), result.stdout[-500:])

    print("TAK, and Monkey's Audio from 2004, from FFmpeg's samples, proved by Monkey's own decoder")
    reference = mac_decode(samples / "luckynight.ape", work)
    # The TAK is the same song's first 418,950 frames: 9.5 s.
    for name, sample, frames in (("TAK", "luckynight-partial.tak", 418950),
                                 ("Monkey's Audio 3.99", "luckynight.ape", len(reference) // 4)):
        folder = root / name
        folder.mkdir()
        shutil.copy(samples / sample, folder / f"Lucky Night{Path(sample).suffix}")
        # Tracks every 3 s, the last to the end.
        (folder / "Lucky Night.cue").write_text(sheet("Lucky Night.wav", [n * 225 for n in range(4)], titles))
        result = runner.run("cue-medic", "--no-scan", folder)
        whole = reference[:frames * 4]
        bounds = [0] + [n * 225 * SECTOR for n in range(1, 4)] + [len(whole)]
        pieces = [whole[a:b] for a, b in zip(bounds, bounds[1:])]
        check(f"{name}: cut, and each track is what Monkey's decoder gives there", result.returncode == 0
              and decode_to(flacs(folder), pieces), result.stdout[-500:])
    tags = FLAC(flacs(root / "Monkey's Audio 3.99")[0])
    check("its APEv2 tag from 2004 comes with it", tags.get("artist") == ["Jody Marie Gnant"]
          and tags.get("title") == ["Song 1"], dict(tags))

    print("Nothing changed: a damaged image fails, and one that can't be cut is left alone")
    for kind, make, why in (
            ("spoilt WavPack", wavpack(), "doesn't decode whole: CRC error"),
            ("spoilt Monkey's Audio", ape(), "doesn't decode whole"),
            ("lossy WavPack", wavpack("-b384"), "left alone: "),
    ):
        folder = album(kind, make)
        if kind.startswith("spoilt"):
            spoil(next(p for p in folder.iterdir() if p.suffix in (".ape", ".wv")), 0.5)
        before = stamps(folder)
        result = runner.run("cue-medic", "--no-scan", folder)
        ended = result.returncode != 0 if kind.startswith("spoilt") else result.returncode == 0
        lossy = kind.startswith("spoilt") or "it's lossy, in WavPack's hybrid mode" in result.stdout
        check(f"a {kind} image", ended and why in result.stdout and lossy and stamps(folder) == before,
              result.stdout[-500:])
    folder = root / "TAK 1.0"
    folder.mkdir()
    shutil.copy(samples / "lostchord-tak_1_0.tak", folder / "image.tak")
    (folder / "image.cue").write_text(sheet("image.wav", [0, 225], titles[:2]))
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("TAK 1.0, which FFmpeg can't decode, is left alone", result.returncode == 0 and "left alone: " in result.stdout
          and "an early kind of TAK, codec 0, which FFmpeg can't decode" in result.stdout
          and stamps(folder) == before, result.stdout[-500:])
    spoilt = root / "spoilt.tak"
    shutil.copy(samples / "luckynight-partial.tak", spoilt)
    spoil(spoilt, 0.5)
    folder = root / "spoilt TAK"
    folder.mkdir()
    spoilt.rename(folder / "image.tak")
    (folder / "image.cue").write_text(sheet("image.wav", [0, 225], titles[:2]))
    before = stamps(folder)
    result = runner.run("cue-medic", "--no-scan", folder)
    check("a spoilt TAK image", result.returncode != 0 and "doesn't decode whole: CRC error" in result.stdout
          and stamps(folder) == before, result.stdout[-500:])


def test_ape_cover_art(work):
    print("An image's cover art in its APEv2 tag, made each track's pictures as metaflac would make them")
    if not check("wavpack is installed, to make an image with", shutil.which("wavpack") is not None):
        return
    runner = Draudio(work, "covers", "[cue_medic]\ncompression_level = 0\n")
    folder = work / "covers"
    folder.mkdir()
    songs = [noise(2, 960 + n) for n in range(3)]
    sectors = [len(song) // SECTOR for song in songs]
    starts = [sum(sectors[:n]) for n in range(3)]
    source = work / "covers.wav"
    wav(b"".join(songs), source)
    image = folder / "image.wv"
    subprocess.run(["wavpack", "-q", str(source), "-o", str(image)], check=True)
    source.unlink()
    (folder / "image.cue").write_text(sheet("image.wav", starts, ["One", "Two", "Three"]))
    pictures = work / "covers-pictures"
    pictures.mkdir()
    made = {}
    for name, size in (("front.jpg", "320x240"), ("back.png", "64x48"), ("band.gif", "40x30"), ("odd.bmp", "8x8")):
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", f"testsrc=size={size}:rate=1", "-frames:v", "1",
                        "-update", "1", str(pictures / name)], check=True)
        made[name] = (pictures / name).read_bytes()
    tag = mutagen.apev2.APEv2()
    binary = mutagen.apev2.BINARY
    tag["Album"] = "Covered"
    tag["Cover Art (Front)"] = mutagen.apev2.APEValue(b"front.jpg\0" + made["front.jpg"], binary)
    tag["Cover Art (Back)"] = mutagen.apev2.APEValue(b"back.png\0" + made["back.png"], binary)
    tag["Cover Art (Band)"] = mutagen.apev2.APEValue(made["band.gif"], binary)
    tag["Cover Art (Other)"] = mutagen.apev2.APEValue(b"odd.bmp\0" + made["odd.bmp"], binary)
    tag.save(image)
    kept = image.read_bytes()
    dry = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a dry run says the picture it can't make a FLAC picture of is left behind", dry.returncode == 0
          and "its APEv2 tag's Cover Art (Other) isn't a JPEG, PNG or GIF" in dry.stdout, dry.stdout[-600:])
    result = runner.run("cue-medic", "--no-scan", folder)
    check("cut", result.returncode == 0 and tracks_are(folder, songs), result.stdout[-500:])
    reference = work / "covers-reference.flac"
    encode(songs[0], reference)
    for kind, name in ((3, "front.jpg"), (4, "back.png"), (10, "band.gif")):
        subprocess.run(["metaflac", f"--import-picture-from={kind}||||{pictures / name}", str(reference)], check=True)

    def described(path):
        """Its pictures, in any order: a track's come in its image's tag's order, which mutagen
        keeps smallest first."""
        return sorted((p.type, p.mime, p.desc, p.width, p.height, p.depth, p.colors, p.data)
                      for p in FLAC(path).pictures)
    wanted = described(reference)
    got = [described(path) for path in flacs(folder)]
    check("every track has each picture, type, size, depth and colours as metaflac makes them from the same bytes",
          len(wanted) == 3 and all(each == wanted for each in got),
          [[(t, m, w, h, d, c) for t, m, _, w, h, d, c, _ in each] for each in got[:1]] + [wanted[:0]])
    check("and the album's tags as well", all(FLAC(path).get("album") == ["Covered"] for path in flacs(folder)))
    undo = runner.run("undo")
    check("undo puts the image back as it was", undo.returncode == 0 and image.read_bytes() == kept
          and not flacs(folder), undo.stdout[-400:])


def set_flac_length(path, frames):
    """Writes `frames` into a FLAC's STREAMINFO as its length, leaving its audio and MD5 as they
    are: a header that's wrong, which `flac` decodes past without failing."""
    data = bytearray(path.read_bytes())
    at = 8 + 10  # STREAMINFO's body, after fLaC and its block header: the length is the low 36 bits
    packed = int.from_bytes(data[at:at + 8], "big")
    data[at:at + 8] = ((packed & ~0xF_FFFF_FFFF) | frames).to_bytes(8, "big")
    path.write_bytes(data)


def test_lengths_held(work):
    print("Each file of an image gives the length it was planned by, and a damaged WAV header")
    runner = Draudio(work, "lengths")
    folder = work / "lengths"
    folder.mkdir()
    # Two files of a sheet, as EAC writes a disc ripped track by track with gaps: track 3 starts
    # where a.flac ends by its header. a's header says 5,880 frames fewer than it holds, which
    # flac decodes without a word (one that says more fails), and b's length isn't known, as a
    # FLAC encoded from a pipe may leave it, so the last track runs to the end and no length is
    # ever compared. Only where the cuts fall is wrong. No log, so no CRC of a track can tell.
    a, b = noise(8, 31), noise(5, 32)
    encode(a, folder / "a.flac")
    encode(b, folder / "b.flac")
    set_flac_length(folder / "a.flac", len(a) // 4 - 5880)
    set_flac_length(folder / "b.flac", 0)
    lines = ["REM DATE 2001", 'PERFORMER "Lengths"', 'TITLE "Held"',
             'FILE "a.flac" WAVE', "  TRACK 01 AUDIO", '    TITLE "One"', "    INDEX 01 00:00:00",
             "  TRACK 02 AUDIO", '    TITLE "Two"', "    INDEX 01 00:04:00",
             'FILE "b.flac" WAVE', "  TRACK 03 AUDIO", '    TITLE "Three"', "    INDEX 01 00:00:00"]
    (folder / "Held.cue").write_text("\r\n".join(lines) + "\r\n")
    before = stamps(folder)
    for options in (("--dry-run",), ()):
        result = runner.run("cue-medic", "--no-scan", *options, folder)
        check(f"a file that decodes longer than its header isn't cut {'(dry run)' if options else ''}",
              result.returncode == 1 and "a.flac decodes to 352800 frames, not the 346920 it was planned by"
              in result.stdout, result.stdout[-600:])
    check("and nothing changed", stamps(folder) == before and not runner.trash().exists())

    folder = work / "no-channels"
    folder.mkdir()
    wav(noise(4, 33), folder / "Image.wav")
    data = bytearray((folder / "Image.wav").read_bytes())
    data[22:24] = (0).to_bytes(2, "little")  # the format chunk's channels
    (folder / "Image.wav").write_bytes(data)
    (folder / "Image.cue").write_text(sheet("Image.wav", [0, 150], ["One", "Two"]))
    result = runner.run("cue-medic", "--no-scan", "--dry-run", folder)
    check("a WAV image whose header gives it no channels is left alone, where it used to crash",
          result.returncode == 0 and "its header gives it 0 channels" in result.stdout,
          result.stdout[-400:] + result.stderr[-400:])


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    testdata, work = Path(sys.argv[1]).resolve(), fresh(Path(sys.argv[2]).resolve())
    album = Album(testdata)
    test_image(album, work)
    test_sheet_forms(album, work)
    test_hidden_and_hires(work)
    test_heal(album, work)
    test_junk_after_audio(album, work)
    test_track_log_split(album, work)
    test_no_toc_split(work)
    test_search_by_lengths(work)
    test_pregaps(work)
    test_quiet_pregap(work)
    test_where_old_audio_goes(work)
    test_left_alone(album, work)
    test_names(work)
    test_two_images(work)
    test_whole_kit(work)
    test_whole_release(work)
    test_silent_tracks(work)
    test_review_fixes(work)
    test_sheet_off_the_toc(work)
    test_uncut_without_sheet(work)
    test_named_logs(work)
    test_from_image(album, work)
    test_logs_beside(work)
    test_per_track_logs(work)
    test_packed_images(testdata, work)
    test_ape_cover_art(work)
    test_lengths_held(work)
    test_heal_report(work)
    test_scans_in_heal_report(work)
    test_kills(work, 12)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
