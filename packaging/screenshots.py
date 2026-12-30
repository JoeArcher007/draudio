#!/usr/bin/env python3
"""Takes the screenshots in docs/screenshots, for the README and the AppStream metadata, of the TUI
in a real terminal (foot) on a headless GNOME Shell of its own, which never reaches the desktop.

    screenshots.py WORK [--keep] [--again]

The music is made here, by FFmpeg, from nothing but arithmetic, and its artists and titles are made
up, so nothing of anyone's library is in the pictures. What's wrong with it is real: one album has
been through an MP3 encoder, one file has bytes overwritten, and one album was 44.1 kHz. draudio runs
with a home folder of its own, /home/you, so the pictures show nobody's folders either.

WORK is deleted before and after, so it has to be empty or made by one of these scripts. --keep leaves
it, and --again uses the music it has. Build first with `cargo build --release`. Needs gnome-shell,
dbus-run-session, foot, bubblewrap, FFmpeg, rsgain, flac and mutagen.
"""

import os
import shlex
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tests/oracle"))
import terminal_check  # noqa: E402
from workdir import draudio, fresh, mounts_under  # noqa: E402

OUT = PROJECT / "docs/screenshots"
SIZE = "1600x900"  # 16:9, as AppStream asks
# foot's settings: GNOME's own font, and colours of 7:1 or more on the icon's near-black, so that the
# pictures can be read by anyone.
FOOT = """font=Adwaita Mono:size=11, Noto Sans Mono CJK JP:size=11, monospace:size=11
pad=14x10
[colors-dark]
background=0d1117
foreground=e6edf3
regular0=0d1117
regular1=ff8f87
regular2=7ee787
regular3=ffd166
regular4=8cc8ff
regular5=d8b4ff
regular6=5eead4
regular7=e6edf3
bright0=a3adb8
"""

# artist, album, year, format, what was done to it, and its tracks' titles.
ALBUMS = [
    ("Cinder & Salt", "Field Notes", 2019, "opus", None,
     ["Trailhead", "Loose Gravel", "Weather Coming In", "Campfire Maths", "The Long Way Down"]),
    ("Harbour Radio", "Static Season", 2014, "mp3", None,
     ["Sign-On", "Fog Signal", "Dead Air", "Tide Tables", "Sign-Off"]),
    ("Paper Lanterns", "Low Tide", 2021, "flac", "lossy",
     ["Driftwood Choir", "Salt Lines", "Undertow Waltz", "Shorebirds"]),
    ("Paper Lanterns", "Pine Street", 2017, "flac", "old gain",
     ["Corner Store", "Rust and Gold", "Porch Light", "Two Flights Up", "Moving Day"]),
    ("The Quiet Engines", "Night Shift", 2011, "flac", "damaged",
     ["Clocking In", "Conveyor", "Third Coffee", "Loading Dock", "Clocking Out"]),
    ("The Quiet Engines", "Night Shift (High Resolution)", 2020, "flac", "upsampled",
     ["Clocking In", "Conveyor", "Third Coffee"]),
    ("夜行バス", "海沿いの道", 2023, "m4a", None, ["始発", "トンネル", "潮風", "終点"]),
]
ENCODERS = {"opus": ["-c:a", "libopus", "-b:a", "128k", "-ar", "48000"], "mp3": ["-c:a", "libmp3lame", "-q:a", "2"],
            "flac": ["-c:a", "flac", "-frame_size", "4096"], "m4a": ["-c:a", "aac", "-b:a", "192k"]}


# The library's rows, from the top: each artist, then their albums.
STEPS = ["sleep:2", "key:a", "key:c", "sleep:12", *["key:Down"] * 6, "sleep:1", "shot:shot-review.png",
         "key:Up", "key:p", "sleep:3", "key:Right", "sleep:4", "shot:shot-lossy.png", "key:Escape", "sleep:1",
         *["key:Down"] * 3, "key:p", "sleep:3", "key:Right", "sleep:2", "key:Right", "sleep:4",
         "shot:shot-damaged.png", "key:Escape", "key:q", "sleep:1"]


def song(seed, seconds):
    """FFmpeg's arguments for a made-up song: drums, a bass line and chords, in sections."""
    beat = 60 / (84 + seed * 17 % 56)
    root = 55 * 2 ** ((seed * 5 % 12) / 12)
    steps = [(0, 5, 7, 3), (0, 3, 8, 7), (0, 7, 9, 5), (0, 8, 3, 10)][seed % 4]
    bar = f"mod(floor(t/{4 * beat}),4)"
    step = f"(eq({bar},1)*{steps[1]}+eq({bar},2)*{steps[2]}+eq({bar},3)*{steps[3]})"
    tone = f"{root}*pow(2,{step}/12)"
    noise = "(2*random({})-1)"
    # The drums rest at the start, for a stretch in the middle, and at the end.
    full = f"between(t,{seconds * 0.08},{seconds * 0.55})+between(t,{seconds * 0.64},{seconds * 0.93})"

    def saw(ratio, detune):
        return f"(2*mod(t*{tone}*{ratio * detune},1)-1)"

    def pair(left, right):
        return f"aevalsrc='{left}|{right}':s=44100:d={seconds}"

    kick = (f"0.75*sin(2*PI*(48*mod(t,{beat})+4*(1-exp(-40*mod(t,{beat})))))*exp(-9*mod(t,{beat}))*({full})")
    snare = [f"0.42*{noise.format(n)}*exp(-15*mod(t+{beat},{2 * beat}))*({full})" for n in (0, 1)]
    hat = [f"0.3*{noise.format(n)}*exp(-{38 - 6 * n}*mod(t,{beat / 2}))*({full})" for n in (0, 1)]
    bass = f"0.3*{saw(1, 1)}"
    chord = ["+".join(f"0.11*{saw(4 * ratio, detune)}" for ratio in (1, 1.4983, 1.7818 if seed % 2 else 1.1892))
             for detune in (0.997, 1.003)]
    graph = (f"{pair(kick, kick)}[k];{pair(*snare)}[s];{pair(*hat)},highpass=f=6500[h];"
             f"{pair(bass, bass)},lowpass=f=700[b];{pair(*chord)},lowpass=f={3500 + seed * 700 % 4000}[c];"
             f"[k][s][h][b][c]amix=inputs=5:normalize=0,volume={0.55 + seed % 5 * 0.1},"
             f"afade=t=in:d=1,afade=t=out:st={seconds - 6}:d=6,alimiter=limit=0.96[out]")
    return ["-filter_complex", graph, "-map", "[out]", "-sample_fmt", "s16"]


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", *map(str, args)], check=True)


