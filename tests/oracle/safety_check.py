#!/usr/bin/env python3
"""Everything that can go wrong around a write, on local copies of real music. Nothing in TESTDATA
is written: every album is copied into WORK first.

    safety_check.py TESTDATA WORK [--rounds N]

TESTDATA is the test data folder, whose draudio-tests.toml names the albums. WORK is
deleted before and after, so it has to be empty or made by one of these scripts.

What it does to draudio, with force_tidy and tidy_moves_audio on so that files are shifted, cut,
grown and copied whole as well as edited in place:

- other draudios starting while a scan writes, and two scans of one library at once;
- kills at random moments, kills timed to land while a file is being written, and kills while a
  new copy of a file is being made;
- a disk that fills up partway through an edit, at several sizes;
- hostile files: every format with bytes flipped, cut short or added to;
- things in a music folder that aren't plain files: pipes, symlinks, loops, a folder that can't be
  written to;
- new copies, which have to keep each file's owner, group, permissions, ACL and extended attributes;
- files with more than one name (hard links), in each hard_links mode, and killed mid-write;
- an undo killed partway.

Each ends the same way. Every file's audio packets are what they were, as FFmpeg reads them; every
file has either all its old tags or all the new ones, never a mix; nothing is left in the folders or
the journal once the next draudio has started; and a run that's let finish leaves each file byte
for byte as a run that was never disturbed.
"""

import hashlib
import os
import random
import resource
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

import mutagen

from workdir import draudio, fresh, rsgain, test_albums

DRAUDIO = draudio()
RSGAIN = rsgain()
AUDIO = (".flac", ".m4a", ".mp3", ".ogg", ".opus", ".wav", ".aiff", ".wv", ".oga", ".spx", ".mp2")
# The test data's safety_albums, FLAC first, which main fills in from its draudio-tests.toml.
ALBUMS = []
TIDY = {"force_tidy": "true", "tidy_moves_audio": "true"}
failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}{'' if ok else ': ' + str(detail)[:400]}", flush=True)
    if not ok:
        failures.append(name)


def audio_files(root):
    return sorted(p for p in root.rglob("*") if p.is_file() and not p.is_symlink()
                  and p.suffix.lower() in AUDIO)


def packets(path):
    lines = subprocess.run(
        ["ffmpeg", "-v", "quiet", "-i", str(path), "-map", "0:a", "-c", "copy", "-f", "framemd5", "-"],
        capture_output=True, text=True,
    ).stdout.splitlines()
    return [line.split(",")[5].strip() for line in lines if line and line[0] != "#"]


def decoded(path):
    """A hash of the audio FFmpeg decodes, which no tag should change."""
    out = subprocess.run(["ffmpeg", "-v", "quiet", "-i", str(path), "-map", "0:a", "-f", "md5", "-"],
                         capture_output=True, text=True).stdout.strip()
    return out


def tags_of(path):
    """Every tag, as text, with keys upper case. None if mutagen can't read the file."""
    try:
        audio = mutagen.File(path)
    except Exception:
        return None
    found = {}
    for key, value in ((audio.tags or {}).items() if audio else []):
        key = key.replace("----:com.apple.iTunes:", "").replace("TXXX:", "").upper()
        values = value if isinstance(value, list) else [value]
        text = []
        for v in values:
            if isinstance(v, bytes):
                text.append(hashlib.sha256(v).hexdigest())
            else:
                text.append(str(v)[:200])
        found[key] = text
    return found


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class Draudio:
    """draudio with its state and settings in WORK, never the user's."""

    def __init__(self, work, name, **settings):
        self.home = work / f"xdg-{name}"
        self.config = work / f"{name}.toml"
        lines = [f'rsgain_command = "{RSGAIN}"'] + [f"{k} = {v}" for k, v in settings.items()]
        self.config.write_text("\n".join(lines) + "\n")
        self.env = dict(os.environ, XDG_STATE_HOME=str(self.home / "state"),
                        XDG_CONFIG_HOME=str(self.home / "config"), XDG_CACHE_HOME=str(self.home / "cache"))

    def command(self, verb, *args):
        return [DRAUDIO, verb, "--config", str(self.config), "--jobs", "4", *map(str, args)]

    def run(self, verb, *args, **kw):
        return subprocess.run(self.command(verb, *args), capture_output=True, text=True, env=self.env, **kw)

    def start(self, verb, *args, **kw):
        return subprocess.Popen(self.command(verb, *args), stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                text=True, env=self.env, **kw)

    @property
    def journal(self):
        return self.home / "state/draudio/journal"

    def journal_left(self):
        """Whatever is in the journal folder: entries, locks and holds alike."""
        return sorted(p.name for p in self.journal.iterdir()) if self.journal.exists() else []

    def entries(self):
        return [name for name in self.journal_left() if name.rsplit(".", 1)[-1] in ("undo", "temp", "partial")]

    def recover(self, empty):
        """Starts a draudio that writes nothing, which recovers whatever the journal holds."""
        return self.run("scan", empty)


