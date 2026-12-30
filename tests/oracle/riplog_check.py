#!/usr/bin/env python3
"""Proves `draudio logs` against real rip logs. Copies of albums that have logs are renamed,
retagged, re-encoded, turned into WAV, damaged, cut short, changed by one sample, and ripped as one
image, and each has to come out as it is. EAC 0.95's logs, in other languages and code pages and
with no table of contents, are made for them too, and CUERipper's, whipper's and Rubyripper's, with
the tracks in ALAC, AIFF, WavPack and Monkey's Audio. The logs are real, so they're the oracle for each
track's CRC, and where a log has to be made, Python works out the CRC itself.

    riplog_check.py TESTDATA WORK

TESTDATA is the test data folder, whose draudio-tests.toml names an album ripped track by track
beside its EAC log, and one beside its dBpoweramp log. Nothing is written outside WORK, which is
deleted before and after. Build first with `cargo build --release`.
"""

import hashlib
import os
import shutil
import subprocess
import sys
import zlib
from pathlib import Path

import mutagen

from workdir import draudio, fresh, test_albums

DRAUDIO = draudio()
RAW = ["--force-raw-format", "--endian=little", "--sign=signed"]

failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}")
    if not ok:
        failures.append(name)
        if detail:
            print(f"        {str(detail)[:1500]}")


def copy(source, target):
    subprocess.run(["cp", "-r", "--reflink=auto", str(source), str(target)], check=True)
    return target


def pcm(path):
    return subprocess.run(["flac", "-s", "-d", "-c", *RAW, str(path)], capture_output=True, check=True).stdout


def encode(samples, path, level="-5"):
    subprocess.run(["flac", "-s", "-f", level, *RAW, "--channels=2", "--bps=16", "--sample-rate=44100",
                    "-o", str(path), "-"], input=samples, check=True)


def wav(samples, path):
    header = (b"RIFF" + (36 + len(samples)).to_bytes(4, "little") + b"WAVEfmt " + (16).to_bytes(4, "little")
              + (1).to_bytes(2, "little") + (2).to_bytes(2, "little") + (44100).to_bytes(4, "little")
              + (44100 * 4).to_bytes(4, "little") + (4).to_bytes(2, "little") + (16).to_bytes(2, "little")
              + b"data" + len(samples).to_bytes(4, "little"))
    path.write_bytes(header + samples)


def flacs(folder):
    return sorted(folder.glob("*.flac"))


def stamps(folder):
    return {p: (p.stat().st_size, p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).hexdigest())
            for p in sorted(folder.rglob("*")) if p.is_file()}


def logs(work, *paths, verbose=False):
    env = dict(os.environ, XDG_CONFIG_HOME=str(work / "xdg/config"), XDG_STATE_HOME=str(work / "xdg/state"),
               XDG_CACHE_HOME=str(work / "xdg/cache"))
    args = [DRAUDIO, "logs", "--jobs", "4", *(["-v"] if verbose else []), *map(str, paths)]
    return subprocess.run(args, capture_output=True, text=True, env=env)


def log_text(path):
    data = path.read_bytes()
    return data.decode("utf-16") if data[:2] in (b"\xff\xfe", b"\xfe\xff") else data.decode("utf-8")


def test_as_they_are(work, eac, dbpa):
    print("Albums as they are")
    before = stamps(eac) | stamps(dbpa)
    result = logs(work, eac, dbpa)
    check("every track of both is bit for bit as ripped",
          result.returncode == 0 and result.stdout.count("all bit for bit as ripped") == 2,
          result.stdout[-800:])
    check("dBpoweramp's AccurateRip verdicts are read",
          "dBpoweramp Release 17, 15 tracks: all bit for bit as ripped. AccurateRip: all 15 accurate"
          in result.stdout, result.stdout[-800:])
    check("nothing is written", stamps(eac) | stamps(dbpa) == before)


def test_renamed_retagged_reencoded(work, source):
    print("Renamed, retagged and encoded again, the audio is still the rip's")
    folder = copy(source, work / "renamed")
    for index, path in enumerate(flacs(folder)):
        audio = mutagen.File(path)
        audio["TITLE"] = f"something else {index}"
        audio["REPLAYGAIN_TRACK_GAIN"] = "-7.00 dB"
        audio.save()
        if index % 3 == 0:
            encode(pcm(path), path, "-0")
        path.rename(path.with_name(f"zz {len(flacs(folder)) - index:03} renamed.flac"))
    result = logs(work, folder)
    check("all still bit for bit as ripped", result.returncode == 0 and "all bit for bit as ripped" in result.stdout,
          result.stdout[-800:])


def test_changes(work, source):
    print("Changed, cut, missing, lossy, damaged and as WAV")
    folder = copy(source, work / "changed")
    files = flacs(folder)
    # One sample, one bit.
    samples = bytearray(pcm(files[4]))
    samples[40_001] ^= 1
    encode(bytes(samples), files[4])
    # Four sectors shorter, 2,352 frames.
    encode(pcm(files[5])[:-588 * 4 * 4], files[5])
    # Gone.
    files[6].unlink()
    # As WAV, which is read as it is.
    wav(pcm(files[2]), files[2].with_suffix(".wav"))
    files[2].unlink()
    # A lossy copy, beside the real one.
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", str(files[1]), "-b:a", "192k",
                    str(files[1].with_suffix(".mp3"))], check=True)
    # Damaged in the middle of its audio.
    data = bytearray(files[8].read_bytes())
    middle = len(data) // 2
    data[middle:middle + 4096] = bytes(4096)
    files[8].write_bytes(bytes(data))
    result = logs(work, folder)
    out = result.stdout
    check("it fails", result.returncode == 1, out[-1500:])
    check("one changed sample differs, at the same length",
          f"differs: {files[4].name}: track 5, the same length, but not the same audio" in out, out[-1500:])
    check("a track cut short differs, by how much",
          f"differs: {files[5].name}: track 6, by its name, but 0.05 s shorter than the rip" in out, out[-1500:])
    check("a missing track is named", "missing: track 7" in out, out[-1500:])
    check("a damaged file is named, and not matched", f"damaged: {files[8].name}: it doesn't decode whole" in out
          and "missing: track 9" in out, out[-1500:])
    check("the lossy copy isn't compared", f"not compared: {files[1].with_suffix('.mp3').name}: it's lossy" in out,
          out[-1500:])
    check("the rest, and the WAV, are the rip", "34 tracks: 30 bit for bit as ripped, 2 differ, 2 missing" in out,
          out[-1500:])