def make(work, seed, album, number):
    artist, title, year, kind, fault, tracks = album
    folder = work / "music" / artist / f"{title} ({year})"
    folder.mkdir(parents=True, exist_ok=True)
    name = tracks[number]
    path = folder / f"{number + 1:02} {name}.{kind}"
    wav = work / f"{seed}.wav"
    ffmpeg(*song(seed, 150 + seed * 37 % 90), wav)
    if fault == "lossy":
        mp3 = wav.with_suffix(".mp3")
        ffmpeg("-i", wav, "-c:a", "libmp3lame", "-b:a", "128k", mp3)
        ffmpeg("-i", mp3, "-sample_fmt", "s16", wav)
        mp3.unlink()
    ffmpeg("-i", wav, *(["-af", "aresample=96000", "-sample_fmt", "s32"] if fault == "upsampled" else []),
           *ENCODERS[kind], path)
    wav.unlink()
    tags = {"artist": artist, "albumartist": artist, "album": title, "title": name, "date": str(year),
            "tracknumber": f"{number + 1}/{len(tracks)}", "discnumber": "1/1"}
    import mutagen
    file = mutagen.File(path, easy=True)
    for key, value in tags.items():
        file[key] = value
    if fault == "old gain":
        file["replaygain_track_gain"] = f"{-5.2 - number * 0.61:+.2f} dB"
        file["replaygain_track_peak"] = "0.988525"
        file["replaygain_album_gain"] = "-6.48 dB"
    file.save()
    if fault == "damaged" and number == 2:
        with open(path, "r+b") as damaged:
            damaged.seek(int(path.stat().st_size * 0.42))
            damaged.write(b"\0" * int(path.stat().st_size * 0.1))


def shoot(work, name, steps):
    """One run of draudio in foot, taking the steps that terminal_check.py's session knows."""
    runtime = work / f"run-{name}"
    runtime.mkdir(mode=0o700)
    settings = work / "shell/config/foot/foot.ini"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text(FOOT)
    # The session gives draudio paths in WORK, which a picture would show. This runs it as anyone
    # would, with no arguments, where /home holds nothing but a Music folder.
    program = work / "draudio"
    unset = [word for name in ("CONFIG", "STATE", "CACHE", "DATA") for word in ("--unsetenv", f"XDG_{name}_HOME")]
    program.write_text("#!/bin/sh\nexec " + shlex.join(
        ["bwrap", "--dev-bind", "/", "/", "--tmpfs", "/home", "--bind", str(work / "music"), "/home/you/Music",
         "--ro-bind", str(Path(draudio()).resolve()), "/home/you/.local/bin/draudio", "--setenv", "HOME", "/home/you",
         *unset, "--chdir", "/home/you", "/home/you/.local/bin/draudio"]) + "\n")
    program.chmod(0o755)
    env = dict(terminal_check.session_env(work, runtime), DRAUDIO_MONITOR=SIZE, DRAUDIO_BIN=str(program))
    with open(work / f"{name}-session.log", "w") as log:
        subprocess.run(["dbus-run-session", "--", sys.executable, "-I", terminal_check.__file__, "--inner",
                        "foot", name, str(work), "1", *steps], timeout=400, stdout=log,
                       stderr=subprocess.STDOUT, env=env, check=True)
    left = terminal_check.end_session(runtime)
    if left:
        sys.exit(f"still mounted: {left}")


def main():
    if len(sys.argv) < 2 or sys.argv[1].startswith("-"):
        sys.exit(__doc__)
    work = Path(sys.argv[1]).resolve()
    if not Path(draudio()).exists():
        sys.exit(f"no {draudio()}: build it first with cargo build --release")
    if "--again" not in sys.argv:
        work = fresh(work)
        jobs = [(work, 11 * a + n, album, n) for a, album in enumerate(ALBUMS) for n in range(len(album[-1]))]
        with ThreadPoolExecutor(8) as pool:
            list(pool.map(lambda job: make(*job), jobs))
        (work / "config.toml").write_text("")
    shoot(work, "shots", STEPS)
    OUT.mkdir(exist_ok=True)
    for shot in sorted(work.glob("shot-*.png")):
        picture = OUT / shot.name.removeprefix("shot-")
        # The pixels alone, with nothing about when or where they were taken.
        ffmpeg("-i", shot, "-map_metadata", "-1", "-compression_level", "9", "-pred", "mixed", picture)
        print(picture)
    if "--keep" not in sys.argv and not mounts_under(work):
        shutil.rmtree(work)


if __name__ == "__main__":
    main()
