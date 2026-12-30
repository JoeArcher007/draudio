#!/usr/bin/env python3
"""Damages freshly encoded files of every decoded format, and checks what `draudio check` finds.

    decode_check.py FOLDER WORK [PACKED]
        encode audio from the FLACs in FOLDER into WORK, and damage it. Then the headers of a
        WavPack, and of FFmpeg's Monkey's Audio and TAK samples in PACKED (the test data's
        packed/) if it's given, are spoilt a byte at a time

Nothing a clean file does may count as damage, and damage a format can show has to be found. The
table also gives what `--fast` finds, to show what decoding adds. Build first with
`cargo build --release`.
"""

import concurrent.futures
import hashlib
import random
import shutil
import subprocess
import sys
from pathlib import Path

from workdir import draudio, fresh

DRAUDIO = draudio()
TRACKS = 8
SECONDS = 40

FORMATS = {
    "mp3": (".mp3", ["-c:a", "libmp3lame", "-b:a", "192k"]),
    "aac": (".m4a", ["-c:a", "aac", "-b:a", "192k"]),
    "alac": (".m4a", ["-c:a", "alac"]),
    "vorbis": (".ogg", ["-c:a", "libvorbis"]),
    "opus": (".opus", ["-c:a", "libopus"]),
    "wavpack": (".wv", ["-c:a", "wavpack"]),
    # Made from FFmpeg's WAV by the reference encoders: Monkey's Audio has no other, and WavPack's
    # own, which made most WavPack there is, writes blocks whose damage FFmpeg only knows by their
    # checksums.
    "wavpack-ref": (".wv", ("wavpack", "-q", "-hh")),
    "ape": (".ape", ("mac", "-c2000")),
}
# What has to be found every time. The rest depends on where the damage lands, so it's only shown.
SINGLE_BIT = {"mp3", "vorbis", "opus", "wavpack", "wavpack-ref", "ape"}


def flip(data, start, rng):
    data[rng.randrange(start, len(data))] ^= 1 << rng.randrange(8)


def flips(data, start, rng):
    for _ in range(20):
        flip(data, start, rng)


def one_bit_inside(data, start, rng):
    """The lowest bit of the byte halfway into the audio: no structure shows it, only a checksum."""
    data[start + (len(data) - start) // 2] ^= 1


def bad_sector(data, start, rng):
    at = rng.randrange(start, len(data) - 4096)
    data[at:at + 4096] = bytes(4096)


def overwritten(data, start, rng):
    length = (len(data) - start) // 8
    at = rng.randrange(start, len(data) - length)
    data[at:at + length] = rng.randbytes(length)


def cut_off(data, start, rng):
    del data[start + (len(data) - start) * 6 // 10:]


DAMAGE = [flip, flips, one_bit_inside, bad_sector, overwritten, cut_off]


def encode(source, target, options):
    if isinstance(options, tuple):
        wav = target.with_suffix(".wav")
        encode(source, wav, [])
        tool, *flags = options
        if tool == "mac":
            command = ["mac", str(wav), str(target), *flags]
        else:
            command = [tool, *flags, str(wav), "-o", str(target)]
        subprocess.run(command, capture_output=True, check=True)
        wav.unlink()
        return
    subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-y", "-t", str(SECONDS), "-i", str(source),
         "-map", "0:a", "-map_metadata", "-1", *options, str(target)],
        check=True,
    )


def audio_start(data, name):
    """Past the headers, which a real check of them would fail for reasons of its own."""
    if name in ("aac", "alac"):
        return data.index(b"mdat") + 8
    return min(len(data) // 10, 8192)


def says(paths, *options):
    """The paths reported as damaged, and the output."""
    result = subprocess.run(
        [DRAUDIO, "check", *options, *map(str, paths)],
        capture_output=True, text=True, check=False,
    )
    found = {line.split(": ", 1)[1] for line in result.stdout.splitlines()
             if line.startswith("damaged: ")}
    return found, result.stdout


# The header bytes spoilt in turn: all of a Monkey's Audio descriptor, header and the start of its
# seek table, all of TAK's metadata, and WavPack's first blocks.
HEADERS = {".ape": 160, ".tak": 112, ".wv": 256}
# Monkey's Audio's version: spoilt, it's a version FFmpeg doesn't know, which can't be told from
# a version it hasn't been taught yet, so "not covered" is right there too.
APE_VERSION = range(4, 6)


def lenient(path):
    """FFmpeg's status and samples decoding `path` as it does by default, going on past damage."""
    run = subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-i", f"file:{path}", "-map", "0:a:0",
                          "-f", "s16le", "-"], capture_output=True, check=False)
    return run.returncode, hashlib.sha256(run.stdout).hexdigest()