def test_logs_copied_about(work, source):
    print("A log saved again as UTF-8, and with its spaces taken out")
    log = next(p for p in source.iterdir() if p.suffix == ".log")
    for name, change in (("utf8", lambda text: text),
                         ("flat", lambda text: "\r\n".join(" ".join(line.split()) for line in text.splitlines()))):
        folder = copy(source, work / name)
        (folder / log.name).write_bytes(change(log_text(log)).encode("utf-8"))
        result = logs(work, folder)
        check(f"{name}: all bit for bit as ripped",
              result.returncode == 0 and "EAC V1.3, 34 tracks: all bit for bit as ripped" in result.stdout,
              result.stdout[-600:])


def image_log(tracks, crc, language="english", first=0, selected=None):
    """An EAC log of a disc ripped as one image, with a TOC from the tracks' lengths, track 1 starting
    at sector `first`, or of the range of sectors `selected` EAC was given, first and last."""
    words = {"english": ("Track", "Range status and errors", "Selected range", "Filename", "Test CRC", "Copy CRC"),
             "russian": ("Трек", "Состояние диапазона и ошибки", "Выбранный диапазон", "Имя файла", "CRC теста",
                         "CRC копии")}[language]
    lines = ["Exact Audio Copy V1.0 beta 3 from 29. August 2011", "", "EAC extraction logfile from 1. May 2012, 10:00",
             "", "Somebody / Something", "", "TOC of the extracted CD", "",
             f"     {words[0]} |   Start  |  Length  | Start sector | End sector ",
             "    ---------------------------------------------------------"]
    start = first
    for number, frames in enumerate(tracks, 1):
        sectors = frames // 588
        lines.append(f"       {number:2}  |  0:00.00 |  0:00.00 |   {start:8}   |   {start + sectors - 1:8}   ")
        start += sectors
    heading = words[2] + (f"   (Sectors {selected[0]}-{selected[1]})" if selected else "")
    lines += ["", words[1], "", heading, "", f"     {words[3]} D:\\Something.wav", "",
              f"     {words[4]} {crc:08X}", f"     {words[5]} {crc:08X}", "     Copy OK", "", "End of status report"]
    return "\r\n".join(lines) + "\r\n"


