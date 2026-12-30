#!/usr/bin/env python3
"""Whether `draudio check` hears what's really in a file, on audio known to be what it claims.

    sound_check.py FOLDER WORK    cut tracks from the FLACs in FOLDER into WORK, and test them

Real tracks go through lossy encoders and back to FLAC, which have to be found, and the untouched
cuts of the same audio have to pass. Silence, audio too quiet to hear, audio that's been upsampled
and files cut short are all made to order too. Nothing is written outside WORK, and FOLDER is only
read. Build first with `cargo build --release`.
"""

import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from workdir import draudio, fresh

DRAUDIO = draudio()
TRACKS = 12
SECONDS = 40

# name, extension, encoder options, and the share of fakes that must be found. High bitrates leave
# fainter marks, and FFmpeg's own AAC encoder leaves none, so it's only here to keep that on record.
CODECS = [
    ("MP3 128k", "mp3", "-c:a libmp3lame -b:a 128k", 1.0),
    ("MP3 192k", "mp3", "-c:a libmp3lame -b:a 192k", 1.0),
    ("MP3 256k", "mp3", "-c:a libmp3lame -b:a 256k", 1.0),
    ("MP3 320k", "mp3", "-c:a libmp3lame -b:a 320k", 0.7),
    ("MP3 V2", "mp3", "-c:a libmp3lame -q:a 2", 1.0),
    ("MP3 V0", "mp3", "-c:a libmp3lame -q:a 0", 0.7),
    ("AAC 128k", "m4a", "-c:a libfdk_aac -b:a 128k", 0.8),
    ("AAC 256k", "m4a", "-c:a libfdk_aac -b:a 256k", 0.8),
    ("Vorbis q3", "ogg", "-c:a libvorbis -q:a 3", 0.9),
    ("Vorbis q6", "ogg", "-c:a libvorbis -q:a 6", 0.6),
    ("Opus 128k", "opus", "-c:a libopus -b:a 128k", 0.5),
    ("FFmpeg AAC 256k", "m4a", "-c:a aac -b:a 256k", 0.0),
]

failures = []


def ok(condition, what):
    print(f"  {'ok  ' if condition else 'FAIL'} {what}")
    if not condition:
        failures.append(what)


def ffmpeg(*options):
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", *map(str, options)], check=True)


def usable(codecs):
    """The codecs this FFmpeg can encode with. libfdk_aac isn't free software, so most systems'
    FFmpeg leaves it out (Fedora's has the free part of it): each one missing is said, not failed."""
    listed = subprocess.run(["ffmpeg", "-hide_banner", "-encoders"], capture_output=True, text=True).stdout
    have = {line.split()[1] for line in listed.splitlines() if len(line.split()) > 1}
    kept = []
    for codec in codecs:
        encoder = codec[2].split()[codec[2].split().index("-c:a") + 1]
        if encoder in have:
            kept.append(codec)
        else:
            print(f"  skip {codec[0]}: this FFmpeg has no {encoder} encoder")
    return kept


def check(*paths):
    """Each kind of line `draudio check` printed, with the files it named."""
    run = subprocess.run([DRAUDIO, "check", *paths], capture_output=True, text=True)
    named = {"damaged": set(), "silent": set(), "lossy": set(), "upsampled": set()}
    for line in run.stdout.splitlines():
        kind, _, path = line.partition(": ")
        if kind in named:
            named[kind].add(Path(path))
    return named, run


