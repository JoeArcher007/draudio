#!/usr/bin/env python3
"""Proves `draudio compare` against copies whose differences are known, because they're made
here. Copies of an album's first tracks are encoded again in every lossless format compare reads,
padded to 24 bits, shifted, cut elsewhere, put in another order, given silence between tracks, an
extra track, a track twice and the album twice, another level, a damaged stretch and one changed
sample, and tracks of nothing but silence, and each has to come out as what it is, to the sample. Lossy, damaged and mismatched files have to be left out with their
reasons, odd names have to reach the terminal safely, and nothing compared may change.

    compare_check.py TESTDATA WORK

TESTDATA is the test data folder, whose draudio-tests.toml names a folder of 16-bit stereo FLACs
at 44.1 kHz (`flac_album`, at least five tracks), and whose packed/ holds FFmpeg's samples of
Monkey's Audio and TAK. Nothing is written outside WORK, which is deleted before and after. Build
first with `cargo build --release`.
"""

import hashlib
import os
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from workdir import draudio, fresh, test_albums

DRAUDIO = draudio()
RAW = ["--force-raw-format", "--endian=little", "--sign=signed"]
FRAME = 4
TRACKS = 4

failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}")
    if not ok:
        failures.append(name)
        if detail:
            print(f"        {str(detail)[:2000]}")


def pcm(path):
    return subprocess.run(["flac", "-s", "-d", "-c", *RAW, str(path)], capture_output=True, check=True).stdout


def encode(samples, path, bits=16):
    subprocess.run(["flac", "-s", "-f", "-5", *RAW, "--channels=2", f"--bps={bits}", "--sample-rate=44100",
                    "-o", str(path), "-"], input=samples, check=True)


def padded(samples):
    """16-bit samples as 24-bit ones, each a byte of zeros below the same 16 bits."""
    out = bytearray(len(samples) // 2 * 3)
    out[1::3] = samples[0::2]
    out[2::3] = samples[1::2]
    return bytes(out)


def wav(samples, path):
    header = (b"RIFF" + (36 + len(samples)).to_bytes(4, "little") + b"WAVEfmt " + (16).to_bytes(4, "little")
              + (1).to_bytes(2, "little") + (2).to_bytes(2, "little") + (44100).to_bytes(4, "little")
              + (44100 * 4).to_bytes(4, "little") + (4).to_bytes(2, "little") + (16).to_bytes(2, "little")
              + b"data" + len(samples).to_bytes(4, "little"))
    path.write_bytes(header + samples)


def ffmpeg(source, target, *args):
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-y", "-i", str(source), "-map", "0:a", *args,
                    str(target)], check=True)


def id3(artist):
    """An ID3v2.3 tag of one TPE1 frame, as a tagger puts before an MPEG stream."""
    body = b"\0" + artist
    frame = b"TPE1" + len(body).to_bytes(4, "big") + b"\0\0" + body
    size = len(frame)
    syncsafe = bytes([(size >> 21) & 0x7f, (size >> 14) & 0x7f, (size >> 7) & 0x7f, size & 0x7f])
    return b"ID3\x03\0\0" + syncsafe + frame


def encoders():
    listed = subprocess.run(["ffmpeg", "-hide_banner", "-encoders"], capture_output=True, text=True).stdout
    return {line.split()[1] for line in listed.splitlines() if len(line.split()) > 1}


def streaminfo(path):
    info = path.read_bytes()[8:42]
    rate = int.from_bytes(info[10:13], "big") >> 4
    channels = ((info[12] >> 1) & 7) + 1
    bits = (((info[12] & 1) << 4) | (info[13] >> 4)) + 1
    return rate, channels, bits


def stamps(folder):
    return {p: (p.stat().st_size, p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).hexdigest())
            for p in sorted(folder.rglob("*")) if p.is_file()}