def test_image(work, source):
    print("A disc ripped as one image, then split")
    folder = copy(source, work / "image")
    (folder / "Secure Ripping Log.txt").unlink()
    files = flacs(folder)
    audio = [pcm(path) for path in files]
    lengths = [len(samples) // 4 for samples in audio]
    check("the tracks are whole sectors, as a CD's are", all(n % 588 == 0 for n in lengths), lengths)
    crc = zlib.crc32(b"".join(audio))
    for language in ("english", "russian"):
        log = folder / "image.log"
        log.write_bytes(b"\xff\xfe" + image_log(lengths, crc, language).encode("utf-16-le"))
        result = logs(work, folder)
        check(f"{language}: all bit for bit as ripped, by the image's CRC",
              result.returncode == 0 and f"an image of {len(files)} tracks: all bit for bit as ripped" in result.stdout,
              result.stdout[-600:])
    # Two names swapped put the tracks out of order, and the image's CRC can't be had.
    files[0].rename(folder / "swap")
    files[1].rename(files[0])
    (folder / "swap").rename(files[1])
    result = logs(work, folder)
    check("out of order, the image can't be proved, and it says so",
          result.returncode == 1 and "don't give the CRC the log has for the whole disc" in result.stdout,
          result.stdout[-800:])


def test_uncut_image(work, source):
    print("A disc ripped as one image and never cut, kept beside its log as one file")
    folder = copy(source, work / "uncut")
    (folder / "Secure Ripping Log.txt").unlink()
    pcms = [pcm(path) for path in flacs(folder)]
    audio = b"".join(pcms)
    tracks = [len(samples) // 4 for samples in pcms]
    for path in flacs(folder):
        path.unlink()
    log = folder / "image.log"
    log.write_bytes(b"\xff\xfe" + image_log(tracks, zlib.crc32(audio)).encode("utf-16-le"))
    encode(audio, folder / "Something.flac")
    result = logs(work, folder)
    check("the image is proved bit for bit by its CRC, where it used to be in no log, its tracks missing",
          result.returncode == 0 and f"an image of {len(tracks)} tracks: all bit for bit as ripped, in one file of "
          "the whole disc, Something.flac" in result.stdout
          and "in no log" not in result.stdout and "missing" not in result.stdout, result.stdout[-600:])
    result = logs(work, folder, verbose=True)
    check("-v says once that every track is in it", result.stdout.count(
          "uncut: Something.flac: every track, the whole disc in one file") == 1, result.stdout[-600:])
    (folder / "Something.flac").unlink()
    wav(audio, folder / "Something.wav")
    result = logs(work, folder)
    check("and so is a WAV of it", result.returncode == 0 and "in one file of the whole disc, Something.wav"
          in result.stdout and "all bit for bit as ripped" in result.stdout, result.stdout[-600:])
    # One sample changed in the middle: as long as the image, so it's the image, but not the rip.
    (folder / "Something.wav").unlink()
    spoilt = bytearray(audio)
    spoilt[len(spoilt) // 2] ^= 1
    encode(bytes(spoilt), folder / "Something.flac")
    result = logs(work, folder)
    check("one sample off, it fails, saying it isn't the rip", result.returncode == 1
          and "in one file of the whole disc, Something.flac, which isn't the rip" in result.stdout
          and "doesn't give the CRC the log has for it" in result.stdout, result.stdout[-600:])
    check("and it's counted as an image kept whole, not one whose tracks don't join",
          "1 image kept whole in one file, never cut into tracks, but not the disc its log's CRC is of"
          in result.stdout and "played in order" not in result.stdout, result.stdout[-600:])
    wav(bytes(spoilt), folder / "Something.wav")
    result = logs(work, folder)
    check("a second copy beside it doesn't hide that it isn't the rip", result.returncode == 1
          and "Something.flac, which isn't the rip" in result.stdout and "in no log: Something.wav" in result.stdout,
          result.stdout[-600:])
    (folder / "Something.wav").unlink()
    # Kept beside the tracks cut from it, the tracks are the disc, judged as they are. The image
    # used to be taken for the disc, the tracks left in no log, and a split that's wrong passed.
    encode(audio, folder / "Something.flac")

    def split(cuts, samples):
        for path in folder.glob("[0-9]*.flac"):
            path.unlink()
        for number, (start, end) in enumerate(zip([0, *cuts], [*cuts, len(samples)]), 1):
            encode(samples[start:end], folder / f"{number:02}. Track.flac")

    ends = [sum(tracks[:n]) * 4 for n in range(1, len(tracks))]
    gap = 588 * 2 * 4
    split([end - gap for end in ends], audio)
    result = logs(work, folder)
    check("beside its tracks cut elsewhere, it fails, saying they aren't cut where the log's are",
          result.returncode == 1 and "its tracks aren't cut where the log's are" in result.stdout
          and "in no log: Something.flac" in result.stdout and "one file of the whole disc" not in result.stdout,
          result.stdout[-900:])
    bad = bytearray(audio)
    bad[ends[3] + 4000] ^= 1
    split(ends, bytes(bad))
    result = logs(work, folder)
    check("beside a split that isn't the rip, it fails, saying the tracks don't join into the disc",
          result.returncode == 1 and "don't give the CRC the log has for the whole disc" in result.stdout
          and "in no log: Something.flac" in result.stdout and "one file of the whole disc" not in result.stdout,
          result.stdout[-900:])
    split(ends, audio)
    result = logs(work, folder)
    check("and beside a good split, the tracks are the rip", result.returncode == 0
          and f"an image of {len(tracks)} tracks: all bit for bit as ripped" in result.stdout
          and "in no log: Something.flac" in result.stdout, result.stdout[-600:])
    # The hidden track before track 1 in a file of its own, and the image from track 1 on: played in
    # turn, they're the image. The image alone used to be taken for one that isn't the rip.
    hidden = copy(folder, work / "hidden")
    for path in hidden.glob("*.flac"):
        path.unlink()
    pregap = 33
    split_at = pregap * 588 * 4
    (hidden / "image.log").write_bytes(b"\xff\xfe" + image_log([tracks[0] - pregap * 588, *tracks[1:]],
                                                               zlib.crc32(audio), first=pregap).encode("utf-16-le"))
    encode(audio[:split_at], hidden / "00. Hidden track.flac")
    encode(audio[split_at:], hidden / "Something.flac")
    result = logs(work, hidden)
    check("an image after its hidden track's own file is proved by the two in turn", result.returncode == 0
          and f"an image of {len(tracks)} tracks: all bit for bit as ripped, in one file of the whole disc, "
          "Something.flac" in result.stdout and "in no log" not in result.stdout, result.stdout[-600:])
    # A disc of one track: its file is as long as the image, but it's the track.
    single = copy(folder, work / "single")
    for path in single.glob("*.flac"):
        path.unlink()
    (single / "image.log").write_bytes(b"\xff\xfe" + image_log(tracks[:1], zlib.crc32(pcms[0])).encode("utf-16-le"))
    spoilt = bytearray(pcms[0])
    spoilt[4000] ^= 1
    encode(bytes(spoilt), single / "01. Song.flac")
    result = logs(work, single)
    check("a disc of one track that isn't the rip fails as a track, not as a file of the whole disc",
          result.returncode == 1 and "don't give the CRC the log has for the whole disc" in result.stdout
          and "one file of the whole disc" not in result.stdout, result.stdout[-600:])


def old_track_log(crcs):
    """EAC 0.95's log of a disc ripped track by track, in German, as it wrote it: in the code page,
    with no `Exact Audio Copy V` line and no table of contents."""
    lines = ["EAC Auslese-Logdatei vom 13. April 2007, 12:13 für CD", "Somebody / Something", "",
             "Benutztes Laufwerk : PLEXTOR DVDR   PX-716A   Adapter: 1  ID: 1", "",
             "Andere Einstellungen       : ", "    Fülle fehlende Offsetsample mit Stille auf : Ja", "", ""]
    for number, crc in enumerate(crcs, 1):
        lines += [f"Track {number:2}", f"     Dateiname C:\\Musik\\{number:02} - Something.wav", "",
                  "     Pausenlänge  0:00:02.00", "", "     Spitzenpegel 95.7 %", "     Track Qualität 100.0 %",
                  f"     Test CRC {crc:08X}", f"     Kopie CRC {crc:08X}", "     Kopie OK", ""]
    lines += ["Keine Fehler aufgetreten", "", "Ende der Status Report"]
    return ("\r\n".join(lines) + "\r\n").encode("cp1252")


def old_image_log(crc, language="russian"):
    """EAC 0.95's log of a range ripped to one file, in Russian or English: an image CRC, and no
    table of contents to say where its tracks start."""
    if language == "english":
        lines = ["EAC extraction logfile for CD", "Somebody / Something", "", "Used drive  : ", "", "",
                 "Range status and errors", "Selected range", "     Filename Somebody - Something.wav", "",
                 "     Peak level 100.0 %", "     Range quality 100.0 %", f"     CRC {crc:08X}", "     Copy OK", "",
                 "No errors occured", "", "End of status report"]
        return ("\r\n".join(lines) + "\r\n").encode("ascii")
    lines = ["Отчёт EAC об извлечении, выполненном 14. февраля 2007, 10:53 для диска:", "Somebody / Something", "",
             "Дисковод: PLEXTOR DVDR   PX-716A   Adapter: 1  ID: 0", "", "",
             "Характеристики диапазона извлечения и сообщения об ошибках", "Выбранный диапазон",
             "     Имя файла F:\\Somebody - Something.wav", "", "     Пиковый уровень 89.9 %",
             "     Качество диапазона 100.0 %", f"     CRC {crc:08X}", "     Копирование... OK", "",
             "Ошибок не произошло", "", "Конец отчёта"]
    return ("\r\n".join(lines) + "\r\n").encode("cp1251")


def medic(work, folder):
    env = dict(os.environ, XDG_CONFIG_HOME=str(work / "xdg/config"), XDG_STATE_HOME=str(work / "xdg/state"),
               XDG_CACHE_HOME=str(work / "xdg/cache"), XDG_DATA_HOME=str(work / "xdg/data"))
    args = [DRAUDIO, "cue-medic", "--dry-run", "--jobs", "4", str(folder)]
    return subprocess.run(args, capture_output=True, text=True, env=env)


def test_old_logs(work, source):
    print("EAC 0.95's logs, in other languages and code pages, and its images with no table of contents")
    folder = copy(source, work / "old")
    (folder / "Secure Ripping Log.txt").unlink()
    files = flacs(folder)
    audio = [pcm(path) for path in files]
    (folder / "rip.log").write_bytes(old_track_log([zlib.crc32(samples) for samples in audio]))
    result = logs(work, folder)
    check("a German log in its code page, with no EAC version line, proves every track",
          result.returncode == 0 and f"EAC, {len(files)} tracks: all bit for bit as ripped" in result.stdout,
          result.stdout[-600:])
    (folder / "rip.log").unlink()
    (folder / "range.log").write_bytes(old_image_log(zlib.crc32(b"".join(audio))))
    before = stamps(folder)
    result = logs(work, folder)
    check("a Russian image log with no table of contents proves the files that join into it",
          result.returncode == 0 and f"an image with no table of contents, in {len(files)} files: all bit for bit "
          "as ripped" in result.stdout and "in no log" not in result.stdout, result.stdout[-600:])
    result = medic(work, folder)
    check("and CUE Medic finds nothing to do", result.returncode == 0 and "1 needed nothing" in result.stdout,
          result.stdout[-600:])
    check("neither touched a file", stamps(folder) == before)
    (folder / "range.log").write_bytes(old_image_log(zlib.crc32(b"".join(audio)), "english"))
    result = logs(work, folder)
    check("so does one in English with no date, which used to be judged by a join of no files",
          result.returncode == 0 and f"an image with no table of contents, in {len(files)} files: all bit for bit "
          "as ripped" in result.stdout, result.stdout[-600:])
    (folder / "range.log").write_bytes(old_image_log(zlib.crc32(b"".join(audio))))
    # Cut again as a frame-copying splitter would: each cut's 4,096-frame block in both tracks.
    block = 4096 * 4
    joined = b"".join(audio)
    ends = [sum(len(samples) for samples in audio[:n]) for n in range(1, len(audio))]
    cuts = [(end // block + 1) * block for end in ends]
    starts = [0, *[cut - block for cut in cuts]]
    for path in files:
        path.unlink()
    for number, (start, end) in enumerate(zip(starts, [*cuts, len(joined)]), 1):
        encode(joined[start:end], folder / f"{number:02}. Something.flac")
    result = logs(work, folder)
    check("split with a block doubled at each cut, they aren't the rip, and it fails",
          result.returncode == 1 and "an image with no table of contents: the files no other log has aren't its rip"
          in result.stdout and "don't give the CRC" in result.stdout, result.stdout[-900:])
    result = medic(work, folder)
    doubled = f"once the block a frame-copying splitter doubled at {len(cuts)} cuts is taken out"
    check("CUE Medic says the tracks are the rip but for the doubled blocks, and that it can't cut them again",
          result.returncode == 0 and "left alone" in result.stdout and doubled in result.stdout
          and "no table of contents" in result.stdout, result.stdout[-900:])
    # Beside the log of these tracks, an image log of another rip: nothing of it is here.
    for path in flacs(folder):
        path.unlink()
    for path, samples in zip(files, audio):
        encode(samples, path)
    (folder / "range.log").write_bytes(old_image_log(0x0BADF00D))
    (folder / "rip.log").write_bytes(old_track_log([zlib.crc32(samples) for samples in audio]))
    result = logs(work, folder)
    check("an image log of another rip beside the tracks' own log fails nothing",
          result.returncode == 0 and "so its rip isn't here" in result.stdout
          and f"EAC, {len(files)} tracks: all bit for bit as ripped" in result.stdout, result.stdout[-900:])
    result = medic(work, folder)
    check("and CUE Medic calls the tracks the rip", result.returncode == 0 and "1 needed nothing" in result.stdout,
          result.stdout[-600:])


def test_beside_and_ranges(work, source):
    print("An image log with no table of contents beside another disc's tracks, and a log of the pregap alone")
    audio = [pcm(path) for path in flacs(source)]
    # Picard's folders: disc 1's tracks with its EAC 0.95 range log, and disc 2's beside with no log,
    # tagged as discs of one release, which is how a folder beside is known to be another disc.
    album = work / "beside"
    for disc, part in ((1, audio[:-2]), (2, audio[-2:])):
        folder = album / f"DISC 0{disc}"
        folder.mkdir(parents=True)
        for number, samples in enumerate(part, 1):
            path = folder / f"0{disc}-{number:02}. Something.flac"
            encode(samples, path)
            tags = mutagen.File(path)
            tags["ALBUM"], tags["DISCNUMBER"], tags["TRACKNUMBER"] = "Far Shore", str(disc), str(number)
            tags["MUSICBRAINZ_ALBUMID"] = "0a1b2c3d-0000-4000-8000-00000000f5e1"
            tags.save()
    (album / "DISC 01" / "range.log").write_bytes(old_image_log(zlib.crc32(b"".join(audio[:-2]))))
    before = stamps(album)
    result = logs(work, album, verbose=True)
    check("disc 1's tracks are its rip, with disc 2's, which no log has, left out of the join",
          result.returncode == 0 and f"an image with no table of contents, in {len(audio) - 2} files: all bit for "
          "bit as ripped" in result.stdout and result.stdout.count("in no log: 02-") == 2
          and f"and {len(audio)} files in them" in result.stdout, result.stdout[-900:])
    result = medic(work, album)
    check("and CUE Medic finds nothing to heal", result.returncode == 0 and "1 needed nothing" in result.stdout
          and "left alone" not in result.stdout, result.stdout[-900:])
    # A log of the range before track 1 alone, as EAC was given it: the hidden track's, in a file of
    # its own beside the disc's tracks, which no log here has.
    folder = work / "pregap range"
    folder.mkdir()
    hidden = audio[0][:588 * 4 * 300]
    encode(hidden, folder / "00. Hidden track.flac")
    for number, samples in enumerate(audio, 1):
        encode(samples, folder / f"{number:02}. Something.flac")
    frames = [len(samples) // 4 for samples in audio]
    (folder / "hidden.log").write_bytes(
        b"\xff\xfe" + image_log(frames, zlib.crc32(hidden), first=300, selected=(0, 299)).encode("utf-16-le"))
    before.update(stamps(folder))
    result = logs(work, folder, verbose=True)
    check("a log of the pregap alone proves the hidden track, and leaves the tracks to no log",
          result.returncode == 0 and "the hidden track before track 1, ripped as a range of its own: all bit for "
          "bit as ripped" in result.stdout and "ripped: 00. Hidden track.flac: track 0" in result.stdout
          and result.stdout.count("in no log: ") == len(audio), result.stdout[-900:])
    result = medic(work, folder)
    check("and CUE Medic leaves the folder be", result.returncode == 0 and "1 needed nothing" in result.stdout
          and "left alone" not in result.stdout, result.stdout[-900:])
    (folder / "00. Hidden track.flac").unlink()
    result = logs(work, folder)
    check("with no file of the hidden track, the log's one track is missing, which fails nothing",
          result.returncode == 0 and "ripped as a range of its own: 1 missing" in result.stdout, result.stdout[-600:])
    # A range of tracks 2 and 3 alone, counted from where the range starts.
    two = (frames[0] // 588, (frames[0] + frames[1] + frames[2]) // 588 - 1)
    (folder / "hidden.log").write_bytes(
        b"\xff\xfe" + image_log(frames, zlib.crc32(b"".join(audio[1:3])), selected=two).encode("utf-16-le"))
    result = logs(work, folder)
    check("a range of two tracks proves those two", result.returncode == 0
          and "a range of 2 tracks of the disc: all bit for bit as ripped" in result.stdout, result.stdout[-600:])
    del before[folder / "00. Hidden track.flac"]
    del before[folder / "hidden.log"]
    after = stamps(album)
    after.update({path: stamp for path, stamp in stamps(folder).items() if path.name != "hidden.log"})
    check("nothing was touched", after == before)


def run(work, *args):
    env = dict(os.environ, XDG_CONFIG_HOME=str(work / "xdg/config"), XDG_STATE_HOME=str(work / "xdg/state"),
               XDG_CACHE_HOME=str(work / "xdg/cache"), XDG_DATA_HOME=str(work / "xdg/data"))
    return subprocess.run([DRAUDIO, *map(str, args)], capture_output=True, text=True, env=env)


def test_junk_after_audio(work, source):
    print("Something after a FLAC's audio, which flac fails once every sample is out")
    # Zeros after one track's last frame, as a copy can leave, and an ID3v1 tag after another's:
    # flac decodes every sample of each, then fails. draudio check calls them whole, so logs has
    # to as well, or a track whose audio is the rip goes unproven as damaged.
    folder = copy(source, work / "junk after")
    tracks = flacs(folder)
    with open(tracks[0], "ab") as f:
        f.write(bytes(472))
    with open(tracks[1], "ab") as f:
        f.write(b"TAG" + b"Paper Lanterns".ljust(125, b"\0"))
    before = stamps(folder)
    result = logs(work, folder, verbose=True)
    check("logs proves tracks with zeros or an ID3v1 tag after their audio", result.returncode == 0
          and "all bit for bit as ripped" in result.stdout and "damaged" not in result.stdout
          and f"ripped: {tracks[0].name}" in result.stdout and f"ripped: {tracks[1].name}" in result.stdout,
          result.stdout[-900:])
    result = run(work, "check", tracks[0], tracks[1])
    check("as draudio check calls them whole", result.returncode == 0 and "0 damaged" in result.stdout,
          result.stdout[-600:])
    result = run(work, "compare", source / tracks[0].name, tracks[0])
    check("and compare calls each bit for bit its copy without them",
          result.returncode == 0 and "Bit for bit" in result.stdout, result.stdout[-600:])
    check("nothing was touched", stamps(folder) == before)
    # A track cut short, its size made up with zeros: not every sample came out, so it's damaged.
    folder = copy(source, work / "cut and padded")
    cut = flacs(folder)[2]
    data = cut.read_bytes()
    cut.write_bytes(data[:-3000] + bytes(3000))
    result = logs(work, folder, verbose=True)
    check("a track cut short and padded with zeros is still damaged", result.returncode == 1
          and f"damaged: {cut.name}: it doesn't decode whole" in result.stdout, result.stdout[-900:])
    result = run(work, "check", cut)
    check("as draudio check says", result.returncode == 1 and "damaged" in result.stdout, result.stdout[-600:])


def whipper_log(crcs, sectors):
    """A whipper log of a disc ripped track by track, as its logger lays one out."""
    lines = ["Log created by: whipper 0.10.0 (internal logger)", "Log creation date: 2024-03-02T10:11:12Z", "",
             "Ripping phase information:", "  Drive: PLEXTOR DVDR   PX-755A   (revision 1.08)",
             "  Read offset correction: +30", "", "CD metadata:", "  Release:", "    Artist: Somebody",
             "    Title: Something", "", "TOC:"]
    start = 0
    for number, length in enumerate(sectors, 1):
        lines += [f"  {number}:", "    Start: 00:00:00", "    Length: 00:00:00", f"    Start sector: {start}",
                  f"    End sector: {start + length - 1}", ""]
        start += length
    lines += ["Tracks:"]
    for number, crc in enumerate(crcs, 1):
        lines += [f"  {number}:", f"    Filename: ./Somebody - Something/{number:02}. Somebody - Track.flac",
                  "    Peak level: 0.9", f"    Test CRC: {crc:08X}", f"    Copy CRC: {crc:08X}",
                  "    AccurateRip v1:", "      Result: Track not present in AccurateRip database",
                  "    AccurateRip v2:", "      Result: Track not present in AccurateRip database",
                  "    Status: Copy OK", ""]
    lines += ["Conclusive status report:", "  AccurateRip summary: None of the tracks are present in the AccurateRip "
              "database", "  Health Status: No errors occurred", "  EOF: End of status report", "",
              "SHA-256 hash: " + "0" * 64]
    return ("\n".join(lines) + "\n").encode()


def rubyripper_log(crcs, sectors):
    """A Rubyripper log, as its logger lays one out: a CRC for each trial, and the last track's put right."""
    lines = ["Rubyripper version 0.8.0", "Website: https://github.com/bleskodev/rubyripper", "",
             "Rubyripper extraction logfile from:", "Sat 14 Feb 2026 10:11:12 AM UTC", "", "Somebody / Something", "",
             "TOC of the extracted CD", "", "     Track |   Start  |  Length  | Start sector | End sector ",
             "    " + "-" * 57]
    start = 0
    for number, length in enumerate(sectors, 1):
        lines.append(f"       {number:2}  | 00:00.00 | 00:00.00 |    {start:6}    |   {start + length - 1:6}   ")
        start += length
    lines.append("")
    for number, crc in enumerate(crcs, 1):
        lines += [f"Track {number:2}", "", f"     File name /music/Somebody/Something/{number:02} - Track.flac", "",
                  "     Trial 1: 30 seconds (6.40x)", "", "     Peak level 98.0 %"]
        if number == len(crcs):
            lines += ["     Trial 1 (Copy) CRC 11111111", "     Trial 2 (Test) CRC 22222222",
                      f"     Corrected CRC {crc:08X}"]
        else:
            lines += [f"     Trial 1 (Copy) CRC {crc:08X}", f"     Trial 2 (Test) CRC {crc:08X}"]
        lines += ["     Copy OK", "", "     Copy MD5: " + "0" * 32, ""]
    lines += ["There were errors which required correction"]
    return ("\n".join(lines) + "\n").encode()


def rubyripper_old_log(count):
    """Rubyripper 0.5's log, which kept no CRC: only an MD5 of each WAV file."""
    lines = ["This log is created by Rubyripper, version 0.5.2", "Website: http://code.google.com/p/rubyripper", "",
             "STATUS", ""]
    for number in range(1, count + 1):
        lines += [f"Starting to rip track {number}, trial #1", f"Starting to rip track {number}, trial #2",
                  "Every chunk matched 2 times :)", "MD5 sum: " + "0" * 32, ""]
    return ("\r\n".join(lines) + "\r\n").encode()


def toc_table(sectors):
    lines = ["TOC of the extracted CD", "", "     Track |   Start  |  Length  | Start sector | End sector ",
             "    " + "-" * 57]
    start = 0
    for number, length in enumerate(sectors, 1):
        lines.append(f"{number:9}  |  0:00.00 |  0:00.00 |  {start:8}    | {start + length - 1:8}   ")
        start += length
    return lines


def cueripper_log(crcs, sectors, own=False):
    """CUERipper's log, in EAC's layout as it writes by default, or in its own."""
    if own:
        lines = ["CUERipper v2.2.6 Copyright (C) 2008-2025 Grigory Chudov", "Extraction logfile from : 14/02/2026",
                 "AccurateRip             : disk not present in database", "", *toc_table(sectors), "",
                 "Destination files", *[f"    C:\\Music\\{n:02}. Track.flac" for n in range(1, len(crcs) + 1)], "",
                 "AccurateRip summary", "", "[AccurateRip ID: 00000001-00000002-03000003] disk not present in database.",
                 "", "Track Peak [ CRC32  ] [W/O NULL] ", " --  98.0 [00000000] [00000000]           "]
        lines += [f" {n:02}  98.0 [{crc:08X}] [0BADF00D]           " for n, crc in enumerate(crcs, 1)]
        lines += ["", "End of status report"]
        return ("\r\n".join(lines) + "\r\n").encode()
    lines = ["CUERipper v2.2.6 Copyright (C) 2008-2025 Grigory Chudov", "",
             "EAC extraction logfile from 14. February 2026, 10:11", "", "Somebody / Something", "",
             "Used drive  : PLEXTOR DVDR   PX-755A   Adapter: 1  ID: 0", "", *toc_table(sectors), ""]
    for number, crc in enumerate(crcs, 1):
        lines += [f"Track {number:2}", "", f"     Filename C:\\Music\\{number:02}. Track.wav", "",
                  "     Peak level 98.0 %", "     Track quality 100.0 %", f"     Test CRC {crc:08X}",
                  f"     Copy CRC {crc:08X}", "     Track not present in AccurateRip database", "     Copy OK", ""]
    lines += ["No errors occurred", "", "End of status report"]
    return ("\r\n".join(lines) + "\r\n").encode()


def ffmpeg_encode(samples, path, codec):
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "s16le", "-ar", "44100", "-ac", "2", "-i", "-",
                    "-c:a", codec, str(path)], input=samples, check=True)


def mac_encode(samples, path):
    wav(samples, path.with_suffix(".wav"))
    subprocess.run(["mac", str(path.with_suffix(".wav")), str(path), "-c2000"], capture_output=True, check=True)
    path.with_suffix(".wav").unlink()


def test_other_rippers(work, source):
    print("CUERipper's, whipper's and Rubyripper's logs, and tracks in ALAC, AIFF, WavPack and Monkey's Audio")
    folder = work / "rippers"
    folder.mkdir()
    audio = [pcm(path) for path in flacs(source)[:3]]
    crcs = [zlib.crc32(samples) for samples in audio]
    sectors = [len(samples) // 2352 for samples in audio]
    for number, samples in enumerate(audio, 1):
        encode(samples, folder / f"{number:02}. Track.flac")
    made = [("whipper.log", whipper_log(crcs, sectors), "whipper 0.10.0"),
            ("rubyripper.log", rubyripper_log(crcs, sectors), "Rubyripper 0.8.0"),
            ("cueripper.log", cueripper_log(crcs, sectors), "CUERipper v2.2.6"),
            ("cueripper own.log", cueripper_log(crcs, sectors, own=True), "CUERipper v2.2.6")]
    for name, text, ripper in made:
        (folder / name).write_bytes(text)
        result = logs(work, folder)
        check(f"{ripper}'s log ({name}) proves every track",
              result.returncode == 0 and f"{ripper}, {len(audio)} tracks: all bit for bit as ripped" in result.stdout,
              result.stdout[-700:])
        (folder / name).unlink()
    (folder / "rubyripper.log").write_bytes(rubyripper_old_log(len(audio)))
    result = logs(work, folder)
    check("Rubyripper 0.5's log, with no CRC, is read, and its tracks can't be proved",
          result.returncode == 0 and f"{len(audio)} can't be proved" in result.stdout
          and "Rubyripper 0.5.2" in result.stdout, result.stdout[-700:])
    (folder / "rubyripper.log").unlink()
    (folder / "whipper.log").write_bytes(whipper_log(crcs, sectors))
    for path in flacs(folder):
        path.unlink()
    kinds = [("m4a", "alac"), ("wv", "wavpack"), ("aiff", "pcm_s16be")]
    for number, (samples, (extension, codec)) in enumerate(zip(audio, kinds), 1):
        ffmpeg_encode(samples, folder / f"{number:02}. Track.{extension}", codec)
    before = stamps(folder)
    result = logs(work, folder, verbose=True)
    check("tracks in ALAC, WavPack and AIFF are each bit for bit as ripped",
          result.returncode == 0 and f"whipper 0.10.0, {len(audio)} tracks: all bit for bit as ripped"
          in result.stdout and "Decoding ALAC, AIFF, WavPack, Monkey's Audio and TAK files with" in result.stdout,
          result.stdout[-700:])
    check("nothing is written", stamps(folder) == before)
    if shutil.which("mac"):
        (folder / "01. Track.m4a").unlink()
        mac_encode(audio[0], folder / "01. Track.ape")
        result = logs(work, folder)
        check("so is one in Monkey's Audio", result.returncode == 0 and "all bit for bit as ripped" in result.stdout,
              result.stdout[-700:])
    else:
        print("  skip  Monkey's Audio: `mac` isn't installed")
    changed = bytearray(audio[1])
    changed[len(changed) // 2] ^= 1
    ffmpeg_encode(bytes(changed), folder / "02. Track.wv", "wavpack")
    result = logs(work, folder)
    check("one sample changed in the WavPack, it differs from the rip, and the run fails",
          result.returncode == 1 and "differ from the rip" in result.stdout, result.stdout[-700:])
    ffmpeg_encode(audio[1], folder / "02. Track.wv", "wavpack")
    ffmpeg_encode(audio[2], folder / "03. Track.m4a", "aac")
    (folder / "03. Track.aiff").unlink()
    result = logs(work, folder)
    check("an AAC copy is lossy, not the rip", "it's lossy" in result.stdout, result.stdout[-700:])


def inspect(work, *paths, cwd=None):
    env = dict(os.environ, XDG_CONFIG_HOME=str(work / "xdg/config"), XDG_STATE_HOME=str(work / "xdg/state"),
               XDG_CACHE_HOME=str(work / "xdg/cache"))
    return subprocess.run([DRAUDIO, "inspect", "--jobs", "4", *map(str, paths)], capture_output=True, text=True,
                          env=env, cwd=cwd)


def reports(output):
    """Each file's lines in inspect's output, by its name."""
    found, current = {}, None
    for line in output.split("\n"):
        if line.startswith("/"):
            current = Path(line).name
            found[current] = []
        elif line.startswith("    ") and current:
            found[current].append(line.strip())
    return found


def test_inspect(work, source):
    print("draudio inspect says what the rip log beside each file says of it")
    folder = copy(source, work / "inspected")
    files = flacs(folder)
    before = stamps(folder)
    result = inspect(work, folder)
    said = reports(result.stdout)
    proved = [name for name, lines in said.items()
              if any(line.startswith("Rip log: bit for bit as ripped, track ") for line in lines)]
    check("every file is bit for bit as ripped, with its track and ripper",
          result.returncode == 0 and len(proved) == len(files)
          and "of dBpoweramp Release 17's rip" in result.stdout, result.stdout[-900:])
    check("nothing is written", stamps(folder) == before)
    changed = bytearray(pcm(files[1]))
    changed[len(changed) // 2] ^= 1
    encode(bytes(changed), files[1])
    result = inspect(work, files[1])
    lines = reports(result.stdout).get(files[1].name, [])
    check("one file inspected alone is still compared with its whole folder, and isn't the rip",
          any(line.startswith("Rip log: not the rip: track 2 of") for line in lines), result.stdout[-900:])
    alone = work / "no log"
    alone.mkdir()
    shutil.copy(files[0], alone / files[0].name)
    result = inspect(work, alone)
    check("a file with no log beside it gets no rip log line",
          result.returncode == 0 and "Rip log" not in result.stdout and files[0].name in result.stdout,
          result.stdout[-600:])

    # Picard's folders, in a library that's one flat folder: both discs' logs are in disc 1's, and
    # beside them are an album with a log of its own and a folder that can't be read.
    library = work / "one folder"
    library.mkdir()
    disc1, disc2 = library / "Far Shore CD1", library / "Far Shore CD2"
    copy(source, disc2)
    disc1.mkdir()
    for path in disc2.iterdir():
        if path.suffix != ".flac":
            path.rename(disc1 / path.name)
    encode(pcm(files[0])[:588 * 4 * 500], disc1 / "01. Something.flac")
    for disc, folder in ((1, disc1), (2, disc2)):
        for path in flacs(folder):
            tags = mutagen.File(path)
            tags["ALBUM"], tags["DISCNUMBER"] = "Far Shore", f"{disc}/2"
            tags["MUSICBRAINZ_ALBUMID"] = "0a1b2c3d-0000-4000-8000-00000000f5e1"
            tags.save()
    copy(source, library / "Another")
    single = library / "Single"
    single.mkdir()
    encode(pcm(files[0]), single / "01. Alone.flac")
    closed = library / "closed"
    closed.mkdir()
    closed.chmod(0)
    try:
        result = inspect(work, disc2)
        check("a disc whose log is in the disc beside it is proved by it", result.returncode == 0
              and result.stdout.count("Rip log: bit for bit as ripped, track ") == len(flacs(disc2)),
              result.stdout[-900:] + result.stderr)
        result = inspect(work, single)
        check("an album with no log is left at that, whatever is beside it", result.returncode == 0
              and "rip log" not in (result.stdout + result.stderr).lower(), result.stdout[-600:] + result.stderr)
    finally:
        closed.chmod(0o700)
    # Paths as they're typed, from inside the album: its log is in a folder above them.
    album = work / "typed"
    album.mkdir()
    copy(source, album / "DISC 01")
    for path in (album / "DISC 01").iterdir():
        if path.suffix != ".flac":
            path.rename(album / path.name)
    first = flacs(album / "DISC 01")[0].name
    for where, typed in ((album, "DISC 01"), (album / "DISC 01", first), (album / "DISC 01", f"../DISC 01/{first}")):
        result = inspect(work, typed, cwd=where)
        check(f"a log above a path typed as {typed.replace(first, 'FILE')} is found",
              result.returncode == 0 and "Rip log: bit for bit as ripped, track 1 of" in result.stdout,
              result.stdout[-600:] + result.stderr)


def test_odd_names(work, source):
    print("Any name: escapes, a newline and bytes that aren't text, in the folder and the files")
    odd = os.fsdecode(b"\x1b[31mred\nline \xff\xfe \xe6\x97\xa5")
    folder = copy(source, work / odd)
    for index, path in enumerate(flacs(folder)):
        path.rename(folder / os.fsdecode(b"%02d \x1b]0;title\x07 \xc3(" % index + b".flac"))
    result = logs(work, folder, verbose=True)
    check("still bit for bit as ripped", result.returncode == 0 and "all bit for bit as ripped" in result.stdout,
          result.stdout[-600:])
    check("no escape or raw newline reaches the terminal",
          "\x1b" not in result.stdout and "\x07" not in result.stdout
          and all(line.startswith(("Decoding", "1 folder", "/", "    ", "Of the rips")) or not line
                  for line in result.stdout.split("\n")), result.stdout[-600:])


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    testdata, work = Path(sys.argv[1]).resolve(), fresh(Path(sys.argv[2]).resolve())
    root, albums = test_albums(testdata)
    eac = copy(root / albums["eac_rip"], work / "eac")
    dbpa = copy(root / albums["dbpoweramp_rip"], work / "dbpa")
    test_as_they_are(work, eac, dbpa)
    test_renamed_retagged_reencoded(work, eac)
    test_changes(work, eac)
    test_logs_copied_about(work, eac)
    test_image(work, dbpa)
    test_uncut_image(work, dbpa)
    test_old_logs(work, dbpa)
    test_beside_and_ranges(work, dbpa)
    test_junk_after_audio(work, dbpa)
    test_other_rippers(work, dbpa)
    test_inspect(work, dbpa)
    test_odd_names(work, dbpa)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
