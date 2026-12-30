#!/usr/bin/env python3
"""Whether a name, a tag or a locale can break draudio, whoever's library it's run on.

    names_check.py WORK

Makes its own clips in WORK and throws everything it can at the real program: every kind of space,
symbol and script in file and folder names, bytes that aren't text at all, names as long as a disk
allows, command lines that look like options, tags in every encoding and locales that write numbers
differently. Each case is judged by what's in the files afterwards, not only by the exit status.
Nothing is written outside WORK. Build first with `cargo build --release`.
"""

import json
import os
import re
import shutil
import struct
import subprocess
import sys
import unicodedata
from pathlib import Path

import mutagen
from mutagen.apev2 import APEv2
from mutagen.flac import FLAC
from mutagen.id3 import COMM, ID3, TALB, TIT2, TPE1, TXXX, USLT
from mutagen.mp4 import MP4, MP4FreeForm

from workdir import draudio, fresh, rsgain

DRAUDIO = draudio()
RSGAIN = rsgain()
failures = []
tally = [0, 0]


def check(name, ok, detail=""):
    tally[0] += 1
    if ok:
        tally[1] += 1
    else:
        failures.append(name)
        print(f"  FAIL  {name}: {str(detail)[:400]!r}", flush=True)


def section(title):
    print(f"{title}", flush=True)


def spaces():
    return {
        "leading space": " leading",
        "trailing space": "trailing ",
        "only a space": " ",
        "two spaces": "two  spaces",
        "no-break space": "no\u00a0break",
        "ideographic space": "ideographic\u3000space",
        "thin space": "thin\u2009space",
        "zero width space": "zero\u200bwidth",
        "zero width joiner": "joiner\u200dhere",
        "byte order mark": "\ufeffbom",
        "line separator": "line\u2028separator",
        "paragraph separator": "para\u2029separator",
        "next line": "next\u0085line",
    }


def symbols():
    return {
        "single quote": "it's",
        "double quote": 'say "hi"',
        "curly quotes": "“curly” ‘quotes’",
        "backslash": "back\\slash",
        "dollar": "$HOME",
        "command": "$(reboot)",
        "backtick": "`id`",
        "semicolon": "a;b",
        "ampersand": "a&b",
        "pipe": "a|b",
        "angle brackets": "a<b>c",
        "star": "star*",
        "question": "what?",
        "brackets": "[live]",
        "braces": "{x}",
        "tilde": "~tilde",
        "hash": "#1",
        "bang": "!!!",
        "equals": "a=b",
        "percent": "100%",
        "format": "%d %s %n %x",
        "encoded": "a%00b%0a",
        "caret": "a^b",
        "comma": "a,b",
        "plus": "a+b",
        "at": "@home",
        "colon": "Re: Your Brains",
        "unicode colon": "Re∶ ratio",
        "dots": "...",
        "many dots": "a.b.c.d",
        "ends in a dot": "ends.",
        "looks like a file": "cover.jpg",
    }


def commands():
    return {
        "dash": "-",
        "two dashes": "--",
        "an option": "-rf",
        "a long option": "--help",
        "a decoder option": "-i",
        "http": "http:x",
        "pipe": "pipe:1",
        "concat": "concat:a|b",
        "file": "file:x",
        "data": "data:text/plain".replace("/", "∕"),
        "drive letter": "C:\\music",
        "tab": "tab\there",
        "several tabs": "\t\t",
    }


def controls():
    return {
        "newline": "new\nline",
        "newline at the end": "ends\n",
        "looks like output": "Album\t-1.00\t2.00\t0.5\t-6.0\tSample\tN",
        "carriage return": "carriage\rreturn",
        "escape": "esc\x1b[31mred\x1b[0m",
        "clear screen": "\x1b[2Jcleared",
        "title change": "\x1b]0;owned\x07",
        "bell": "bell\x07",
        "backspace": "back\x08space",
        "delete": "del\x7f",
        "C1": "c1\u009b31m",
        "right-to-left override": "rtl\u202eoverride",
    }


def not_text():
    return {
        "latin-1": b"caf\xe9",
        "shift-jis": b"\x83n\x83\x8d\x81[",
        "gbk": b"\xc4\xe3\xba\xc3",
        "stray bytes": b"bad\xff\xfe",
        "surrogate": b"surrogate \xed\xa0\x80",
        "overlong": b"overlong \xc0\xaf",
        "cut short": b"cut \xe2\x82",
    }


def scripts():
    return {
        "japanese": "残酷な天使のテーゼ",
        "chinese": "月亮代表我的心",
        "korean": "강남스타일",
        "russian": "Катюша",
        "greek": "Ζορμπάς",
        "arabic": "قارئة الفنجان",
        "hebrew": "הבה נגילה",
        "hindi": "जय हो",
        "thai": "ลอยกระทง",
        "georgian": "სულიკო",
        "turkish": "Işık ıİ",
        "german": "Straße ẞ",
        "emoji": "😀🎵",
        "family": "👨‍👩‍👧‍👦",
        "flag": "🇨🇦🏳️‍🌈",
        "skin tone": "👍🏽",
        "combining": "a\u0301e\u0302",
        "zalgo": "z̷̡̧a̶̢l̸̨g̵̛o̷̕",
        "math": "𝔘𝔫𝔦𝔠𝔬𝔡𝔢",
        "ligature": "ﬁnal ﬀ",
        "last code point": "\U0010ffff",
        "replacement": "\ufffd",
        "private use": "\ue000",
        "noncharacter": "\ufdd0\ufffe",
    }