class Compare:
    def __init__(self, work):
        self.env = dict(os.environ, XDG_CONFIG_HOME=str(work / "xdg/config"),
                        XDG_STATE_HOME=str(work / "xdg/state"), XDG_CACHE_HOME=str(work / "xdg/cache"))

    def __call__(self, a, b, verbose=False):
        args = [DRAUDIO, "compare", *(["-v"] if verbose else []), str(a), str(b)]
        return subprocess.run(args, capture_output=True, text=True, env=self.env)


def lines_with(text, *parts):
    return [line for line in text.splitlines() if all(part in line for part in parts)]


def make_cases(cases, tracks, extra, packed, have):
    """Every copy the checks compare, made before any is compared, so that the checks can prove
    none of them changed."""
    names = [track.stem for track in tracks]
    samples = [pcm(track) for track in tracks]
    joined = b"".join(samples)
    cuts = [0]
    for part in samples:
        cuts.append(cuts[-1] + len(part) // FRAME)

    def folder(name):
        path = cases / name
        path.mkdir()
        return path

    a = folder("a")
    for track in tracks:
        shutil.copy2(track, a / track.name)
    renamed = folder("renamed")
    for index, part in enumerate(samples):
        encode(part, renamed / f"Track {index + 1}.flac")
    for kind, extension, args in [("alac", "m4a", ["-c:a", "alac"]), ("aiff", "aiff", ["-c:a", "pcm_s16be"]),
                                  ("aifc", "aifc", ["-c:a", "pcm_s16le", "-f", "aiff"]),
                                  ("wavpack", "wv", ["-c:a", "wavpack"])]:
        target = folder(kind)
        for track in tracks:
            ffmpeg(track, target / f"{track.stem}.{extension}", *args)
    target = folder("wav")
    for name, part in zip(names, samples):
        wav(part, target / f"{name}.wav")
    flac24 = folder("flac24")
    for name, part in zip(names, samples):
        encode(padded(part), flac24 / f"{name}.flac", bits=24)
    for kind, extension, args in [("alac24", "m4a", ["-c:a", "alac"]), ("wav24", "wav", ["-c:a", "pcm_s24le"])]:
        target = folder(kind)
        for track in sorted(flac24.iterdir()):
            ffmpeg(track, target / f"{track.stem}.{extension}", *args)

    # B is A a little later, as another drive's read offset gives it, cut where A is.
    shifted = folder("shifted")
    later = bytes(SHIFT * FRAME) + joined
    for index, name in enumerate(names):
        end = cuts[index + 1] if index + 1 < len(names) else len(later) // FRAME
        encode(later[cuts[index] * FRAME:end * FRAME], shifted / f"{name}.flac")
    # The same audio cut elsewhere: the first cut 3 CD frames later, the second 5 earlier, and the
    # last two tracks one file.
    recut = folder("recut")
    moved = [0, cuts[1] + 1764, cuts[2] - 2940, cuts[-1]]
    for index in range(3):
        encode(joined[moved[index] * FRAME:moved[index + 1] * FRAME], recut / f"{names[index]}.flac")
    # Two seconds of silence after every track but the last.
    gaps = folder("gaps")
    for index, (name, part) in enumerate(zip(names, samples)):
        encode(part + (bytes(GAP * FRAME) if index < len(names) - 1 else b""), gaps / f"{name}.flac")
    # The same tracks, named so that they play in another order.
    order = folder("order")
    for place, index in enumerate([2, 0, 3, 1]):
        shutil.copy2(tracks[index], order / f"{place + 1} {names[index]}.flac")
    # One more track.
    more = folder("extra")
    for track in [*tracks, extra]:
        shutil.copy2(track, more / track.name)
    # The second track twice, the copy last; and the album twice, as FLAC and as WAV.
    again = folder("twice in a")
    for track in tracks:
        shutil.copy2(track, again / track.name)
    shutil.copy2(tracks[1], again / "zz again.flac")
    twice = folder("twice")
    (twice / "FLAC").mkdir()
    (twice / "WAV").mkdir()
    for name, track, part in zip(names, tracks, samples):
        shutil.copy2(track, twice / "FLAC" / track.name)
        wav(part, twice / "WAV" / f"{name}.wav")
    # Nothing but silence, five seconds of it, and seven.
    silent = folder("silent")
    encode(bytes(5 * 44100 * FRAME), silent / "quiet.flac")
    wav(bytes(5 * 44100 * FRAME), silent / "quiet.wav")
    wav(bytes(7 * 44100 * FRAME), silent / "longer.wav")
    # A track made 24 bits, a little quieter, and that rounded to 16 bits again.
    bits = folder("bits")
    ffmpeg(tracks[0], bits / "24.flac", "-af", "volume=0.999", "-c:a", "flac", "-sample_fmt", "s32",
           "-bits_per_raw_sample", "24")
    ffmpeg(bits / "24.flac", bits / "16.flac", "-c:a", "flac", "-sample_fmt", "s16")
    # Another level: 2 dB down every track, and then each track down by another amount.
    quieter = folder("quieter")
    remastered = folder("remastered")
    for index, track in enumerate(tracks):
        ffmpeg(track, quieter / track.name, "-af", "volume=-2dB", "-c:a", "flac", "-sample_fmt", "s16")
        ffmpeg(track, remastered / track.name, "-af", f"volume=-{index + 1}dB", "-c:a", "flac",
               "-sample_fmt", "s16")
    # A stretch of the second track damaged, and one sample of the third changed.
    damaged = folder("damaged")
    one = folder("one sample")
    for index, (track, part) in enumerate(zip(tracks, samples)):
        spoilt = bytearray(part)
        if index == 1:
            for frame in range(DAMAGE, DAMAGE + 1000):
                spoilt[frame * FRAME] ^= 1
        encode(bytes(spoilt), damaged / track.name)
        changed = bytearray(part)
        if index == 2:
            changed[ONE * FRAME + 2] ^= 1
        encode(bytes(changed), one / track.name)
    # Another rate: all of it, and then one file of it.
    rate = folder("48k")
    mixed = folder("mixed rates")
    for index, track in enumerate(tracks):
        ffmpeg(track, rate / track.name, "-ar", "48000", "-c:a", "flac", "-sample_fmt", "s16")
        if index == 1:
            shutil.copy2(rate / track.name, mixed / track.name)
        else:
            shutil.copy2(track, mixed / track.name)
    # Lossy files where tracks were, and a file cut short.
    lossy = folder("lossy")
    short = folder("truncated")
    for index, track in enumerate(tracks):
        if index == 1:
            ffmpeg(track, lossy / f"{track.stem}.m4a", "-c:a", "aac", "-b:a", "256k")
        elif index == 2 and "libmp3lame" in have:
            ffmpeg(track, lossy / f"{track.stem}.mp3", "-c:a", "libmp3lame", "-b:a", "320k")
        else:
            shutil.copy2(track, lossy / track.name)
        data = track.read_bytes()
        (short / track.name).write_bytes(data[:len(data) // 2] if index == 1 else data)
    # An ALAC whose sample table says its last packet is longer than it is, with no edit list, as
    # iTunes writes them: its header's length is the one to hold it to.
    lying = folder("alac header")
    for index, track in enumerate(tracks):
        source = cases / "alac" / f"{track.stem}.m4a"
        data = bytearray(source.read_bytes())
        if index == 1:
            at = data.find(b"edts")
            if at > 0:
                data[at:at + 4] = b"free"
            stts = data.find(b"stts")
            runs = struct.unpack(">I", data[stts + 8:stts + 12])[0]
            last = stts + 12 + 8 * (runs - 1) + 4
            ticks = struct.unpack(">I", data[last:last + 4])[0]
            data[last:last + 4] = struct.pack(">I", 4096 if ticks != 4096 else 2048)
        (lying / source.name).write_bytes(data)
    # A hidden folder, which isn't looked in.
    hidden = folder("hidden")
    for track in tracks:
        shutil.copy2(track, hidden / track.name)
    (hidden / ".extra").mkdir()
    shutil.copy2(extra, hidden / ".extra" / extra.name)
    folder("empty")
    # Any name: escapes, a newline and bytes that aren't text, in the folder and the files.
    odd = cases / os.fsdecode(b"\x1b[31mred\nline \xff\xfe \xe6\x97\xa5")
    odd.mkdir()
    for index, track in enumerate(tracks):
        shutil.copy2(track, odd / os.fsdecode(b"%02d \x1b]0;title\x07 \xc3(.flac" % index))
    # High resolution: a track at 96 kHz and 24 bits, as FLAC and as ALAC.
    high = folder("96k")
    ffmpeg(tracks[0], high / "high.flac", "-ar", "96000", "-c:a", "flac", "-sample_fmt", "s32",
           "-bits_per_raw_sample", "24")
    high_alac = folder("96k alac")
    ffmpeg(high / "high.flac", high_alac / "high.m4a", "-c:a", "alac")
    # Lossy copies, with FFmpeg's own encoders, which every build has: AAC, the same packets
    # tagged again in a new container, joined into one file, short a track, and encoded again;
    # and MP2, tagged with ID3 after.
    aac = folder("aac")
    for track in tracks:
        ffmpeg(track, aac / f"{track.stem}.m4a", "-c:a", "aac", "-b:a", "160k")
    retagged, short, again = folder("aac retagged"), folder("aac short"), folder("aac again")
    for index, track in enumerate(sorted(aac.iterdir())):
        ffmpeg(track, retagged / f"{track.stem}.mp4", "-c", "copy", "-metadata", "title=Another Title")
        if index != 1:
            shutil.copy2(track, short / track.name)
    for track in tracks:
        ffmpeg(track, again / f"{track.stem}.m4a", "-c:a", "aac", "-b:a", "128k")
    joined = folder("aac joined")
    listing = cases / "aac joined.txt"
    listing.write_text("".join(f"file '{path}'\n" for path in sorted(aac.iterdir())))
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-f", "concat", "-safe", "0", "-i", str(listing), "-c", "copy",
                    str(joined / "Whole Album.m4a")], check=True)
    listing.unlink()
    mp2, tagged = folder("mp2"), folder("mp2 tagged")
    for track in tracks:
        ffmpeg(track, mp2 / f"{track.stem}.mp2", "-c:a", "mp2", "-b:a", "192k")
        (tagged / f"{track.stem}.mp2").write_bytes(id3(b"Paper Lanterns") + (mp2 / f"{track.stem}.mp2").read_bytes()
                                                    + b"TAG" + b"Paper Lanterns".ljust(125, b"\0"))
    # Monkey's Audio and TAK, against FLACs of what FFmpeg decodes them to.
    unpacked = folder("unpacked")
    for name in ["luckynight.ape", "luckynight-partial.tak"]:
        ffmpeg(packed / name, unpacked / f"{name}.flac", "-c:a", "flac")
    # FLAC in an Ogg: lossless, and two encodes of the same samples have different packets.
    for name, level in [("ogg flac", "0"), ("ogg flac again", "8")]:
        ffmpeg(a / tracks[0].name, folder(name) / "01.oga", "-c:a", "flac", "-compression_level", level)
    # An ALAC in fragments says no length in its header.
    ffmpeg(a / tracks[0].name, folder("fragments") / "01.m4a", "-c:a", "alac", "-movflags",
           "frag_keyframe+empty_moov")
    return names


SHIFT = 1234
GAP = 88_200
DAMAGE = 100_000
ONE = 200_000


def test_same_audio(compare, cases, names):
    print("The same audio in every lossless format, and padded to 24 bits, is bit for bit")
    for kind, says in [("renamed", "FLAC, 16-bit"), ("alac", "ALAC, 16-bit"), ("aiff", "AIFF, 16-bit"),
                       ("aifc", "AIFF, 16-bit"), ("wav", "WAV, 16-bit"), ("wavpack", "WavPack, 16-bit"),
                       ("flac24", "FLAC, 24-bit"), ("alac24", "ALAC, 24-bit"), ("wav24", "WAV, 24-bit")]:
        result = compare(cases / "a", cases / kind)
        check(f"{kind}: bit for bit", result.returncode == 0 and "\nBit for bit: every file of A" in result.stdout
              and f"{len(names)} files, {says} stereo at 44.1 kHz" in result.stdout, result.stdout + result.stderr)
    result = compare(cases / "a", cases / "alac", verbose=True)
    check("-v pairs each file with its copy", all(
        lines_with(result.stdout, f"{name}.flac: bit for bit {name}.m4a") for name in names), result.stdout)
    result = compare(cases / "96k", cases / "96k alac")
    check("96 kHz and 24 bits, as FLAC and ALAC, bit for bit", result.returncode == 0
          and "Bit for bit" in result.stdout and "24-bit stereo at 96 kHz" in result.stdout, result.stdout)
    result = compare(cases / "unpacked" / "luckynight.ape.flac", Path(PACKED) / "luckynight.ape")
    check("Monkey's Audio, bit for bit", result.returncode == 0 and "Bit for bit" in result.stdout
          and "Monkey's Audio" in result.stdout, result.stdout + result.stderr)
    result = compare(Path(PACKED) / "luckynight-partial.tak", cases / "unpacked" / "luckynight-partial.tak.flac")
    check("TAK, bit for bit", result.returncode == 0 and "Bit for bit" in result.stdout
          and "1 file, TAK" in result.stdout, result.stdout + result.stderr)
    result = compare(Path(PACKED) / "luckynight.ape", Path(PACKED) / "luckynight-partial.tak", verbose=True)
    check("a cut of a song is found in it", result.returncode == 1
          and "All of B's audio is in A, and A has 0:50.980 more" in result.stdout
          and "luckynight.ape: 418,950 samples (9.500 s) of its 1:00.480 is in B" in result.stdout, result.stdout)
    result = compare(cases / "a" / f"{names[0]}.flac", cases / "alac" / f"{names[0]}.m4a")
    check("a file and a file", result.returncode == 0 and "Bit for bit" in result.stdout, result.stdout)
    result = compare(cases / "a" / f"{names[1]}.flac", cases / "alac", verbose=True)
    check("a file in a folder", result.returncode == 1 and "All of A's audio is in B" in result.stdout
          and lines_with(result.stdout, f"{names[1]}.flac: bit for bit {names[1]}.m4a"), result.stdout)


def test_laid_out_differently(compare, cases, names):
    print("The same audio laid out differently is the same, and says how, to the sample")
    result = compare(cases / "a", cases / "shifted")
    check("shifted: the same, by how much, and the silence it took", result.returncode == 0
          and "\nThe same audio: every sample of each is in the other" in result.stdout
          and "B's audio is 1,234 samples (27.98 ms) later than A's" in result.stdout
          and lines_with(result.stdout, "Only B has 1,234 samples (27.98 ms) of silence, in", names[0]),
          result.stdout)
    result = compare(cases / "a", cases / "recut", verbose=True)
    check("cut elsewhere: the same", result.returncode == 0 and "The same audio" in result.stdout
          and "cut elsewhere" in result.stdout, result.stdout)
    check("and where each cut went", lines_with(
        result.stdout, f"{names[0]}.flac: in {names[0]}.flac, which ends 1,764 samples (3 CD frames, 40.00 ms) later")
        and lines_with(result.stdout, f"{names[1]}.flac: in {names[1]}.flac, which starts 1,764 samples "
                       "(3 CD frames, 40.00 ms) later and ends 2,940 samples (5 CD frames, 66.67 ms) earlier")
        and lines_with(result.stdout, f"{names[3]}.flac: in {names[2]}.flac, which starts"), result.stdout)
    result = compare(cases / "a", cases / "gaps")
    check("silence between tracks: the same, and where", result.returncode == 0 and "The same audio" in result.stdout
          and "Only B has, in 3 stretches:" in result.stdout
          and result.stdout.count("88,200 samples (150 CD frames, 2.000 s) of silence, in") == 3, result.stdout)
    result = compare(cases / "a", cases / "order")
    check("another order: the same, and says so", result.returncode == 0 and "The same audio" in result.stdout
          and "B has them in another order" in result.stdout, result.stdout)


def test_differences(compare, cases, names):
    print("Audio that isn't the same is found to the sample, and where it is")
    result = compare(cases / "a", cases / "extra")
    check("B with a track more", result.returncode == 1 and "All of A's audio is in B, and B has" in result.stdout,
          result.stdout)
    result = compare(cases / "extra", cases / "a")
    check("A with a track more", result.returncode == 1 and "All of B's audio is in A, and A has" in result.stdout,
          result.stdout)
    result = compare(cases / "a", cases / "damaged")
    check("a damaged stretch: 1,000 samples, both ways", result.returncode == 1
          and "Partly the same: all but 1,000 samples (22.68 ms) of A's audio is in B, and all but 1,000 samples "
          "(22.68 ms) of B's is in A" in result.stdout, result.stdout)
    check("and where it is", lines_with(result.stdout, "Only A has 1,000 samples (22.68 ms), in",
                                        f"{names[1]}.flac 0:02.268–0:02.290")
          and lines_with(result.stdout, "Only B has 1,000 samples (22.68 ms), in", f"{names[1]}.flac 0:02.268"),
          result.stdout)
    result = compare(cases / "a", cases / "one sample", verbose=True)
    check("one sample changed", result.returncode == 1
          and "all but 1 sample (0.02 ms) of A's audio is in B" in result.stdout
          and lines_with(result.stdout, "Only A has 1 sample (0.02 ms), in", f"{names[2]}.flac 0:04.535")
          and lines_with(result.stdout, f"{names[0]}.flac: bit for bit {names[0]}.flac"), result.stdout)


def test_again(compare, cases, names):
    print("Audio one side has more often than the other is more, and is said to be there again")
    result = compare(cases / "twice in a", cases / "a")
    check("A with a track twice: A has more", result.returncode == 1
          and "All of B's audio is in A, and A has" in result.stdout
          and lines_with(result.stdout, "A has some of B's audio again:", "all of zz again.flac")
          and "Only A has" not in result.stdout, result.stdout)
    result = compare(cases / "a", cases / "twice in a")
    check("B with a track twice: B has more", result.returncode == 1
          and "All of A's audio is in B, and B has" in result.stdout
          and lines_with(result.stdout, "B has some of A's audio again:", "all of zz again.flac")
          and "Only B has" not in result.stdout, result.stdout)
    result = compare(cases / "a", cases / "twice", verbose=True)
    check("B with the album twice: each track is bit for bit its first copy", result.returncode == 1
          and "All of A's audio is in B, and B has" in result.stdout
          and "B has some of A's audio again" in result.stdout and "Only B has" not in result.stdout
          and all(lines_with(result.stdout, f"{name}.flac: bit for bit FLAC/{name}.flac") for name in names),
          result.stdout)
    result = compare(cases / "twice", cases / "a")
    check("A with the album twice: A has more", result.returncode == 1
          and "All of B's audio is in A, and A has" in result.stdout
          and lines_with(result.stdout, "A has some of B's audio again:", "all of WAV/")
          and "Only A has" not in result.stdout, result.stdout)


def test_silence(compare, cases, names):
    print("Silence is the same as silence, though it's never lined up by its hashes")
    silent = cases / "silent"
    result = compare(silent / "quiet.flac", silent / "quiet.wav")
    check("silence and its copy: bit for bit", result.returncode == 0 and "Bit for bit" in result.stdout,
          result.stdout)
    result = compare(silent / "quiet.flac", silent / "longer.wav")
    check("silence and longer silence: the same", result.returncode == 0 and "The same audio" in result.stdout
          and "Only B has 88,200 samples (150 CD frames, 2.000 s) of silence" in result.stdout, result.stdout)
    result = compare(silent / "quiet.flac", cases / "a" / f"{names[0]}.flac")
    check("silence and music: not the same, and says why", result.returncode == 1
          and "Not the same samples" in result.stdout and "A is nothing but silence" in result.stdout
          and "as long as" not in result.stdout, result.stdout)


def test_unlike(compare, cases):
    print("Copies with no samples alike are paired by length, and their levels only suggest why")
    result = compare(cases / "a", cases / "quieter")
    # The faintest samples, ±2 and under, round back to themselves 2 dB down, so a few may be alike.
    check("2 dB down: the same master at another level, as a guess", result.returncode == 1
          and ("Not the same samples: nothing in A is in B" in result.stdout
               or "That little can be alike without being a copy" in result.stdout)
          and "All 4 of A's files are as long as one of B's" in result.stdout
          and "B is 2.00 dB quieter, at its peak and on average alike" in result.stdout
          and "same master at another level" in result.stdout and "only a guess" in result.stdout, result.stdout)
    result = compare(cases / "a", cases / "remastered")
    check("each track another level: another master, as a guess", result.returncode == 1
          and "most likely another master" in result.stdout and "only a guess" in result.stdout, result.stdout)
    result = compare(cases / "bits" / "24.flac", cases / "bits" / "16.flac")
    check("24 bits and 16 as loud: the same master at another bit depth, as a guess", result.returncode == 1
          and "B is as loud as A, at its peak and on average" in result.stdout
          and "most likely the same master, at another bit depth" in result.stdout
          and "0.00 dB" not in result.stdout, result.stdout)
    result = compare(cases / "a", cases / "48k")
    check("another rate: none can be the same", result.returncode == 1
          and "A is 16-bit stereo at 44.1 kHz and B 16-bit stereo at 48 kHz, so none can be" in result.stdout,
          result.stdout)


def test_left_out(compare, cases, names, have):
    print("Files that can't be compared are left out with their reasons, and the exit says so")
    result = compare(cases / "a", cases / "mixed rates")
    check("a file at another rate", result.returncode == 2
          and lines_with(result.stdout, f"left out: {names[1]}.flac: it's 16-bit stereo at 48 kHz, where the first "
                         "file is 16-bit stereo at 44.1 kHz")
          and "1 file was left out, so this says nothing of it" in result.stdout, result.stdout)
    result = compare(cases / "a", cases / "lossy")
    check("lossy files", result.returncode == 2
          and lines_with(result.stdout, f"left out: {names[1]}.m4a: it isn't ALAC")
          and ("libmp3lame" not in have or lines_with(result.stdout, f"left out: {names[2]}.mp3: it's lossy")),
          result.stdout)
    result = compare(cases / "a", cases / "truncated")
    check("a file cut short", result.returncode == 2 and lines_with(result.stdout, f"left out: {names[1]}.flac: "),
          result.stdout)
    result = compare(cases / "a", cases / "alac header")
    check("an ALAC whose sample table says it's longer than it decodes to", result.returncode == 2
          and lines_with(result.stdout, f"left out: {names[1]}.m4a: it decodes to", "where its header says"),
          result.stdout)
    result = compare(cases / "a", cases / "hidden")
    check("a hidden folder isn't looked in", result.returncode == 0 and "Bit for bit" in result.stdout
          and lines_with(result.stdout, "hidden, so not looked in", ".extra"), result.stdout)
    result = compare(cases / "a", cases / "empty")
    check("nothing to compare", result.returncode == 2 and "Nothing to compare: B has no audio" in result.stdout,
          result.stdout)
    result = compare(cases / "a", cases / "not there")
    check("a path that isn't there", result.returncode == 2 and "no such file or folder" in result.stderr,
          result.stdout + result.stderr)


def test_lossy_packets(compare, cases, names):
    print("Lossy copies, packet for packet, with nothing decoded")
    result = compare(cases / "aac", cases / "aac retagged")
    check("AAC tagged again in another container: packet for packet", result.returncode == 0
          and "nothing is decoded" in result.stdout and "\nPacket for packet: A's encoded audio is B's" in result.stdout
          and f"{len(names)} files, AAC, lossy" in result.stdout, result.stdout + result.stderr)
    result = compare(cases / "aac", cases / "aac joined")
    check("the album joined into one file: packet for packet, cut into files elsewhere", result.returncode == 0
          and "Packet for packet" in result.stdout and "cut into files at other places" in result.stdout,
          result.stdout)
    result = compare(cases / "aac", cases / "aac short")
    check("a track short: all of B's packets are in A, and A has that track more", result.returncode == 1
          and "All of B's packets are in A, in the same order" in result.stdout
          and lines_with(result.stdout, "Only A has", f"all of {names[1]}.m4a"), result.stdout)
    result = compare(cases / "aac", cases / "aac again")
    check("encoded again: no packets alike", result.returncode == 1 and "No packets alike" in result.stdout,
          result.stdout)
    result = compare(cases / "mp2", cases / "mp2 tagged")
    check("MP2 given an ID3 tag: packet for packet", result.returncode == 0 and "Packet for packet" in result.stdout
          and "MP2, lossy" in result.stdout, result.stdout + result.stderr)
    result = compare(cases / "ogg flac", cases / "ogg flac again")
    check("FLAC in an Ogg isn't lossy, so it's left out, and nothing is said of it", result.returncode == 2
          and lines_with(result.stdout, "left out: 01.oga: it holds FLAC, which is lossless")
          and "No packets alike" not in result.stdout, result.stdout + result.stderr)
    result = compare(cases / "a" / f"{names[0]}.flac", cases / "fragments")
    check("a fragmented ALAC: bit for bit", result.returncode == 0 and "Bit for bit" in result.stdout,
          result.stdout + result.stderr)
    result = compare(cases / "a", cases / "aac")
    check("lossy against lossless is still nothing to compare", result.returncode == 2
          and "Nothing to compare: B has no audio" in result.stdout and "nothing is decoded" not in result.stdout,
          result.stdout)


def test_odd_names(compare, cases):
    print("Any name: escapes, a newline and bytes that aren't text, in the folder and the files")
    odd = next(path for path in cases.iterdir() if path.name.startswith("\x1b"))
    result = compare(odd, cases / "alac", verbose=True)
    check("still bit for bit", result.returncode == 0 and "Bit for bit" in result.stdout, result.stdout)
    check("no escape or raw newline reaches the terminal", "\x1b" not in result.stdout and "\x07" not in result.stdout
          and all(line.startswith(("Decoding", "A: ", "B: ", "   ", "Bit for bit")) or not line
                  for line in result.stdout.split("\n")), result.stdout)


def main():
    global PACKED
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    testdata, work = Path(sys.argv[1]).resolve(), fresh(Path(sys.argv[2]).resolve())
    root, albums = test_albums(testdata)
    PACKED = testdata / "packed"
    flacs = sorted((root / albums["flac_album"]).rglob("*.flac"))
    album = sorted(flacs[0].parent.glob("*.flac"))
    if len(album) < TRACKS + 1 or any(streaminfo(track) != (44100, 2, 16) for track in album[:TRACKS + 1]):
        sys.exit(f"flac_album needs a folder of at least {TRACKS + 1} 16-bit stereo FLACs at 44.1 kHz")
    have = encoders()
    if "libmp3lame" not in have:
        print("  (FFmpeg has no libmp3lame here, so no MP3 is made to be left out)")
    cases = work / "cases"
    cases.mkdir()
    names = make_cases(cases, album[:TRACKS], album[TRACKS], PACKED, have)
    before = {**stamps(cases), **stamps(PACKED)}
    compare = Compare(work)
    test_same_audio(compare, cases, names)
    test_laid_out_differently(compare, cases, names)
    test_differences(compare, cases, names)
    test_again(compare, cases, names)
    test_silence(compare, cases, names)
    test_unlike(compare, cases)
    test_left_out(compare, cases, names, have)
    test_lossy_packets(compare, cases, names)
    test_odd_names(compare, cases)
    print("Nothing compared was changed")
    check("every file as it was, and nothing new", {**stamps(cases), **stamps(PACKED)} == before)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


PACKED = None

if __name__ == "__main__":
    main()