# Files with no room for their tags, so that every write moves something: FLAC with no padding
# and the rest as FFmpeg makes them. name: (extension, encoder arguments)
NO_ROOM = {
    "flac": (".flac", ["-c:a", "flac"]),
    "mp3": (".mp3", ["-c:a", "libmp3lame", "-b:a", "192k"]),
    "m4a": (".m4a", ["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]),
    "vorbis": (".ogg", ["-c:a", "libvorbis"]),
    "opus": (".opus", ["-c:a", "libopus"]),
    "wav": (".wav", ["-c:a", "pcm_s16le"]),
    "aiff": (".aiff", ["-c:a", "pcm_s16be"]),
    "wavpack": (".wv", ["-c:a", "wavpack"]),
}


def copy_albums(testdata, into, albums=ALBUMS):
    into.mkdir(parents=True)
    for album in albums:
        target = into / album.replace("/", "_")
        subprocess.run(["cp", "-r", "--reflink=always", str(testdata / album), str(target)], check=True)
    sources = sorted((testdata / ALBUMS[0]).rglob("*.flac"))[:3]
    for name, (extension, codec) in NO_ROOM.items():
        folder = into / "no-room" / name
        folder.mkdir(parents=True)
        for number, source in enumerate(sources, 1):
            out = folder / f"0{number}{extension}"
            subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-i", str(source), "-t", "45", "-map", "0:a",
                            "-map_metadata", "0", "-metadata", f"album=No room for {name}", *codec, str(out)],
                           check=True)
            if extension == ".flac":
                subprocess.run(["metaflac", "--remove", "--block-type=PADDING", "--dont-use-padding", str(out)],
                               check=True)
    return into


class Baseline:
    """The library as it was, and as an undisturbed run leaves it."""

    def __init__(self, testdata, work):
        self.source = copy_albums(testdata, work / "baseline-before")
        self.files = [p.relative_to(self.source) for p in audio_files(self.source)]
        print(f"  {len(self.files)} files in {len(ALBUMS) + len(NO_ROOM)} albums", flush=True)
        self.packets = {f: packets(self.source / f) for f in self.files}
        self.tags = {f: tags_of(self.source / f) for f in self.files}
        self.bytes = {f: sha(self.source / f) for f in self.files}
        solo = work / "baseline-after"
        subprocess.run(["cp", "-r", "--reflink=always", str(self.source), str(solo)], check=True)
        runner = Draudio(work, "baseline", **TIDY)
        started = time.monotonic()
        result = runner.run("scan", solo)
        self.seconds = time.monotonic() - started
        check("an undisturbed run finishes", result.returncode == 0, result.stdout[-600:])
        print(f"    it takes {self.seconds:.0f} s", flush=True)
        self.tags_after = {f: tags_of(solo / f) for f in self.files}
        self.bytes_after = {f: sha(solo / f) for f in self.files}
        changed = sum(self.bytes[f] != self.bytes_after[f] for f in self.files)
        check("it changes every file", changed == len(self.files), f"{changed} of {len(self.files)}")
        print("    " + "\n    ".join(result.stdout.splitlines()[-14:]), flush=True)

    def fresh_copy(self, at):
        subprocess.run(["cp", "-r", "--reflink=always", str(self.source), str(at)], check=True)
        return at

    def judge(self, name, root, finished=False):
        """Every file whole: its packets as they were, and its tags all old or all new."""
        torn, mixed, unequal = [], [], []
        for f in self.files:
            path = root / f
            if packets(path) != self.packets[f]:
                torn.append(str(f))
            tags = tags_of(path)
            if tags != self.tags[f] and tags != self.tags_after[f]:
                mixed.append(str(f))
            if finished and sha(path) != self.bytes_after[f]:
                unequal.append(str(f))
        check(f"{name}: every audio packet is as it was", not torn, torn[:3])
        check(f"{name}: every file has all its old tags or all the new ones", not mixed, mixed[:3])
        if finished:
            check(f"{name}: every file is byte for byte what an undisturbed run makes", not unequal, unequal[:3])
        left = sorted(str(p.relative_to(root)) for p in root.rglob(".draudio-*"))
        check(f"{name}: no copy is left in the folders", not left, left[:3])
        return not (torn or mixed or unequal or left)


def flac_test(root):
    bad = []
    for path in sorted(root.rglob("*.flac")):
        if subprocess.run(["flac", "--test", "--silent", str(path)], capture_output=True).returncode:
            bad.append(path.name)
    return bad


def test_others_starting(base, work):
    print("Other draudios start while a scan writes")
    music = base.fresh_copy(work / "others")
    empty = work / "others-empty"
    empty.mkdir()
    runner = Draudio(work, "others", **TIDY)
    scan = runner.start("scan", music)
    starts, restored, live_seen = 0, 0, set()
    while scan.poll() is None:
        entries = runner.entries()
        live_seen.update(entries)
        if entries:
            other = runner.recover(empty)
            starts += 1
            restored += other.stdout.count("Restored after a crash") + other.stdout.count("Removed a copy")
        time.sleep(0.02)
    output = scan.stdout.read()
    print(f"    {starts} started while {len(live_seen)} edits were under way", flush=True)
    check("some started while an edit was under way", starts > 0 and live_seen)
    check("the scan finishes without a failure", scan.returncode == 0, output[-600:])
    check("none of them touched its edits", restored == 0)
    check("nothing is left in the journal", runner.journal_left() == [], runner.journal_left())
    base.judge("others starting", music, finished=True)