def spoilt_headers(samples, work):
    """Each byte of the headers of `samples` spoilt in turn. Wherever FFmpeg's own lenient decode
    no longer gives the original audio, `check` has to find damage. A looser check takes a
    Monkey's Audio file whose seek table is spoilt, which FFmpeg decodes only partway and ends
    well, and a WavPack whose first block's length or rate is, for files that decode cleanly,
    and one FFmpeg won't start on as checked without decoding. Returns the copies missed."""
    folder = work / "headers"
    folder.mkdir()
    copies = []
    truth_of = {}
    for sample in samples:
        original = sample.read_bytes()
        truth_of[sample.name] = lenient(sample)
        for at in range(HEADERS[sample.suffix]):
            data = bytearray(original)
            data[at] ^= 0xFF
            target = folder / f"{at:04}-{sample.name}"
            target.write_bytes(data)
            copies.append((sample.name, at, target))
    with concurrent.futures.ThreadPoolExecutor() as pool:
        changed = list(pool.map(lambda copy: lenient(copy[2]) != truth_of[copy[0]], copies))
    found, output = says([target for _, _, target in copies])
    print("\n".join(output.splitlines()[-3:]))
    missed = []
    for (name, at, target), damaged in zip(copies, changed):
        if not damaged or str(target) in found:
            continue
        if name.endswith(".ape") and at in APE_VERSION and "1 in formats not covered" in says([target])[1]:
            continue
        missed.append((name, at))
    print(f"{sum(changed)} of {len(copies)} spoilt headers change the audio; "
          f"check missed {len(missed)}: {missed}")
    return missed


def main():
    folder, work = Path(sys.argv[1]), fresh(sys.argv[2])
    packed = Path(sys.argv[3]) if len(sys.argv) > 3 else None
    sources = sorted(folder.rglob("*.flac"))[:TRACKS]
    # Audio as dense as noise, where a changed bit still decodes, to samples that are wrong, so
    # that only a checksum can tell. In music it more often throws the decoder off.
    noise = work / "noise.flac"
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                    f"anoisesrc=d={SECONDS}:c=pink:r=44100:a=0.5:seed=7", "-ac", "2", "-sample_fmt", "s16",
                    str(noise)], check=True)
    sources.append(noise)

    clean = []
    with concurrent.futures.ThreadPoolExecutor() as pool:
        jobs = []
        for name, (suffix, options) in FORMATS.items():
            for index, source in enumerate(sources):
                target = work / f"{name}-{index}{suffix}"
                jobs.append(pool.submit(encode, source, target, options))
                clean.append((name, target))
        for job in jobs:
            job.result()

    false_alarms, output = says([path for _, path in clean])
    print(output.splitlines()[-1] if false_alarms else "\n".join(output.splitlines()[-5:]))
    print("clean files reported as damaged:", sorted(false_alarms))

    damaged = []
    for name, path in clean:
        original = path.read_bytes()
        for kind in DAMAGE:
            rng = random.Random(f"{path.name}-{kind.__name__}")
            data = bytearray(original)
            kind(data, audio_start(original, name), rng)
            target = path.with_name(f"{path.stem}-{kind.__name__}{path.suffix}")
            target.write_bytes(data)
            damaged.append((name, kind.__name__, target, path))

    found, _ = says([path for _, _, path, _ in damaged])
    quick, _ = says([path for _, _, path, _ in damaged], "--fast")

    print(f"\n{'format':12}{'damage':14}{'files':>6}{'found':>7}{'--fast':>8}")
    missed = []
    harmless = []
    for name in FORMATS:
        for kind in DAMAGE:
            rows = [(path, clean) for n, k, path, clean in damaged if n == name and k == kind.__name__]
            caught = sum(str(path) in found for path, _ in rows)
            fast = sum(str(path) in quick for path, _ in rows)
            print(f"{name:12}{kind.__name__:14}{len(rows):>6}{caught:>7}{fast:>8}")
            required = kind not in (flip, flips, one_bit_inside) or name in SINGLE_BIT
            if not required:
                continue
            # Damage has to be found where it changes the audio, as with the spoilt headers below. A
            # bit can land where nothing reads it, like the padding at the end of a WavPack
            # bitstream: FFmpeg 9's encoder put one file's halfway byte there.
            uncaught = [(path, clean) for path, clean in rows if str(path) not in found]
            same = [path for path, clean in uncaught if lenient(path) == lenient(clean)]
            harmless += [path.name for path in same]
            if len(uncaught) > len(same):
                missed.append((name, kind.__name__, len(uncaught) - len(same)))

    print("\nbytes changed that change no audio, so there's nothing to find:", harmless)

    print("\nmissed where it has to be found:", missed)
    # The noise, which is last, from WavPack's own encoder, and FFmpeg's Monkey's Audio and TAK.
    samples = [work / f"wavpack-ref-{len(sources) - 1}.wv"]
    if packed:
        samples += [packed / "luckynight.ape", packed / "luckynight-partial.tak"]
    print("\nHeaders spoilt a byte at a time:", ", ".join(sample.name for sample in samples))
    missed += [("header", *miss) for miss in spoilt_headers(samples, work)]
    shutil.rmtree(work)
    if false_alarms or missed:
        sys.exit(1)
    print("Everything passed")


if __name__ == "__main__":
    main()
