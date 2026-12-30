#!/usr/bin/env python3
"""Damages copies of real FLACs and compares `draudio check` with `flac --test`, which decodes.

    health_check.py FOLDER WORK    copy FLACs from FOLDER into WORK and damage them
    health_check.py compare FILE.. check the same files both ways, changing nothing

Build first with `cargo build --release`.
"""

import concurrent.futures
import os
import random
import shutil
import subprocess
import sys
import time
from pathlib import Path

from workdir import draudio, fresh

DRAUDIO = draudio()


def audio_start(data):
    at = 4
    while True:
        last, length = data[at] & 0x80, int.from_bytes(data[at + 1:at + 4], "big")
        at += 4 + length
        if last:
            return at


def one_byte(data, start, rng):
    data[rng.randrange(start, len(data))] ^= 1 << rng.randrange(8)


def bad_sector(data, start, rng):
    at = rng.randrange(start, len(data) - 4096)
    data[at:at + 4096] = bytes(4096)


def overwritten(data, start, rng):
    at = rng.randrange(start, len(data) - 200_000)
    data[at:at + 200_000] = rng.randbytes(200_000)


def bytes_removed(data, start, rng):
    at = rng.randrange(start, len(data) - 100_000)
    del data[at:at + 100_000]


def cut_off(data, start, rng):
    del data[start + (len(data) - start) * 6 // 10:]


CRC8 = [0] * 256
CRC16 = [0] * 256
for byte in range(256):
    crc = byte
    for _ in range(8):
        crc = ((crc << 1) ^ 0x07) & 0xff if crc & 0x80 else (crc << 1) & 0xff
    CRC8[byte] = crc
    crc = byte << 8
    for _ in range(8):
        crc = ((crc << 1) ^ 0x8005) & 0xffff if crc & 0x8000 else (crc << 1) & 0xffff
    CRC16[byte] = crc


def crc16(data):
    crc = 0
    for byte in data:
        crc = ((crc << 8) & 0xffff) ^ CRC16[(crc >> 8) ^ byte]
    return crc


def headers_after(data, at):
    """Frame headers from `at` on, as (place, frame number): one-byte numbers only, which is
    plenty for the start of a file."""
    while True:
        at = data.find(b"\xff\xf8", at)
        if at < 0 or at + 16 > len(data):
            return
        crc = 0
        for byte in data[at:at + 5]:
            crc = CRC8[crc ^ byte]
        if data[at + 4] < 0x80 and crc == data[at + 5]:
            yield at, data[at + 4]
        at += 1


def frame_cut_short(data, start, rng):
    """What's in two real tracks: a frame that loses its end, then gets a fresh CRC. Its
    neighbours are fine, so nothing but a decoder can see it."""
    places = [at for at, _ in headers_after(data, start)]
    first, second = places[20], places[21]
    keep = (second - first) // 3
    body = bytes(data[first:first + keep])
    data[first:second] = body + crc16(body).to_bytes(2, "big")


DAMAGE = [one_byte, bad_sector, overwritten, bytes_removed, cut_off, frame_cut_short]


def flac_test(path):
    """True if the audio is whole. `flac` also fails a file for an ID3v1 tag after the audio, and
    says so, but it's decoded everything by then."""
    run = subprocess.run(["flac", "--test", str(path)], capture_output=True, text=True)
    return run.returncode == 0 or "ID3v1 tag is probably the cause" in run.stderr


def draudio_says(paths, jobs=None, fast=False):
    command = [DRAUDIO, "check", *(["--fast"] if fast else []), *([f"--jobs={jobs}"] if jobs else []), *map(str, paths)]
    run = subprocess.run(command, capture_output=True, text=True)
    return {line.split(": ", 1)[1] for line in run.stdout.splitlines() if line.startswith("damaged: ")}, run.stdout


def damage(sources, work):
    work.mkdir(parents=True, exist_ok=True)
    rng = random.Random(9639)
    made = []
    for number, source in enumerate(sources):
        original = source.read_bytes()
        start = audio_start(original)
        for kind in DAMAGE:
            data = bytearray(original)
            kind(data, start, rng)
            path = work / f"{number:03}-{kind.__name__}.flac"
            path.write_bytes(data)
            made.append((path, kind.__name__))
    return made


def main():
    if sys.argv[1] == "compare":
        paths = [Path(p) for p in sys.argv[2:]]
        started = time.time()
        said, _ = draudio_says(paths, 4)
        ours = time.time() - started
        started = time.time()
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            passed = list(pool.map(flac_test, paths))
        theirs = time.time() - started
        disagree = [p for p, ok in zip(paths, passed) if ok == (str(p) in said)]
        print(f"{len(paths)} files: draudio {ours:.1f} s, flac --test {theirs:.1f} s")
        print(f"damaged per draudio {len(said)}, per flac {passed.count(False)}, disagree {len(disagree)}")
        for path in disagree:
            print("  ", path)
        sys.exit(1 if disagree else 0)

    folder, work = Path(sys.argv[1]), fresh(sys.argv[2])
    sources = sorted(folder.rglob("*.flac"))
    made = damage(sources, work)
    said, _ = draudio_says([path for path, _ in made])
    fast, _ = draudio_says([path for path, _ in made], fast=True)
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        passed = list(pool.map(flac_test, [path for path, _ in made]))
    rows = {}
    missed = []
    for (path, kind), ok in zip(made, passed):
        row = rows.setdefault(kind, [0, 0, 0])
        row[0] += 1
        row[1] += not ok
        row[2] += str(path) in said
        if not ok and str(path) not in said:
            missed.append((path.name, kind))
    print(f"{'damage':18}{'files':>7}{'flac':>7}{'draudio':>10}{'--fast':>8}")
    for kind, (total, flac, ours) in rows.items():
        quick = sum(str(path) in fast for path, name in made if name == kind)
        print(f"{kind:18}{total:>7}{flac:>7}{ours:>10}{quick:>8}")
    print("caught by flac but missed by draudio:", missed[:10], len(missed))
    shutil.rmtree(work)
    # An old tag after the audio isn't damage, even though `flac --test` fails on it.
    tagged = work.parent / "with-id3v1.flac"
    tagged.write_bytes(sources[0].read_bytes() + b"TAG" + bytes(90) + b"1999" + bytes(30) + b"\xff")
    false_alarm, _ = draudio_says([tagged])
    print("an ID3v1 tag reported as damage:", bool(false_alarm))
    tagged.unlink()
    sys.exit(1 if missed or false_alarm else 0)


if __name__ == "__main__":
    main()