def test_two_scans(base, work):
    print("Two scans of one library at once")
    music = base.fresh_copy(work / "two")
    first = Draudio(work, "two", **TIDY)
    scans = [first.start("scan", music) for _ in range(2)]
    outputs = [s.communicate()[0] for s in scans]
    codes = [s.returncode for s in scans]
    print(f"    they exit {codes}", flush=True)
    refused = sum(o.count("changed since it was calculated") for o in outputs)
    print(f"    {refused} albums or files were refused as changed since they were calculated", flush=True)
    check("neither crashes", all(code in (0, 1) for code in codes), outputs[0][-300:] + outputs[1][-300:])
    check("any failure is only a file changed by the other",
          all(code == 0 or "changed since it was calculated" in out for code, out in zip(codes, outputs)),
          [o[-500:] for o in outputs])
    check("nothing is left in the journal", first.journal_left() == [], first.journal_left())
    again = first.run("scan", music)
    check("a third run finishes the job", again.returncode == 0, again.stdout[-400:])
    base.judge("two at once", music, finished=True)
    check("flac --test passes", not flac_test(music), flac_test(music)[:3])


def wait_for_entry(runner, process, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end and process.poll() is None:
        if runner.entries():
            return True
        time.sleep(0.002)
    return False


def test_kills(base, work, rounds):
    print(f"Killed {rounds} times at random moments, half of them while a file is being written")
    rng = random.Random(1103)
    empty = work / "kills-empty"
    empty.mkdir()
    bad_rounds = []
    landed = {"writing": 0, "anywhere": 0}
    for round_ in range(rounds):
        music = base.fresh_copy(work / f"kill-{round_}")
        runner = Draudio(work, f"kill-{round_}", **TIDY)
        scan = runner.start("scan", music)
        if round_ % 2:
            time.sleep(rng.uniform(0.2, base.seconds))
            how = "anywhere"
        else:
            # Into the run a little, then the moment an edit is under way, then a moment more.
            time.sleep(rng.uniform(0, base.seconds * 0.7))
            wait_for_entry(runner, scan, base.seconds)
            time.sleep(rng.uniform(0, 0.15))
            how = "writing"
        scan.send_signal(signal.SIGKILL)
        scan.wait()
        landed[how] += 1
        under_way = runner.entries()
        recovered = runner.recover(empty)
        ok = recovered.returncode == 0
        if not ok:
            check(f"round {round_}: the next draudio starts", ok, recovered.stdout[-300:] + recovered.stderr[-300:])
        notes = [line for line in recovered.stdout.splitlines() if "crash" in line]
        print(f"    round {round_} ({how}): {len(under_way)} entries at the kill; {len(notes)} recovered",
              flush=True)
        whole = base.judge(f"round {round_}", music)
        left = runner.journal_left()
        if left:
            check(f"round {round_}: the journal is empty after recovery", False, left)
        bad = flac_test(music)
        if bad:
            check(f"round {round_}: flac --test passes", False, bad)
        if not (whole and ok and not left and not bad):
            bad_rounds.append(round_)
            continue
        if round_ % 4 == 0:
            rest = runner.run("scan", music)
            finished = rest.returncode == 0 and base.judge(f"round {round_} finished", music, finished=True)
            if not finished:
                check(f"round {round_}: running it again finishes the job", False, rest.stdout[-400:])
                bad_rounds.append(round_)
        shutil.rmtree(music)
    check(f"every one of {rounds} kills left every file whole", not bad_rounds, bad_rounds)


def test_killed_mid_copy(base, work):
    print("Killed while a new copy of a file is being made")
    empty = work / "copy-empty"
    empty.mkdir()
    caught = 0
    for round_ in range(3):
        music = base.fresh_copy(work / f"copy-{round_}")
        runner = Draudio(work, f"copy-{round_}", **TIDY)
        scan = runner.start("scan", music / "no-room")
        end = time.monotonic() + base.seconds * 3
        temps = []
        while scan.poll() is None and time.monotonic() < end:
            temps = [name for name in runner.entries() if name.endswith(".temp")]
            if temps and list(music.rglob(".draudio-*")):
                break
            time.sleep(0.001)
        scan.send_signal(signal.SIGKILL)
        scan.wait()
        copies = sorted(p.name for p in music.rglob(".draudio-*"))
        recovered = runner.recover(empty)
        removed = recovered.stdout.count("Removed a copy a crash left half made")
        print(f"    round {round_}: {len(copies)} copies in the folders at the kill, {removed} removed", flush=True)
        caught += bool(copies)
        check(f"copy round {round_}: every copy is removed", removed == len(copies), recovered.stdout[-400:])
        base.judge(f"copy round {round_}", music)
        check(f"copy round {round_}: the journal is empty", runner.journal_left() == [], runner.journal_left())
        shutil.rmtree(music)
    check("a kill landed while a copy was being made", caught > 0)


def limited(size):
    def apply():
        signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        resource.setrlimit(resource.RLIMIT_FSIZE, (size, size))
    return apply


def test_disk_full(base, work):
    print("A disk that fills up partway through, at several sizes")
    empty = work / "full-empty"
    empty.mkdir()
    for size in (64 << 10, 300 << 10, 2 << 20, 6 << 20):
        music = base.fresh_copy(work / f"full-{size}")
        runner = Draudio(work, f"full-{size}", **TIDY)
        result = subprocess.run(runner.command("scan", music), capture_output=True, text=True,
                                env=runner.env, preexec_fn=limited(size))
        label = f"{size >> 10} KiB"
        changed = sum(sha(music / f) != base.bytes[f] for f in base.files)
        print(f"    at {label}: exit {result.returncode}, {changed} of {len(base.files)} files changed", flush=True)
        check(f"at {label}: it doesn't crash", result.returncode in (0, 1, 130)
              and "panicked" not in result.stdout + result.stderr, result.stdout[-300:] + result.stderr[-300:])
        recovered = runner.recover(empty)
        check(f"at {label}: the next draudio starts", recovered.returncode == 0, recovered.stderr[-300:])
        base.judge(f"at {label}", music)
        check(f"at {label}: the journal is empty after that", runner.journal_left() == [], runner.journal_left())
        rest = runner.run("scan", music)
        check(f"at {label}: with room again, a run finishes the job", rest.returncode == 0, rest.stdout[-300:])
        base.judge(f"at {label}, finished", music, finished=True)
        shutil.rmtree(music)


# name: (file name, encoder arguments, sample rate)
FORMATS = {
    "flac": ("a.flac", ["-c:a", "flac"], 44100),
    "mp3": ("a.mp3", ["-c:a", "libmp3lame"], 44100),
    "m4a": ("a.m4a", ["-c:a", "aac"], 44100),
    "wav": ("a.wav", ["-c:a", "pcm_s16le"], 44100),
    "aiff": ("a.aiff", ["-c:a", "pcm_s16be"], 44100),
    "vorbis": ("a.ogg", ["-c:a", "libvorbis"], 44100),
    "opus": ("a.opus", ["-c:a", "libopus"], 48000),
    "flac-in-ogg": ("a.oga", ["-c:a", "flac", "-f", "ogg"], 44100),
    "wavpack": ("a.wv", ["-c:a", "wavpack"], 44100),
}


def mutants(data, rng):
    """Ways to spoil a file: bytes flipped near the start and the end, cut short, added to."""
    out = []
    for _ in range(4):
        spoilt = bytearray(data)
        for _ in range(rng.randint(1, 8)):
            spoilt[rng.randrange(min(len(data), 8192))] ^= 1 << rng.randrange(8)
        out.append(("flipped near the start", bytes(spoilt)))
    for _ in range(2):
        spoilt = bytearray(data)
        for _ in range(rng.randint(1, 4)):
            spoilt[len(data) - 1 - rng.randrange(min(len(data), 1024))] ^= 1 << rng.randrange(8)
        out.append(("flipped near the end", bytes(spoilt)))
    for _ in range(2):
        out.append(("cut short", data[:rng.randrange(len(data) // 2, len(data))]))
    for _ in range(2):
        out.append(("added to", data + bytes(rng.randrange(256) for _ in range(rng.randint(1, 600)))))
    return out


def test_hostile(work):
    print("Hostile files: every format, spoilt ten ways")
    rng = random.Random(1104)
    root = work / "hostile"
    root.mkdir()
    made = 0
    for name, (file_name, codec, rate) in FORMATS.items():
        clean = work / f"clean-{file_name}"
        subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
                        "sine=frequency=330:duration=3", "-ar", str(rate), "-ac", "2", *codec,
                        "-metadata", "title=Spoilt", "-metadata", "album=Hostile " + name, str(clean)], check=True)
        data = clean.read_bytes()
        for number, (how, spoilt) in enumerate(mutants(data, rng)):
            folder = root / f"{name}-{number}"
            folder.mkdir()
            (folder / file_name).write_bytes(spoilt)
            (folder / "how.txt").write_text(how)
            made += 1
    before = {p: (sha(p), packets(p), decoded(p)) for p in audio_files(root)}
    runner = Draudio(work, "hostile", skip_damaged='"nothing"')
    result = runner.run("scan", root, timeout=1800)
    said = result.stdout + result.stderr
    check(f"{made} spoilt files don't crash it", "panicked" not in said and result.returncode in (0, 1),
          said[-600:])
    written = harmed = 0
    harmed_names = []
    for path, (digest, pkts, pcm) in before.items():
        if sha(path) == digest:
            continue
        written += 1
        if packets(path) != pkts or decoded(path) != pcm:
            harmed += 1
            harmed_names.append(f"{path.parent.name} ({(path.parent / 'how.txt').read_text()})")
    print(f"    {written} of {made} were written", flush=True)
    check("no spoilt file it wrote has different audio", not harmed_names, harmed_names[:5])
    check("nothing is left in the journal", runner.journal_left() == [], runner.journal_left())
    check("no copy is left in the folders", not list(root.rglob(".draudio-*")))


def test_odd_files(base, work, testdata):
    print("Things in a music folder that aren't plain files")
    runner = Draudio(work, "odd", **TIDY)
    root = work / "odd"
    album = root / "Album"
    shutil.copytree(base.source / "no-room/mp3", album)
    mp3s = sorted(album.glob("*.mp3"))
    outside = work / "odd-elsewhere"
    outside.mkdir()

    # A symlink, whose file is elsewhere. It has no room for its tags, so it's written as a new
    # copy that takes the old one's place.
    linked_to = outside / "real.mp3"
    shutil.move(mp3s[0], linked_to)
    mp3s[0].symlink_to(linked_to)
    # A pipe with a music file's name, which would keep a reader waiting forever.
    os.mkfifo(album / "pipe.flac")
    # A symlink back up the tree.
    (album / "loop").symlink_to(root)

    result = runner.run("scan", root, timeout=600)
    check("it finishes", result.returncode == 0, result.stdout[-500:])
    check("it says the pipe was left out", "1 pipe, socket or device" in result.stdout, result.stdout[:500])
    check("the symlink is still a symlink", mp3s[0].is_symlink())
    check("and the file it points to is tagged", any(k.startswith("REPLAYGAIN") for k in tags_of(linked_to)))
    check("nothing is left beside the file it points to", not list(outside.glob(".draudio-*")))
    expected = {p.name: base.packets[Path("no-room/mp3") / p.name] for p in mp3s}
    check("every packet is as it was", all(packets(p) == expected[p.name] for p in mp3s))

    print("A folder that can't be written to")
    locked = work / "locked"
    shutil.copytree(base.source / "no-room/mp3", locked)
    for path in sorted((base.source / ALBUMS[0].replace("/", "_")).rglob("*.flac"))[:3]:
        shutil.copy(path, locked)
    before = {p: sha(p) for p in audio_files(locked)}
    locked.chmod(0o555)
    try:
        result = runner.run("scan", locked)
    finally:
        locked.chmod(0o755)
    changed = [p for p in before if sha(p) != before[p]]
    print(f"    {len(changed)} of {len(before)} could be edited in place; exit {result.returncode}", flush=True)
    check("the FLACs with room are edited in place", sum(p.suffix == ".flac" for p in changed) == 3,
          [p.name for p in changed])
    check("the MP3s with no room are left exactly as they were", not any(p.suffix == ".mp3" for p in changed))
    check("and it says they failed", result.returncode == 1, result.stdout[-400:])
    check("no copy is left", not list(locked.glob(".draudio-*")))
    check("it doesn't crash", "panicked" not in result.stdout + result.stderr)
    check("nothing is left in the journal", runner.journal_left() == [], runner.journal_left())


def attributes_of(path):
    """Everything about a file but its bytes and names. The kernel keeps IMA and EVM itself."""
    stat = os.stat(path)
    kept = {name: os.getxattr(path, name) for name in os.listxattr(path)
            if name not in ("security.ima", "security.evm")}
    return stat.st_uid, stat.st_gid, stat.st_mode & 0o7777, kept


def test_permissions(base, work):
    print("A new copy keeps the file's owner, group, permissions, ACL and extended attributes")
    music = work / "perms"
    shutil.copytree(base.source / "no-room", music)
    groups = [group for group in os.getgroups() if group != os.getgid()]
    before = {}
    for number, path in enumerate(audio_files(music)):
        path.chmod((0o640, 0o600, 0o664)[number % 3])
        subprocess.run(["setfacl", "-m", f"u:nobody:r{'w' if number % 2 else ''}", str(path)], check=True)
        os.setxattr(path, "user.draudio.test", f"kept {number}".encode())
        if groups:
            os.chown(path, -1, groups[number % len(groups)])
        before[path] = (attributes_of(path), os.stat(path).st_ino)
    runner = Draudio(work, "perms", **TIDY)
    result = runner.run("scan", music)
    check("it finishes", result.returncode == 0, result.stdout[-500:])
    copies = sum(os.stat(path).st_ino != inode for path, (_, inode) in before.items())
    lost = [path.name for path, (kept, _) in before.items() if attributes_of(path) != kept]
    print(f"    {copies} of {len(before)} were written as new copies, "
          f"{'in ' + str(len(groups)) + ' other groups' if groups else 'all in one group'}", flush=True)
    check("most were written as new copies", copies >= len(before) // 2, copies)
    check("every file kept its owner, group, permissions, ACL and extended attributes", not lost, lost[:5])
    check("no copy is left", not list(music.rglob(".draudio-*")))


def two_albums(base, root):
    """An album with no room, written as new copies, and one edited in place."""
    shutil.copytree(base.source / "no-room/mp3", root / "no room")
    room = root / "room"
    room.mkdir()
    for path in sorted((base.source / ALBUMS[0].replace("/", "_")).rglob("*.flac"))[:3]:
        shutil.copy(path, room)
    return [root / "no room", room]


def linked_library(base, root, elsewhere):
    """`two_albums`, each with a file that has a second name outside them. Returns {file: (other
    name, its bytes, inode)} and every file's packets."""
    folders = two_albums(base, root)
    elsewhere.mkdir(parents=True)
    others = {}
    for folder in folders:
        first = audio_files(folder)[0]
        other = elsewhere / f"{folder.name} {first.name}"
        os.link(first, other)
        os.setxattr(first, "user.draudio.test", b"kept")
        others[first] = (other, sha(first), os.stat(first).st_ino)
    return others, {path: packets(path) for path in audio_files(root)}


def run_records(runner):
    import json
    lines = []
    for record in sorted((runner.home / "state/draudio/runs").glob("*.jsonl")):
        lines += [json.loads(line) for line in record.read_text().splitlines()]
    return lines


def test_hard_links(base, work):
    print("Files with more than one name (hard links), in each hard_links mode")
    for mode in ("leave", "keep", "split"):
        root = work / f"links-{mode}"
        elsewhere = work / f"links-{mode}-elsewhere"
        others, pkts = linked_library(base, root, elsewhere)
        before = {path: sha(path) for path in audio_files(root)}
        runner = Draudio(work, f"links-{mode}", hard_links=f'"{mode}"', **TIDY)
        result = runner.run("scan", root)
        check(f"{mode}: it finishes", result.returncode == 0, result.stdout[-500:])
        changed = [path for path in before if sha(path) != before[path]]
        check(f"{mode}: every packet is as it was", all(packets(p) == pkts[p] for p in pkts))
        check(f"{mode}: nothing is left in the folders or the journal",
              not list(root.rglob(".draudio-*")) and not list(elsewhere.glob(".draudio-*"))
              and runner.journal_left() == [], runner.journal_left())
        if mode == "leave":
            said = result.stdout.count("left alone, because 1 has other names (hard links)")
            check("leave: both albums are left alone, and it says why", said == 2, result.stdout[-800:])
            check("leave: no file in them is written", not changed, [p.name for p in changed])
            check("leave: every other name is untouched", all(sha(o) == s for o, s, _ in others.values()))
            continue
        check(f"{mode}: every file is written", len(changed) == len(before), f"{len(changed)} of {len(before)}")
        seen = {f["path"]: f["links"] for line in run_records(runner) if line.get("type") == "finished"
                for f in line["files"] if "links" in f}
        check(f"{mode}: the record has each file's inode",
              sorted(v["inode"] for v in seen.values()) == sorted(i for _, _, i in others.values()), seen)
        for path, (other, old, inode) in others.items():
            album = path.parent.name
            if mode == "keep":
                check(f"keep, {album}: it's still one file with its other name",
                      os.stat(path).st_ino == inode == os.stat(other).st_ino)
                check(f"keep, {album}: and the other name sees the new tags", sha(other) == sha(path) != old)
            else:
                check(f"split, {album}: it has a file of its own", os.stat(path).st_ino != inode
                      and os.stat(path).st_nlink == 1)
                check(f"split, {album}: its other name keeps the old file, untouched",
                      sha(other) == old and os.stat(other).st_ino == inode)
                found = subprocess.run(["find", str(elsewhere), "-xdev", "-inum", str(inode)],
                                       capture_output=True, text=True).stdout.split("\n")[0]
                check(f"split, {album}: find -inum with the recorded inode finds it", found == str(other), found)
                check(f"split, {album}: its extended attributes came too",
                      os.getxattr(path, "user.draudio.test") == b"kept")
        if mode == "split":
            check("split: it says so", result.stdout.count("the old file (inode") == 2,
                  result.stdout[-800:])

    print("Killed while writing files with other names")
    empty = work / "links-empty"
    empty.mkdir()
    rng = random.Random(1106)
    for mode in ("keep", "split"):
        for round_ in range(3):
            root = work / f"links-kill-{mode}-{round_}"
            elsewhere = work / f"links-kill-{mode}-{round_}-elsewhere"
            others, pkts = linked_library(base, root, elsewhere)
            runner = Draudio(work, f"links-kill-{mode}-{round_}", hard_links=f'"{mode}"', **TIDY)
            scan = runner.start("scan", root)
            time.sleep(rng.uniform(0, 1))
            wait_for_entry(runner, scan, 30)
            time.sleep(rng.uniform(0, 0.1))
            scan.send_signal(signal.SIGKILL)
            scan.wait()
            recovered = runner.recover(empty)
            name = f"{mode} kill {round_}"
            check(f"{name}: the next draudio starts", recovered.returncode == 0, recovered.stderr[-300:])
            whole = all(packets(p) == pkts[p] for p in pkts) and not flac_test(root)
            check(f"{name}: every file is whole", whole)
            check(f"{name}: nothing is left behind", not list(root.rglob(".draudio-*"))
                  and not list(elsewhere.glob(".draudio-*")) and runner.journal_left() == [])
            for path, (other, old, inode) in others.items():
                if mode == "keep":
                    check(f"{name}: both names are still one file",
                          os.stat(path).st_ino == inode == os.stat(other).st_ino)
                else:
                    check(f"{name}: the other name is untouched", sha(other) == old)
            rest = runner.run("scan", root)
            check(f"{name}: running it again finishes the job", rest.returncode == 0, rest.stdout[-300:])
            shutil.rmtree(root)
            shutil.rmtree(elsewhere)

    print("Two names of one file in one album, and undoing them")
    for mode in ("keep", "split"):
        root = work / f"twins-{mode}"
        twins = {}
        for folder in two_albums(base, root):
            first = audio_files(folder)[0]
            twin = folder / f"00 twin{first.suffix}"
            os.link(first, twin)
            twins[first] = (twin, sha(first), os.stat(first).st_ino)
        runner = Draudio(work, f"twins-{mode}", hard_links=f'"{mode}"', **TIDY)
        result = runner.run("scan", root)
        check(f"twins {mode}: it finishes, with nothing failed",
              result.returncode == 0 and "0 albums and 0 files failed" in result.stdout, result.stdout[-600:])
        seen = {Path(f["path"]).name: f["links"]["inode"] for line in run_records(runner)
                if line.get("type") == "finished" for f in line["files"] if "links" in f}
        for first, (twin, old, inode) in twins.items():
            album = first.parent.name
            check(f"twins {mode}, {album}: both names have new tags", sha(first) != old and sha(twin) != old)
            if mode == "keep":
                check(f"twins keep, {album}: they're still one file",
                      os.stat(first).st_ino == inode == os.stat(twin).st_ino)
                continue
            listed = {name: number for name, number in seen.items() if name in (first.name, twin.name)}
            check(f"twins split, {album}: only the one split off is on record with links, as the old inode",
                  list(listed.values()) == [inode], listed)
            check(f"twins split, {album}: each name has a file of its own",
                  os.stat(first).st_ino != os.stat(twin).st_ino
                  and os.stat(first).st_nlink == os.stat(twin).st_nlink == 1)
            if album == "room":
                # The last name on the old file is written in place. With no room, it's a new copy.
                stayed = [path for path in (first, twin) if path.name not in listed]
                check("twins split, room: the other name kept the old file",
                      os.stat(stayed[0]).st_ino == inode)
        if mode == "split":
            check("twins split: it says so for the split ones only",
                  result.stdout.count("the old file (inode") == 2, result.stdout[-800:])
            continue
        after = {path: sha(path) for path in audio_files(root)}
        leave = Draudio(work, "twins-keep", hard_links='"leave"', **TIDY)
        undo = leave.run("undo")
        check("undo under leave: it finishes", undo.returncode == 0, undo.stdout[-600:])
        check("undo under leave: it leaves both albums whole, and says why",
              undo.stdout.count("left alone:") == len(after) and "hard_links in the settings" in undo.stdout,
              undo.stdout[-800:])
        check("undo under leave: nothing is put back", all(sha(p) == after[p] for p in after))
        keep = Draudio(work, "twins-keep", hard_links='"keep"', **TIDY)
        undo = keep.run("undo")
        check("undo under keep: it undoes that run next, with nothing failed",
              undo.returncode == 0 and f"Put back {len(after)} files" in undo.stdout
              and "failed" not in undo.stdout, undo.stdout[-800:])
        check("undo under keep: every file is put back",
              all(sha(p) != after[p] for p in after), [p.name for p in after if sha(p) == after[p]])
        for first, (twin, _, inode) in twins.items():
            check(f"undo under keep, {first.parent.name}: the twins are still one file",
                  os.stat(first).st_ino == inode == os.stat(twin).st_ino)
        check("undo: nothing is left behind", not list(root.rglob(".draudio-*")) and keep.journal_left() == [])

    print("Three names of one file, two in one album, split")
    root = work / "triplets-split"
    elsewhere = work / "triplets-split-elsewhere"
    elsewhere.mkdir()
    triplets = {}
    for folder in two_albums(base, root):
        first = audio_files(folder)[0]
        twin = folder / f"00 twin{first.suffix}"
        outside = elsewhere / f"{folder.name}{first.suffix}"
        os.link(first, twin)
        os.link(first, outside)
        triplets[first] = (twin, outside, sha(first), os.stat(first).st_ino)
    runner = Draudio(work, "triplets-split", hard_links='"split"', **TIDY)
    result = runner.run("scan", root)
    check("triplets split: it finishes, with nothing failed",
          result.returncode == 0 and "0 albums and 0 files failed" in result.stdout, result.stdout[-600:])
    for first, (twin, outside, old, inode) in triplets.items():
        album = first.parent.name
        check(f"triplets split, {album}: both names in the album have new tags",
              sha(first) != old and sha(twin) != old, [first.name, twin.name])
        check(f"triplets split, {album}: each has a file of its own",
              len({os.stat(first).st_ino, os.stat(twin).st_ino, inode}) == 3)
        check(f"triplets split, {album}: the name outside keeps the old file, untouched",
              os.stat(outside).st_ino == inode and sha(outside) == old)
    check("triplets split: nothing is left behind",
          not list(root.rglob(".draudio-*")) and runner.journal_left() == [])


def test_read_only(base, work):
    print("A read-only file is left alone however it would be written, and so is its album")
    for mode in ("leave", "keep", "split"):
        root = work / f"read-only-{mode}"
        if mode == "leave":
            folders = two_albums(base, root)
            locked = [audio_files(folder)[1] for folder in folders]
            elsewhere = None
        else:
            elsewhere = work / f"read-only-{mode}-elsewhere"
            others, _ = linked_library(base, root, elsewhere)
            locked = list(others)
        for path in locked:
            path.chmod(0o444)
        before = {path: (sha(path), os.stat(path).st_ino) for path in audio_files(root)}
        if elsewhere:
            before.update({path: (sha(path), os.stat(path).st_ino) for path in elsewhere.iterdir()})
        runner = Draudio(work, f"read-only-{mode}", hard_links=f'"{mode}"', **TIDY)
        result = runner.run("scan", root)
        # Not a failure: an overnight run goes on past it, and lists it.
        check(f"read-only {mode}: the run finishes, with both albums left alone, saying why",
              result.returncode == 0 and result.stdout.count("left alone, because 1 is read-only") == 2
              and "2 albums left alone, because 2 files in them are read-only" in result.stdout,
              result.stdout[-800:])
        check(f"read-only {mode}: it names each read-only file",
              all(f"read-only: {path.name}: left alone" in result.stdout for path in locked
                  if path.is_relative_to(root)), result.stdout[-800:])
        check(f"read-only {mode}: no file or other name is touched",
              all((sha(path), os.stat(path).st_ino) == was for path, was in before.items()))
        check(f"read-only {mode}: nothing is left behind",
              not list(root.rglob(".draudio-*")) and runner.journal_left() == [], runner.journal_left())
        if mode != "leave":
            continue

        # Made writable, a file looks as it did, so --resume has to know to try its album again.
        for path in locked:
            path.chmod(0o644)
        resumed = runner.run("scan", "--resume", root)
        tagged = [any(k.startswith("REPLAYGAIN_") for k in tags_of(path) or {}) for path in audio_files(root)]
        check("read-only: once writable, --resume tags its albums",
              resumed.returncode == 0 and all(tagged) and "finished by an earlier run" not in resumed.stdout,
              (tagged, resumed.stdout[-600:]))

        # Undo leaves an album with a read-only file whole too, and picks the run again later.
        written = {path: sha(path) for path in audio_files(root)}
        locked[0].chmod(0o444)
        undo = runner.run("undo")
        first = audio_files(folders[0])
        check("read-only: undo finishes, leaving that album whole, and says why",
              undo.returncode == 0 and undo.stdout.count(f"{locked[0].name} is read-only") == len(first)
              and "are read-only. Make them writable" in undo.stdout
              and all(sha(path) == written[path] for path in first), undo.stdout[-800:])
        check("read-only: it puts back the other album",
              all(sha(path) != written[path] for path in audio_files(folders[1])), undo.stdout[-800:])
        locked[0].chmod(0o644)
        again = runner.run("undo")
        check("read-only: once writable, undo picks that run again and finishes it",
              again.returncode == 0 and f"Put back {len(first)} files" in again.stdout
              and not any(any(k.startswith("REPLAYGAIN_") for k in tags_of(path) or {}) for path in first),
              again.stdout[-800:])
        check("read-only: nothing is left behind after the undo",
              not list(root.rglob(".draudio-*")) and runner.journal_left() == [], runner.journal_left())


def test_undo_killed(base, work):
    print("An undo killed partway")
    empty = work / "undo-empty"
    empty.mkdir()
    rng = random.Random(1105)
    for round_ in range(4):
        music = base.fresh_copy(work / f"undo-{round_}")
        runner = Draudio(work, f"undo-{round_}", **TIDY)
        first = runner.run("scan", music)
        check(f"round {round_}: the scan finishes", first.returncode == 0, first.stdout[-300:])
        undo = runner.start("undo")
        time.sleep(rng.uniform(0, base.seconds * 0.5))
        wait_for_entry(runner, undo, base.seconds)
        time.sleep(rng.uniform(0, 0.1))
        undo.send_signal(signal.SIGKILL)
        undo.wait()
        recovered = runner.recover(empty)
        check(f"round {round_}: the next draudio starts", recovered.returncode == 0, recovered.stderr[-300:])
        base.judge(f"undo round {round_}", music)
        check(f"undo round {round_}: the journal is empty", runner.journal_left() == [], runner.journal_left())
        shutil.rmtree(music)


def main():
    args = sys.argv[1:]
    rounds = 12
    if "--rounds" in args:
        at = args.index("--rounds")
        rounds = int(args[at + 1])
        del args[at:at + 2]
    testdata, work = Path(args[0]).resolve(), Path(args[1]).resolve()
    assert not str(work).startswith("/mnt") and not str(testdata).startswith("/mnt"), "local files only"
    assert testdata != work and testdata not in work.parents, "WORK can't be inside the test data"
    root, albums = test_albums(testdata)
    testdata = root
    ALBUMS[:] = albums["safety_albums"]
    for album in ALBUMS:
        assert (testdata / album).is_dir(), f"{testdata / album} is missing"
    work = fresh(work)
    print("An undisturbed run, to compare with")
    base = Baseline(testdata, work)
    test_others_starting(base, work)
    test_two_scans(base, work)
    test_kills(base, work, rounds)
    test_killed_mid_copy(base, work)
    test_disk_full(base, work)
    test_undo_killed(base, work)
    test_odd_files(base, work, testdata)
    test_permissions(base, work)
    test_read_only(base, work)
    test_hard_links(base, work)
    test_hostile(work)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