def every_name():
    named = {}
    for group, names in (("space", spaces()), ("symbol", symbols()), ("command", commands()),
                         ("control", controls()), ("bytes", not_text()), ("script", scripts())):
        for label, name in names.items():
            named[f"{group}: {label}"] = name if isinstance(name, bytes) else os.fsencode(name)
    return named


def long_names(extension):
    """As long as a disk allows, in characters of each size."""
    room = 255 - len(extension) - 1
    return {
        "long ascii": b"a" * room,
        "long accents": ("é" * (room // 2)).encode(),
        "long japanese": ("日" * (room // 3)).encode(),
        "long emoji": ("😀" * (room // 4)).encode(),
    }


def ffmpeg(*options):
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", *map(str, options)], check=True)


ENCODERS = {
    "flac": ["-c:a", "flac"],
    "mp3": ["-c:a", "libmp3lame", "-b:a", "128k"],
    "m4a": ["-c:a", "aac", "-b:a", "128k"],
    "ogg": ["-c:a", "libvorbis", "-b:a", "128k"],
    "opus": ["-c:a", "libopus", "-b:a", "96k"],
    "wav": [],
    "aiff": [],
    "wv": ["-c:a", "wavpack"],
    "mp2": ["-c:a", "mp2", "-b:a", "192k"],
}


def clips(folder):
    """Two seconds of noise over a tone, in each format."""
    folder.mkdir()
    made = {}
    source = folder / "source.wav"
    ffmpeg("-f", "lavfi", "-i", "anoisesrc=color=pink:amplitude=0.3:sample_rate=44100:duration=2:seed=5",
           "-ac", "2", "-sample_fmt", "s16", source)
    for extension, options in ENCODERS.items():
        made[extension] = folder / f"clip.{extension}"
        ffmpeg("-i", source, "-map_metadata", "-1", *options, made[extension])
    source.unlink()
    return made


class App:
    def __init__(self, work):
        self.work = work
        self.state = work / "state"
        self.config = work / "config.toml"
        self.config.write_text(f'rsgain_command = "{RSGAIN}"\n')
        self.env = dict(os.environ, XDG_STATE_HOME=str(self.state), XDG_CONFIG_HOME=str(work / "no-config"))

    def run(self, *args, cwd=None, env=None):
        command = [DRAUDIO, *(os.fsencode(arg) for arg in args)]
        return subprocess.run(command, capture_output=True, cwd=cwd, env=env or self.env, timeout=300)

    def scan(self, *args, cwd=None, env=None):
        return self.run("scan", "--config", self.config, *args, cwd=cwd, env=env)


def said(result):
    return (result.stdout + result.stderr).decode("utf-8", "replace")


def tagged(path):
    audio = mutagen.File(os.fsdecode(path))
    keys = [str(key).lower() for key in audio.keys()] if audio is not None and audio.tags is not None else []
    return any("replaygain_track_gain" in key or "r128_track_gain" in key for key in keys)


def plain_graph(path):
    return path.with_name(path.name[: -len(path.suffix)] + "-spectrograph.png")


def png_at(path):
    return path.exists() and path.read_bytes()[1:4] == b"PNG"


def clean_output(result):
    """Nothing from a name may reach a terminal as a command to it, or as a line of its own."""
    raw = result.stdout + result.stderr
    bad = [byte for byte in raw if (byte < 0x20 and byte not in (9, 10)) or byte == 0x7f]
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as error:
        return False, f"not text: {error}"
    bad += [c for c in text if "\u0080" <= c <= "\u009f" or "\u202a" <= c <= "\u202e" or "\u2066" <= c <= "\u2069"
            or c == "\ufffd"]
    return not bad, bad[:5]


def spare_files(folder, expected):
    """Anything left in a folder that shouldn't be there."""
    return sorted(set(os.listdir(os.fsencode(folder))) - set(expected))


def test_one_name_at_a_time(app, work, flac):
    section("Each name on its own, through everything")
    root = work / "solo"
    root.mkdir()
    named = every_name() | long_names("flac")
    for number, (label, stem) in enumerate(named.items()):
        folder = root / str(number)
        folder.mkdir()
        target = Path(os.fsdecode(os.fsencode(folder) + b"/" + stem + b".flac"))
        shutil.copy(flac, target)
        original = FLAC(os.fsdecode(target)).info.md5_signature

        result = app.scan("--graphs", "-v", folder)
        ok = result.returncode == 0
        check(f"{label}: scan succeeds", ok, said(result)[-300:])
        check(f"{label}: tags written", tagged(target), said(result)[-300:])
        check(f"{label}: audio untouched", FLAC(os.fsdecode(target)).info.md5_signature == original)
        pictures = [Path(os.fsdecode(os.fsencode(folder) + b"/" + name)) for name in os.listdir(os.fsencode(folder))
                    if name.endswith(b".png")]
        check(f"{label}: one graph", len(pictures) == 1 and png_at(pictures[0]), os.listdir(os.fsencode(folder)))
        entries = len(os.listdir(os.fsencode(folder)))
        check(f"{label}: nothing left over", entries == 2, os.listdir(os.fsencode(folder)))
        check(f"{label}: terminal stays clean", *clean_output(result))
        if b"\n" in stem:
            lines = said(result).split("\n")
            tail = stem.decode("utf-8", "replace").split("\n")[-1]
            check(f"{label}: stays on one line", not any(line.startswith(tail + ".flac") for line in lines), lines[:6])

        checked = app.run("check", folder)
        check(f"{label}: check succeeds", checked.returncode == 0, said(checked)[-300:])
        check(f"{label}: check keeps the terminal clean", *clean_output(checked))
        shown = app.run("inspect", "--graphs", work / "inspected", folder)
        check(f"{label}: inspect succeeds", shown.returncode == 0, said(shown)[-300:])
        check(f"{label}: inspect keeps the terminal clean", *clean_output(shown))
        again = target.read_bytes()
        second = app.scan(folder)
        check(f"{label}: a second run has nothing to do", second.returncode == 0 and target.read_bytes() == again,
              said(second)[-300:])


def test_all_together(app, work, flac):
    section("Every name in one folder, in one run")
    folder = work / "together"
    folder.mkdir()
    stems = list(every_name().values()) + list(long_names("flac").values())
    targets = []
    for stem in stems:
        target = Path(os.fsdecode(os.fsencode(folder) + b"/" + stem + b".flac"))
        shutil.copy(flac, target)
        targets.append(target)
    nfc, nfd = unicodedata.normalize("NFC", "café"), unicodedata.normalize("NFD", "café")
    for name in (nfc, nfd):
        target = folder / f"{name}.flac"
        shutil.copy(flac, target)
        targets.append(target)

    dry = app.scan("--dry-run", folder)
    check("a dry run gets through them all", dry.returncode == 0, said(dry)[-400:])
    result = app.scan("--graphs", "--inspect", "--jobs", "8", folder)
    check("a real run gets through them all", result.returncode == 0, said(result)[-400:])
    clean, bad = clean_output(result)
    check("with --inspect's report too, no name gives the terminal a command", clean, bad)
    missing = [t for t in targets if not tagged(t)]
    check("every one is tagged", not missing, [os.fsencode(t) for t in missing][:6])
    check("the same file isn't taken for its look-alike", (folder / f"{nfc}.flac").exists()
          and (folder / f"{nfd}.flac").exists() and nfc != nfd)
    pictures = [name for name in os.listdir(os.fsencode(folder)) if name.endswith(b".png")]
    check("each gets a graph of its own", len(pictures) == len(targets), f"{len(pictures)} of {len(targets)}")
    audio = [name for name in os.listdir(os.fsencode(folder)) if not name.endswith(b".png")]
    check("nothing else is left behind", len(audio) == len(targets), f"{len(audio)} of {len(targets)}")

    resumed = app.scan("--resume", folder)
    check("--resume gets through them", resumed.returncode == 0, said(resumed)[-300:])
    records = sorted((app.state / "draudio/runs").glob("*.jsonl"))
    broken = []
    for record in records:
        for line in record.read_text().split("\n")[:-1]:
            try:
                json.loads(line)
            except ValueError:
                broken.append(line[:80])
    check("every record is still JSON", records and not broken, broken[:3])
    # One test file is really named U+FFFD, and a record has to keep a name exactly.
    boxes = [record.name for record in records if "\ufffd" in record.read_text().replace("/\ufffd.flac", "")]
    check("no record holds a replacement character", not boxes, boxes[:3])


def test_folders(app, work, flac):
    section("Every name as a folder, holding an album")
    root = work / "folders"
    root.mkdir()
    made = []
    for label, stem in {**every_name(), "long": "日".encode() * 85}.items():
        folder = Path(os.fsdecode(os.fsencode(root) + b"/" + stem + b" folder"[: 255 - len(stem)]))
        folder.mkdir(exist_ok=True)
        tracks = [folder / "one.flac", folder / "two.flac"]
        for number, track in enumerate(tracks):
            shutil.copy(flac, track)
            audio = FLAC(os.fsdecode(track))
            audio["ALBUM"], audio["TRACKNUMBER"] = "Same Album", str(number + 1)
            audio.save()
        made.append((label, tracks))
    result = app.scan("--graphs", "--jobs", "8", root)
    check("a run gets through them all", result.returncode == 0, said(result)[-400:])
    for label, tracks in made:
        check(f"{label}: tagged", all(tagged(track) for track in tracks), said(result)[-200:])
        check(f"{label}: graphs drawn", all(png_at(plain_graph(track)) for track in tracks))
    check("the terminal stays clean", *clean_output(result))
    checked = app.run("check", root)
    check("check gets through them all", checked.returncode == 0, said(checked)[-300:])


def test_every_format(app, work, sources):
    section("The nastiest names in every format")
    nasty = {
        "option": b"-rf",
        "colon": b"a:b",
        "protocol": b"pipe:1",
        "tab": b"tab\there",
        "newline": b"new\nline",
        "latin-1": b"caf\xe9",
        "japanese": "残酷な天使".encode(),
        "emoji": "😀".encode(),
        "escape": b"\x1b[2J",
    }
    root = work / "formats"
    root.mkdir()
    for extension, source in sources.items():
        for label, stem in nasty.items() | long_names(extension).items():
            folder = Path(root / extension / label)
            folder.mkdir(parents=True)
            target = Path(os.fsdecode(os.fsencode(folder) + b"/" + stem + b"." + extension.encode()))
            shutil.copy(source, target)
            result = app.scan("--graphs", folder)
            name = f"{extension}, {label}"
            check(f"{name}: scan succeeds", result.returncode == 0, said(result)[-300:])
            check(f"{name}: tags written", tagged(target), said(result)[-300:])
            entries = os.listdir(os.fsencode(folder))
            check(f"{name}: a graph and nothing else", len(entries) == 2
                  and sum(entry.endswith(b".png") for entry in entries) == 1, entries)
            again = app.run("check", folder)
            check(f"{name}: check succeeds", again.returncode == 0, said(again)[-300:])
    for spelling in ("FLAC", "FlAc", "fLaC"):
        folder = root / f"spelled {spelling}"
        folder.mkdir()
        target = folder / f"song.{spelling}"
        shutil.copy(sources["flac"], target)
        result = app.scan("--graphs", folder)
        check(f".{spelling} is a FLAC", result.returncode == 0 and tagged(target), said(result)[-300:])


def test_command_lines(app, work, flac):
    section("Command lines that don't look like paths")
    root = work / "arguments"
    root.mkdir()
    for name in ("-rf.flac", "--help.flac", "-i.flac", "http:x.flac", "pipe:1.flac", "a:b.flac", "file:x.flac", "日本語.flac"):
        target = root / name
        shutil.copy(flac, target)
        for command, extra in (("check", []), ("inspect", ["--graphs", str(work / "by-name")])):
            result = app.run(command, *extra, "--", name, cwd=root)
            check(f"{command} {name}", result.returncode == 0, said(result)[-300:])
        result = app.scan("--graphs", "--", name, cwd=root)
        check(f"scan {name}", result.returncode == 0 and tagged(target), said(result)[-300:])
    folder = root / "-folder"
    folder.mkdir()
    shutil.copy(flac, folder / "song.flac")
    result = app.scan("--", "-folder", cwd=root)
    check("a folder named like an option", result.returncode == 0 and tagged(folder / "song.flac"), said(result)[-300:])
    result = app.scan(".", cwd=folder)
    check("the current folder", result.returncode == 0, said(result)[-300:])


def test_hidden_folders(app, work, flac):
    section("Albums that look hidden, and folders that really are")
    root = work / "hidden"
    root.mkdir()
    for name in ("...And Then Some", ".5 The Half Measure", "..Hmm", ".357"):
        (root / name).mkdir()
        shutil.copy(flac, root / name / "song.flac")
    for name in (".Trash-1000", ".cache", ".hack"):
        (root / name).mkdir()
        shutil.copy(flac, root / name / "song.flac")
    result = app.scan(root)
    for name in ("...And Then Some", ".5 The Half Measure", "..Hmm", ".357"):
        check(f"{name} gets tagged", tagged(root / name / "song.flac"), said(result)[-300:])
    for name in (".Trash-1000", ".cache", ".hack"):
        check(f"{name} is left alone", not tagged(root / name / "song.flac"))
    check("and the run says how many it left out", "Left out 3 hidden folders" in said(result), said(result)[:300])
    named = app.scan(root / ".hack")
    check("a hidden folder gets tagged if it's named", tagged(root / ".hack/song.flac"), said(named)[-300:])
    check("check says it too", "Left out" in said(app.run("check", root)))
    check("inspect says it too", "Left out" in said(app.run("inspect", root)))


def test_closed_pipe(app, work, flac):
    section("A reader that stops listening")
    root = work / "pipe"
    root.mkdir()
    for number in range(40):
        shutil.copy(flac, root / f"{number}.flac")
    for command in ("check", "inspect"):
        reader = subprocess.Popen([DRAUDIO, command, "--jobs", "1", str(root)], stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, env=app.env)
        reader.stdout.read(1)
        reader.stdout.close()
        errors = reader.stderr.read()
        code = reader.wait(timeout=120)
        check(f"{command} doesn't panic", b"panicked" not in errors and code in (0, 1), (code, errors[-200:]))


def test_places(app, work, flac):
    section("Settings, state and tools in unusual places")
    place = work / "places 日本語 😀"
    place.mkdir()
    shutil.copy(flac, place / "song.flac")

    config = place / "config ñ.toml"
    config.write_text(f'rsgain_command = "{RSGAIN}"\n')
    result = app.run("scan", "--config", config, place)
    check("settings in a folder with any name", result.returncode == 0, said(result)[-300:])
    config = Path(os.fsdecode(os.fsencode(place) + b"/caf\xe9.toml"))
    config.write_text(f'rsgain_command = "{RSGAIN}"\n')
    result = app.run("scan", "--config", config, "--dry-run", place)
    check("settings file with a name that isn't text", result.returncode == 0, said(result)[-300:])

    tool = place / "my tools ñ" / "rsgain"
    tool.parent.mkdir()
    shutil.copy(RSGAIN, tool)
    config = place / "tool.toml"
    config.write_text(f'rsgain_command = "{tool}"\n')
    result = app.run("scan", "--config", config, "--dry-run", place)
    check("rsgain in a folder with any name", result.returncode == 0, said(result)[-300:])

    bom = place / "bom.toml"
    bom.write_bytes(b"\xef\xbb\xbf" + f'rsgain_command = "{RSGAIN}"\n'.encode())
    result = app.run("scan", "--config", bom, "--dry-run", place)
    check("settings saved with a byte order mark", result.returncode == 0, said(result)[-300:])

    home = place / "state ß"
    env = dict(app.env, XDG_STATE_HOME=str(home))
    result = app.scan(place, env=env)
    check("state in a folder with any name", result.returncode == 0, said(result)[-300:])
    check("and it's really there", list((home / "draudio/runs").glob("*.jsonl")), list(home.rglob("*")))


def test_locales(app, work, flac):
    section("Locales that write numbers and text differently")
    root = work / "locales"
    root.mkdir()
    base = root / "base"
    base.mkdir()
    shutil.copy(flac, base / "song.flac")
    expected = app.scan("--dry-run", "-v", base, env=dict(app.env, LC_ALL="C.UTF-8"))
    want = re.findall(r"replaygain_track_gain.*-> (\S+ dB)", said(expected))
    check("a baseline gain", want, said(expected)[-300:])
    for locale in ("C", "POSIX", "C.UTF-8", "en_US.UTF-8", "de_DE.UTF-8", "fr_FR.UTF-8", "tr_TR.UTF-8",
                   "ru_RU.UTF-8", "ja_JP.UTF-8", "ar_SA.UTF-8", "hi_IN.UTF-8", "es_ES.ISO-8859-1"):
        env = dict(app.env, LC_ALL=locale, LANG=locale, LC_NUMERIC=locale)
        folder = root / locale
        folder.mkdir()
        target = folder / "ÄÖÜ 日本語.flac"
        shutil.copy(flac, target)
        result = app.scan("--graphs", folder, env=env)
        check(f"{locale}: succeeds", result.returncode == 0, said(result)[-300:])
        if result.returncode == 0:
            value = FLAC(os.fsdecode(target)).get("REPLAYGAIN_TRACK_GAIN", [""])[0]
            check(f"{locale}: same gain, written the standard way", value == want[0], value)
        checked = app.run("check", folder, env=env)
        check(f"{locale}: check", checked.returncode == 0, said(checked)[-300:])


TEXTS = [
    "Plain ASCII",
    "残酷な天使のテーゼ",
    "😀👨‍👩‍👧‍👦🇨🇦",
    "قارئة الفنجان",
    "rtl\u202eoverride",
    "a\u0301 z̷̡̧a̶l̸g̵o̷",
    "\ufeffbom first",
    "\U0010ffff\ue000",
    "semi; colons, and = signs",
    "line one\nline two\r\nline three",
    "tab\there",
]


def everything(path):
    """Every tag but gain tags, as text."""
    audio = mutagen.File(os.fsdecode(path))
    found = {}
    for key in audio.keys():
        text = str(key).lower()
        if "replaygain" in text or "r128" in text:
            continue
        found[str(key)] = str(audio[key])
    return found


def test_tag_text(app, work, sources):
    section("Every other tag survives, whatever's in it")
    root = work / "tags"
    root.mkdir()

    def fresh_copy(extension, name):
        folder = root / name
        folder.mkdir()
        target = folder / f"song.{extension}"
        shutil.copy(sources[extension], target)
        return target

    def proves(name, target):
        before = everything(target)
        result = app.scan(target.parent)
        check(f"{name}: scan succeeds", result.returncode == 0, said(result)[-300:])
        check(f"{name}: tagged", tagged(target), said(result)[-300:])
        after = everything(target)
        changed = {k: (before.get(k), after.get(k)) for k in set(before) | set(after) if before.get(k) != after.get(k)}
        check(f"{name}: other tags unchanged", not changed, changed)

    target = fresh_copy("flac", "vorbis")
    audio = FLAC(target)
    audio["TITLE"], audio["ARTIST"], audio["ALBUM"] = TEXTS, TEXTS[1], TEXTS[2]
    audio["日本語キー".encode().hex().upper()] = "hex key"
    audio.save()
    proves("FLAC", target)

    target = fresh_copy("flac", "invalid")
    audio = FLAC(target)
    audio["TITLE"] = "XXXXXXXXXXXXXXXX"
    audio.save()
    data = target.read_bytes()
    target.write_bytes(data.replace(b"XXXXXXXXXXXXXXXX", b"caf\xe9 \xff\xfe \xed\xa0\x80 ok  ", 1))
    raw = re.search(rb"TITLE=[^\x00]{16}", target.read_bytes()).group()
    result = app.scan(target.parent)
    check("FLAC with bytes that aren't text: succeeds", result.returncode == 0 and tagged(target), said(result)[-300:])
    check("and those bytes are left exactly as they were", raw in target.read_bytes(), raw)

    target = fresh_copy("ogg", "ogg")
    audio = mutagen.File(target)
    audio["TITLE"], audio["ARTIST"] = TEXTS, TEXTS[3]
    audio.save()
    proves("Ogg Vorbis", target)

    target = fresh_copy("opus", "opus")
    audio = mutagen.File(target)
    audio["TITLE"], audio["ARTIST"] = TEXTS, TEXTS[1]
    audio.save()
    proves("Opus", target)

    target = fresh_copy("m4a", "m4a")
    audio = MP4(target)
    audio["\xa9nam"], audio["\xa9ART"] = TEXTS, TEXTS[1]
    audio["----:com.apple.iTunes:" + "日本語".encode().decode("latin-1")] = [MP4FreeForm(TEXTS[1].encode())]
    audio.save()
    proves("M4A", target)

    for encoding, version in ((0, 3), (1, 3), (1, 4), (2, 4), (3, 4)):
        target = fresh_copy("mp3", f"id3-{version}-{encoding}")
        text = "Café Ünï" if encoding == 0 else TEXTS[1]
        tags = ID3()
        tags.add(TIT2(encoding=encoding, text=[text]))
        tags.add(TPE1(encoding=encoding, text=[text]))
        tags.add(TALB(encoding=encoding, text=[text]))
        if encoding:
            tags.add(TXXX(encoding=encoding, desc=TEXTS[1], text=[TEXTS[2]]))
            tags.add(COMM(encoding=encoding, lang="jpn", desc=TEXTS[2], text=[TEXTS[1]]))
            tags.add(USLT(encoding=encoding, lang="jpn", desc="", text=TEXTS[1]))
        tags.save(target, v2_version=version)
        proves(f"ID3v2.{version} in encoding {encoding}", target)

    target = fresh_copy("wv", "ape")
    tags = APEv2()
    tags["Title"], tags["Artist"] = TEXTS[1], TEXTS[2]
    tags["Comment"] = TEXTS[3]
    tags.save(target)
    proves("APEv2", target)


def synchsafe(value):
    return bytes((value >> shift) & 0x7f for shift in (21, 14, 7, 0))


def id3v23(frames):
    body = b"".join(name + struct.pack(">I", len(data)) + b"\0\0" + data for name, data in frames)
    return b"ID3\x03\x00\x00" + synchsafe(len(body)) + body


def has_boxes(data):
    return b"\xef\xbf\xbd" in data or b"\xff\xfd\x00" in data or b"\xfd\xff" in data


def test_garbled_tags(app, work, sources):
    section("Tags that don't decode: no replacement character may be written")
    root = work / "garbled"
    root.mkdir()
    lone = "(17)".encode("utf-16-le") + b"\x00\xd8" + "x".encode("utf-16-le")
    cases = {
        "genre in broken UTF-16": [(b"TCON", b"\x01\xff\xfe" + lone)],
        "genre in broken UTF-8": [(b"TCON", b"\x03(17)caf\xe9 \xff")],
        "title in broken UTF-16": [(b"TIT2", b"\x01\xff\xfe\x00\xd8a\x00")],
        "title in broken UTF-8": [(b"TIT2", b"\x03caf\xe9 \xff\xfe")],
        "user text in broken UTF-8": [(b"TXXX", b"\x03caf\xe9\x00\xff\xfe")],
        "comment in broken UTF-16": [(b"COMM", b"\x01eng\xff\xfe\x00\x00\xff\xfe\x00\xd8")],
        "date and genre": [(b"TYER", b"\x031999"), (b"TCON", b"\x03(17)\xff")],
    }
    clean = sources["mp3"].read_bytes()
    for number, (label, frames) in enumerate(cases.items()):
        folder = root / str(number)
        folder.mkdir()
        target = folder / "song.mp3"
        target.write_bytes(id3v23(frames) + clean)
        result = app.scan(folder)
        check(f"{label}: succeeds", result.returncode == 0 and tagged(target), said(result)[-300:])
        check(f"{label}: nothing written as a box", not has_boxes(target.read_bytes()[:4096]),
              target.read_bytes()[:120])
        check(f"{label}: the terminal stays clean", *clean_output(result))

    for label, block in {
        "old tag in no known encoding": b"TAG" + b"\xff\xfe\x81\x8d\x90\x9d" * 5 + b"\0" * 95,
        "old tag in Shift-JIS": b"TAG" + "残酷な天使".encode("shift-jis").ljust(30, b"\0") + b"\0" * 95,
    }.items():
        folder = root / label
        folder.mkdir()
        target = folder / "song.mp3"
        target.write_bytes(clean + block)
        result = app.scan(folder)
        check(f"{label}: succeeds", result.returncode == 0 and tagged(target), said(result)[-300:])
        check(f"{label}: nothing written as a box", not has_boxes(target.read_bytes()))


def test_gain_tags(app, work, flac):
    section("Gain tags that are already there, and aren't what they should be")
    root = work / "gains"
    root.mkdir()
    values = {
        "unicode minus": "−7.20 dB",
        "decimal comma": "-7,20 dB",
        "full-width digits": "－７．２ dB",
        "no-break space": "-7.20\u00a0dB",
        "emoji": "😀",
        "nothing": "",
        "right-to-left": "\u202e-7.20 dB",
    }
    want = None
    for number, (label, value) in enumerate(values.items()):
        folder = root / str(number)
        folder.mkdir()
        target = folder / "song.flac"
        shutil.copy(flac, target)
        audio = FLAC(target)
        audio["REPLAYGAIN_TRACK_GAIN"] = value
        audio["replaygain_track_peak"] = value
        audio.save()
        result = app.scan(folder)
        check(f"{label}: succeeds", result.returncode == 0, said(result)[-300:])
        gain = FLAC(target).get("REPLAYGAIN_TRACK_GAIN")
        want = want or (gain and gain[0])
        check(f"{label}: replaced with one good value", gain == [want] and bool(re.fullmatch(r"-?\d+\.\d\d dB", gain[0])), gain)

    folder = root / "bytes"
    folder.mkdir()
    target = folder / "song.flac"
    shutil.copy(flac, target)
    audio = FLAC(target)
    audio["REPLAYGAIN_TRACK_GAIN"] = "XXXXXXXX"
    audio.save()
    target.write_bytes(target.read_bytes().replace(b"XXXXXXXX", b"\xff\xfe -7 dB", 1))
    result = app.scan(folder)
    check("a gain tag that isn't text: replaced", result.returncode == 0
          and FLAC(target).get("REPLAYGAIN_TRACK_GAIN") == [want], said(result)[-300:])
    record = max((app.state / "draudio/runs").glob("*.jsonl"), key=lambda path: path.stat().st_mtime_ns)
    check("and its old value goes on record without a box", "\ufffd" not in record.read_text(), record.read_text()[-300:])
    check("and the report shows it without one", *clean_output(app.scan("--dry-run", "-v", folder)))

    folder = root / "turkish"
    folder.mkdir()
    target = folder / "song.flac"
    shutil.copy(flac, target)
    audio = FLAC(target)
    audio["REPLAYGAIN_TRACK_GAIN"] = "+1.00 dB"
    audio["TITLE"] = "İI ıi"
    audio.save()
    result = app.scan(folder, env=dict(app.env, LC_ALL="tr_TR.UTF-8"))
    audio = FLAC(target)
    check("a Turkish locale finds the upper-case tag", audio.get("REPLAYGAIN_TRACK_GAIN") == [want], audio.tags)


def test_albums(app, work, flac):
    section("The same album, spelled the same way to a person")
    root = work / "albums"
    root.mkdir()
    spellings = {
        "composed and decomposed": ("Café Tacvba", unicodedata.normalize("NFD", "Café Tacvba")),
        "hangul": ("한국어", unicodedata.normalize("NFD", "한국어")),
        "letter case": ("Björk", "BJÖRK"),
        "greek sigma": ("ΣΊΣΥΦΟΣ", "σίσυφος"),
        "edge spaces": ("Album", "  Album\u00a0"),
    }
    loud = root / "louder.wav"
    ffmpeg("-i", flac, "-af", "volume=10dB", loud)
    for number, (label, names) in enumerate(spellings.items()):
        folder = root / str(number)
        folder.mkdir()
        for index, (name, source) in enumerate(zip(names, (flac, loud))):
            target = folder / f"{index}.flac"
            ffmpeg("-i", source, "-c:a", "flac", target)
            audio = FLAC(target)
            audio["ALBUM"], audio["TRACKNUMBER"] = name, str(index + 1)
            audio.save()
        result = app.scan(folder)
        gains = {FLAC(path).get("REPLAYGAIN_ALBUM_GAIN", [""])[0] for path in folder.glob("*.flac")}
        check(f"{label}: one album gain", result.returncode == 0 and len(gains) == 1, gains)
    different = root / "different"
    different.mkdir()
    for index, (name, source) in enumerate((("Résumé", flac), ("Resume", loud))):
        target = different / f"{index}.flac"
        ffmpeg("-i", source, "-c:a", "flac", target)
        audio = FLAC(target)
        audio["ALBUM"], audio["TRACKNUMBER"] = name, str(index + 1)
        audio.save()
    app.scan(different)
    gains = {FLAC(path).get("REPLAYGAIN_ALBUM_GAIN", [""])[0] for path in different.glob("*.flac")}
    check("really different albums stay apart", len(gains) == 2, gains)


def undo_entry(app, name, target, offset, old, new, length):
    """An undo entry as a crash leaves one, by the format in `journal.rs`."""
    sys.path.insert(0, str(Path(__file__).parent))
    import scan_check

    scan_check.undo_entry(app, name, target, offset, old, new, length)


def test_crash(app, work, flac):
    section("A crash in the middle of an edit, on a name that isn't text")
    for number, name in enumerate((b"caf\xe9 \n \x1b[2J.flac", "😀 日本語.flac".encode())):
        folder = work / f"crash{number}"
        folder.mkdir()
        target = Path(os.fsdecode(os.fsencode(folder) + b"/" + name))
        shutil.copy(flac, target)
        original = target.read_bytes()
        offset, length = 42, 300
        new = b"\xaa" * length
        undo_entry(app, f"{number + 1}-{number + 1}", target, offset, original[offset:offset + length], new, len(original))
        target.write_bytes(original[:offset] + new[:100] + original[offset + 100:])
        result = app.scan(folder)
        check(f"crash {number}: put back and tagged", result.returncode == 0 and tagged(target), said(result)[-300:])
        check(f"crash {number}: says so", "Restored after a crash" in said(result), said(result)[:200])
        entries = list((app.state / "draudio/journal").iterdir())
        check(f"crash {number}: the entry is gone", not entries, entries)


def test_undo(app, work, sources):
    section("Undo puts every name back, in a folder whose name isn't text")
    folder = Path(os.fsdecode(os.fsencode(work) + b"/undo \xff\xfe folder"))
    folder.mkdir()
    targets = []
    for stem in list(every_name().values()) + list(long_names("flac").values()):
        target = Path(os.fsdecode(os.fsencode(folder) + b"/" + stem + b".flac"))
        shutil.copy(sources["flac"], target)
        targets.append(target)
    for extension, source in sources.items():
        # A bad byte, the escape that shows it, and a newline: a record has to keep this exactly.
        target = Path(os.fsdecode(os.fsencode(folder) + b"/\xe9 \\xe9\n." + extension.encode()))
        shutil.copy(source, target)
        targets.append(target)
    scanned = app.scan("--jobs", "8", folder)
    check("they're all tagged", scanned.returncode == 0 and all(tagged(t) for t in targets), said(scanned)[-300:])
    dry = app.run("undo", "--dry-run")
    check("a dry run of the undo gets through them", dry.returncode == 0 and all(tagged(t) for t in targets),
          said(dry)[-300:])
    undone = app.run("undo", "--jobs", "8")
    check("the undo gets through them all", undone.returncode == 0, said(undone)[-400:])
    left = [os.fsencode(t) for t in targets if tagged(t)]
    check("every one is back without gain tags", not left, left[:5])
    check("and it says how many", f"Put back {len(targets)} files" in said(undone), said(undone)[-300:])
    clean, bad = clean_output(undone)
    check("its output is text, and no name gives the terminal a command", clean, bad)
    listed = app.run("undo", "--list")
    clean, bad = clean_output(listed)
    check("--list gets through", listed.returncode == 0 and "undone by" in said(listed) and clean, bad or said(listed)[-300:])
    again = app.run("undo", undone_record(app))
    check("undoing the undo tags them all again", again.returncode == 0 and all(tagged(t) for t in targets),
          said(again)[-300:])


def undone_record(app):
    """The newest record, which is the undo's."""
    return sorted((app.state / "draudio/runs").glob("*.jsonl"))[-1].name


def main():
    work = fresh(sys.argv[1])
    assert not str(work).startswith("/mnt"), "local files only"
    app = App(work)
    sources = clips(work / "clips")
    flac = sources["flac"]
    for test in (lambda: test_one_name_at_a_time(app, work, flac), lambda: test_all_together(app, work, flac),
                 lambda: test_folders(app, work, flac), lambda: test_every_format(app, work, sources),
                 lambda: test_command_lines(app, work, flac), lambda: test_hidden_folders(app, work, flac),
                 lambda: test_closed_pipe(app, work, flac), lambda: test_places(app, work, flac),
                 lambda: test_locales(app, work, flac), lambda: test_tag_text(app, work, sources),
                 lambda: test_garbled_tags(app, work, sources),
                 lambda: test_gain_tags(app, work, flac), lambda: test_albums(app, work, flac),
                 lambda: test_crash(app, work, flac), lambda: test_undo(app, work, sources)):
        passed, total = tally[1], tally[0]
        try:
            test()
        except Exception as error:
            check(f"the test itself got through: {type(error).__name__}", False, error)
        print(f"  {tally[1] - passed} of {tally[0] - total} passed", flush=True)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed of {tally[0]}" if failures else f"\nEverything passed ({tally[0]})")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