def cut_tracks(folder, work):
    """Cuts from the middle of tracks spread across `folder`, skipping anything too short."""
    found = sorted(folder.rglob("*.flac"))
    step = max(1, len(found) // (TRACKS * 2))
    cuts = []
    for path in found[::step]:
        cut = work / f"track-{len(cuts):02}.flac"
        # A block size of its own: FFmpeg 9's FLAC encoder takes the first frame's size as the
        # block size, and a cut from the middle starts with a short frame, which it then refuses.
        ffmpeg("-ss", 30, "-t", SECONDS, "-i", path, "-map", "0:a", "-frame_size", 4096, cut)
        length = subprocess.run(
            ["metaflac", "--show-total-samples", cut], capture_output=True, text=True
        )
        if int(length.stdout) >= SECONDS * 44100 * 0.9:
            cuts.append(cut)
        else:
            cut.unlink()
        if len(cuts) == TRACKS:
            break
    return cuts


def fake(cut, name, extension, options):
    """`cut` through a lossy encoder and back to FLAC, keeping the lossy file too."""
    stem = f"{cut.stem}-{name.replace(' ', '-')}"
    lossy = cut.with_name(f"{stem}.{extension}")
    ffmpeg("-i", cut, *options.split(), lossy)
    back = cut.with_name(f"{stem}.flac")
    ffmpeg("-i", lossy, "-sample_fmt", "s16", back)
    return lossy, back


def test_lossy(cuts):
    print("Lossy audio in a lossless file")
    named, _ = check(*cuts)
    ok(not named["lossy"], f"none of {len(cuts)} untouched tracks is called lossy")
    ok(not named["damaged"] | named["silent"], "and nothing else is said about them")

    codecs = usable(CODECS)
    jobs = [(cut, codec) for cut in cuts for codec in codecs]
    with ThreadPoolExecutor(16) as pool:
        made = list(pool.map(lambda job: fake(job[0], *job[1][:3]), jobs))
    by_codec = {}
    for (_, codec), files in zip(jobs, made):
        by_codec.setdefault(codec, []).append(files)
    for codec, files in by_codec.items():
        lossy_files = [lossy for lossy, _ in files]
        fakes = [back for _, back in files]
        found, _ = check(*fakes)
        share = len(found["lossy"]) / len(fakes)
        ok(share >= codec[3], f"{codec[0]}: {share:.0%} found, needs {codec[3]:.0%}")
        named, _ = check(*lossy_files)
        ok(not named["lossy"], f"{codec[0]}: a file that says it's lossy isn't news")


def test_alac(cuts, work):
    print("ALAC can't be told from AAC by its extension")
    clean = work / "clean-alac.m4a"
    ffmpeg("-i", cuts[0], "-c:a", "alac", clean)
    mp3 = work / "for-alac.mp3"
    ffmpeg("-i", cuts[0], "-c:a", "libmp3lame", "-b:a", "128k", mp3)
    faked = work / "fake-alac.m4a"
    ffmpeg("-i", mp3, "-c:a", "alac", "-sample_fmt", "s16p", faked)
    named, _ = check(clean, faked)
    ok(clean not in named["lossy"], "clean ALAC passes")
    ok(faked in named["lossy"], "ALAC made from an MP3 is found")


def test_silence(cuts, work):
    print("Silence")
    silent = work / "silent.flac"
    ffmpeg("-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo", "-t", 30, silent)
    named, run = check(silent)
    ok(silent in named["silent"], "every sample zero is found")
    ok(not named["damaged"], "and it isn't called damaged, because it isn't")
    ok(run.returncode == 1, "and it fails the check")

    titled = work / "07. [silence].flac"
    ffmpeg("-i", silent, titled)
    named, run = check(titled)
    ok(not named["silent"], "a track titled [silence] is left alone")
    ok("silent, as their titles say" in run.stdout, "and counted")
    ok(run.returncode == 0, "and passes")

    faint = work / "faint.flac"
    ffmpeg("-i", cuts[0], "-af", "volume=-70dB", faint)
    named, _ = check(faint)
    ok(faint in named["silent"], "audio too quiet to hear is found")

    named, _ = check(cuts[0])
    ok(not named["silent"], "music is not")


def test_upsampled(cuts, work):
    print("Audio at a higher sample rate than it ever had")
    upsampled = work / "upsampled.flac"
    ffmpeg("-i", cuts[0], "-ar", 96000, "-sample_fmt", "s32", upsampled)
    named, _ = check(upsampled)
    ok(upsampled in named["upsampled"], "CD audio at 96 kHz is found")
    wide = work / "really-96k.flac"
    ffmpeg("-f", "lavfi", "-i", "anoisesrc=r=96000:a=0.3:c=white", "-t", 20, wide)
    named, _ = check(wide)
    ok(not named["upsampled"], "audio that fills 96 kHz isn't")


RESAMPLERS = {
    "FFmpeg's": "aresample=resampler=swr",
    "SoX's": "aresample=resampler=soxr:precision=28",
}
HIGH_RATES = (96000, 192000)
# Codecs whose marks at 192 kHz are mostly dropouts, which a 1,024-sample frame couldn't hear there.
DROPOUT_CODECS = ("MP3 320k", "MP3 V0", "Vorbis q6", "MP3 128k")


def test_high_rates(cuts, work):
    print("High sample rates")
    jobs = [(cut, name, rate) for cut in cuts for name in RESAMPLERS for rate in HIGH_RATES]
    for colour in ("pink", "white"):
        made_at_48 = work / f"{colour}-48k.flac"
        ffmpeg("-f", "lavfi", "-i", f"anoisesrc=r=48000:a=0.3:c={colour}", "-t", 20, made_at_48)
        jobs += [(made_at_48, "FFmpeg's", rate) for rate in HIGH_RATES]

    def upsample(job):
        source, name, rate = job
        out = work / f"{source.stem}-{name[:-2].lower()}-{rate // 1000}k.flac"
        ffmpeg("-i", source, "-af", f"{RESAMPLERS[name]}:osr={rate}", "-sample_fmt", "s32", out)
        return out

    with ThreadPoolExecutor(16) as pool:
        made = list(pool.map(upsample, jobs))
    named, _ = check(*made)
    for name in RESAMPLERS:
        for rate in HIGH_RATES:
            files = [f for (s, n, r), f in zip(jobs, made) if n == name and r == rate]
            found = sum(f in named["upsampled"] for f in files)
            what = f"{name} resampler to {rate // 1000} kHz: {found} of {len(files)} found"
            ok(found == len(files), what)
    ok(not named["lossy"], "and none of them is called lossy")

    real = []
    for colour in ("pink", "white", "brown"):
        for rate in HIGH_RATES:
            wide = work / f"really-{colour}-{rate // 1000}k.flac"
            ffmpeg("-f", "lavfi", "-i", f"anoisesrc=r={rate}:a=0.3:c={colour}", "-t", 20,
                   "-ac", 2, "-sample_fmt", "s32", wide)
            real.append(wide)
    named, _ = check(*real)
    passed = not named["upsampled"] and not named["lossy"]
    ok(passed, f"{len(real)} files that fill their rate pass")

    for codec in (c for c in CODECS if c[0] in DROPOUT_CODECS):
        fakes = [cut.with_name(f"{cut.stem}-{codec[0].replace(' ', '-')}.flac") for cut in cuts]
        with ThreadPoolExecutor(16) as pool:
            high = list(pool.map(lambda f: upsample((f, "SoX's", 192000)), fakes))
        found, _ = check(*high)
        share = len(found["lossy"]) / len(high)
        ok(share >= codec[3], f"{codec[0]} made 192 kHz: {share:.0%} found, needs {codec[3]:.0%}")


def test_graphs(cuts, work):
    print("Graphs")
    whole = cuts[0].read_bytes()
    broken = work / "broken.flac"
    broken.write_bytes(whole[: len(whole) // 3])
    graphs = work / "graphs"
    run = subprocess.run(
        [DRAUDIO, "inspect", "--graphs", graphs, cuts[0], broken],
        capture_output=True,
        text=True,
    )
    ok(run.returncode == 0, "inspect draws without a complaint")
    pictures = sorted(graphs.glob("*.png"))
    ok(len(pictures) == 2, "one picture for each file")
    ok(all(p.read_bytes()[1:4] == b"PNG" for p in pictures), "and they're PNGs")
    ok("damaged: ends" in run.stdout, "and the report says what's missing")
    again = subprocess.run(
        [DRAUDIO, "inspect", "--graphs", graphs, cuts[0]], capture_output=True, text=True
    )
    ok(again.returncode == 0 and len(list(graphs.glob("*.png"))) == 3, "nothing is overwritten")


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    folder, work = Path(sys.argv[1]), fresh(sys.argv[2])
    cuts = cut_tracks(folder, work)
    if len(cuts) < 4:
        sys.exit(f"only {len(cuts)} tracks in {folder} are long enough")
    print(f"{len(cuts)} tracks, {SECONDS} seconds each")
    test_lossy(cuts)
    test_alac(cuts, work)
    test_silence(cuts, work)
    test_upsampled(cuts, work)
    test_high_rates(cuts, work)
    test_graphs(cuts, work)
    if failures:
        sys.exit(f"{len(failures)} failed")
    print("Everything passed")


main()
