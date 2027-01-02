#!/usr/bin/env python3
"""The TUI, driven by its keys in tmux, on local copies of real music. Nothing here touches real music,
the user's settings or the user's tmux: it runs its own tmux server, with the XDG folders in WORK.

    tui_check.py TESTDATA WORK

TESTDATA is the test data folder, whose draudio-tests.toml names the albums. WORK is deleted
before and after, so it has to be empty or made by one of these scripts.

- Looking writes nothing: listening, the graph viewer, the filter, settings and help leave every
  byte, every timestamp and every folder as it was.
- Saving writes exactly what `draudio scan` writes, byte for byte.
- A file changed between Calculate and Save isn't written from old values.
- A TUI killed in the middle of Save (its terminal closed) leaves every file whole, and the next
  draudio to start finishes what it left.
- q in the middle of Save finishes the albums being written, then quits.
- d draws a graph beside each file and changes nothing else.
- B gives each disc of a release an album of its own, and back, keeping what was calculated of
  other albums, and Save then writes what `draudio scan` would.
- u undoes a run, and an undo, writing exactly what `draudio undo` writes, byte for byte, with a
  record `draudio undo --list` shows.
- r selects the albums no earlier run finished, as `scan --resume` measures them, and Save records
  an album that was up to date as finished, as a scan does.
- A click or the wheel does what's under it, and the terminal gets the mouse back at the end.
"""

import hashlib
import os
import re
import shlex
import shutil
import subprocess
import sys
import time
import tomllib
from pathlib import Path

import mutagen

from workdir import draudio, fresh, rsgain, test_albums

DRAUDIO = draudio()
RSGAIN = rsgain()
AUDIO = (".flac", ".m4a", ".mp3", ".ogg", ".opus", ".wav", ".aiff", ".wv", ".oga", ".spx", ".mp2")
# The test data's tui_albums, which main fills in from its draudio-tests.toml.
ALBUMS = []
SOCKET = f"draudio-tui-check-{os.getpid()}"
# The log's first line once the library has loaded. Keys sent before it would find no albums.
LOADED = re.compile(r"\d+ files? in (\d+) albums?")
failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}{'' if ok else ': ' + str(detail)[:500]}", flush=True)
    if not ok:
        failures.append(name)


def tmux(*args, check=False):
    return subprocess.run(["tmux", "-L", SOCKET, "-f", "/dev/null", *args],
                          capture_output=True, text=True, check=check)


def audio_files(root):
    return sorted(p for p in root.rglob("*") if p.is_file() and p.suffix.lower() in AUDIO)


def snapshot(root):
    """Every file and folder under `root`: its kind, size, time and contents."""
    found = {}
    for path in sorted(root.rglob("*")):
        stat = path.lstat()
        digest = hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else ""
        found[str(path.relative_to(root))] = (stat.st_mode, stat.st_size, stat.st_mtime_ns, digest)
    return found


def packets(path):
    lines = subprocess.run(
        ["ffmpeg", "-v", "quiet", "-i", str(path), "-map", "0:a", "-c", "copy", "-f", "framemd5", "-"],
        capture_output=True, text=True,
    ).stdout.splitlines()
    return [line.split(",")[5].strip() for line in lines if line and line[0] != "#"]


def gain_tags(path):
    audio = mutagen.File(path)
    return {k.upper().replace("TXXX:", "").replace("----:COM.APPLE.ITUNES:", ""): str(v)
            for k, v in (audio.tags or {}).items()
            if "REPLAYGAIN" in k.upper() or "R128" in k.upper()}


class Tui:
    """One TUI in a tmux session of its own, with its state in WORK. With `home`, it shares that
    one's state, as a second session of the same user's would."""

    def __init__(self, work, name, music, settings="", home=None, linger=False):
        self.name = name
        self.home = home or work / f"xdg-{name}"
        self.config = work / f"{name}.toml"
        self.config.write_text(f'rsgain_command = "{RSGAIN}"\n{settings}')
        self.env = {"XDG_STATE_HOME": str(self.home / "state"), "XDG_CONFIG_HOME": str(self.home / "config"),
                    "XDG_CACHE_HOME": str(self.home / "cache"), "DRAUDIO_GRAPHICS": "blocks"}
        command = " ".join(["env", *(f"{k}={shlex.quote(v)}" for k, v in self.env.items()),
                            "TERM=xterm-256color", shlex.quote(DRAUDIO), "--config", shlex.quote(str(self.config)),
                            shlex.quote(str(music))])
        if linger:
            # The pane outlives draudio, so what it left the terminal as can be seen.
            command = f"sh -c {shlex.quote(command + '; echo draudio-exited; sleep 60')}"
        tmux("new-session", "-d", "-s", name, "-x", "200", "-y", "60", command, check=True)
        self.pid = int(tmux("list-panes", "-t", name, "-F", "#{pane_pid}").stdout.split()[0])

    def screen(self):
        return tmux("capture-pane", "-p", "-t", self.name).stdout

    def keys(self, *keys, pause=0.3):
        for key in keys:
            tmux("send-keys", "-t", self.name, key)
            time.sleep(pause)

    def mouse(self, button, column, row, pause=0.4):
        """A press, and for a click its release, at a cell counted from 0, in SGR's form, as a
        terminal reports it once asked to."""
        sequence = f"\x1b[<{button};{column + 1};{row + 1}M"
        if button < 64:
            sequence += f"\x1b[<{button};{column + 1};{row + 1}m"
        tmux("send-keys", "-t", self.name, "-H", *(f"{byte:02x}" for byte in sequence.encode()))
        time.sleep(pause)

    def click(self, text, offset=0):
        """Clicks where `text` first shows, `offset` cells into it."""
        for row, line in enumerate(self.screen().splitlines()):
            if text in line:
                return self.mouse(0, line.index(text) + offset, row)
        raise AssertionError(f"{text!r} isn't on the screen:\n{self.screen()}")

    def flag(self, name):
        return tmux("display-message", "-p", "-t", self.name, f"#{{{name}}}").stdout.strip()

    def wait_for(self, text, seconds=600):
        """Until `text` is on the screen, or a match for it if it's a compiled pattern."""
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            screen = self.screen()
            if text.search(screen) if hasattr(text, "search") else text in screen:
                return True
            if not self.alive():
                return False
            time.sleep(0.2)
        return False

    def alive(self):
        """Whether draudio is still running. One that has exited but whose parent hasn't collected
        it yet, a zombie, isn't: a container whose first process is Python never collects one."""
        try:
            stat = Path(f"/proc/{self.pid}/stat").read_text()
        except (FileNotFoundError, ProcessLookupError):  # gone before it was opened, or before it was read
            return False
        return stat[stat.rindex(")") + 2] != "Z"

    def wait_gone(self, seconds=120):
        end = time.monotonic() + seconds
        while self.alive() and time.monotonic() < end:
            time.sleep(0.1)
        return not self.alive()

    def kill_terminal(self):
        """Closes its terminal, as closing the window would: it gets SIGHUP."""
        tmux("kill-session", "-t", self.name)

    @property
    def journal(self):
        return self.home / "state/draudio/journal"

    def entries(self):
        if not self.journal.exists():
            return []
        return [p.name for p in self.journal.iterdir() if p.suffix in (".undo", ".temp", ".partial")]

    def scan(self, *args):
        return self.run("scan", "--jobs", "4", *args)

    def run(self, command, *args):
        """A draudio command with this TUI's settings and state."""
        env = dict(os.environ, **self.env)
        return subprocess.run([DRAUDIO, command, "--config", str(self.config), *map(str, args)],
                              capture_output=True, text=True, env=env)


def copy_albums(testdata, into):
    into.mkdir(parents=True)
    for album in ALBUMS:
        subprocess.run(["cp", "-r", "--reflink=always", str(testdata / album),
                        str(into / album.replace("/", "_"))], check=True)
    return into


def test_looking(testdata, work):
    print("Looking writes nothing")
    music = copy_albums(testdata, work / "looking")
    before = snapshot(music)
    tui = Tui(work, "looking", music)
    check("the library loads", tui.wait_for(LOADED, 120), tui.screen()[-800:])
    tui.keys("a", "i")
    check("listening finishes", tui.wait_for("Listened to", 900), tui.screen()[-800:])
    check("and the rip logs beside an album prove its files", tui.wait_for("proved as ripped", 300),
          tui.screen()[-800:])
    tui.keys("Tab", "v", "v", "Tab", "p")
    check("the graph viewer opens", tui.wait_for("Graph 1 of", 60), tui.screen()[-800:])
    check("and draws a graph", tui.wait_for("kHz", 120), tui.screen()[-800:])
    tui.keys("Right", "Right", "Left", "Down", "Up", "v", "b", "b", "End", "Home", pause=0.6)
    tui.keys("Escape", "/", "C", "K", "Y", "Escape", "?", "x", "s", pause=0.5)
    tui.keys("Escape", pause=0.5)
    tui.keys("q")
    check("it quits", tui.wait_gone(), tui.screen()[-500:])
    after = snapshot(music)
    changed = [name for name in before if before[name] != after.get(name)]
    added = [name for name in after if name not in before]
    check("every file and folder is exactly as it was, times included", not changed, changed[:5])
    check("nothing was added", not added, added[:5])
    check("the settings folder wasn't made", not (tui.home / "config/draudio").exists())


def test_save_matches_scan(testdata, work):
    print("Saving writes exactly what draudio scan writes")
    by_tui = copy_albums(testdata, work / "saved-by-tui")
    by_scan = copy_albums(testdata, work / "saved-by-scan")
    tui = Tui(work, "saving", by_tui)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("a", "c")
    check("calculating finishes", tui.wait_for("Calculated", 900), tui.screen()[-800:])
    tui.keys("w")
    check("saving asks first", tui.wait_for("Save", 10))
    tui.keys("y")
    check("saving finishes", tui.wait_for("Saved", 900), tui.screen()[-800:])
    log = [line.strip("│ ") for line in tui.screen().splitlines() if "·" in line or "Sav" in line]
    tui.keys("q")
    check("it quits", tui.wait_gone())
    scanned = tui.scan(by_scan)
    check("the scan finishes", scanned.returncode in (0, 1), scanned.stdout[-500:])
    files = [p.relative_to(by_tui) for p in audio_files(by_tui)]
    differ = [str(f) for f in files if (by_tui / f).read_bytes() != (by_scan / f).read_bytes()]
    written = sum(1 for f in files if gain_tags(by_tui / f))
    print(f"    {written} of {len(files)} files were written", flush=True)
    check("some were written", written > 0)
    check("every file is byte for byte what the scan made", not differ, (differ[:3], log))
    check("nothing is left in the journal", tui.entries() == [], tui.entries())
    return by_scan


def test_changed_before_save(testdata, work):
    print("A file changed between Calculate and Save")
    music = copy_albums(testdata, work / "changed")
    tui = Tui(work, "changed", music)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("a", "c")
    check("calculating finishes", tui.wait_for("Calculated", 900), tui.screen()[-800:])
    flacs = sorted(music.rglob("*.flac"))
    target = flacs[3]
    tagged = mutagen.File(target)
    tagged["TITLE"] = "Changed by someone else"
    tagged.save()
    time.sleep(0.05)
    kept = {p: p.read_bytes() for p in flacs}
    others = [p for p in audio_files(music) if p.suffix != ".flac"]
    tui.keys("w", "y")
    check("saving finishes", tui.wait_for("Saved", 900), tui.screen()[-800:])
    screen = tui.screen()
    tui.keys("q")
    tui.wait_gone()
    check("it says the file changed since it was calculated", "changed since it was calculated" in screen,
          screen[-800:])
    check("nothing in that album is written", all(p.read_bytes() == kept[p] for p in flacs))
    check("the other albums are", any(gain_tags(p) for p in others))


def test_killed_mid_save(testdata, work, scanned):
    print("A TUI whose terminal is closed in the middle of Save")
    music = copy_albums(testdata, work / "killed")
    originals = {p.relative_to(music): (packets(p), gain_tags(p)) for p in audio_files(music)}
    tui = Tui(work, "killed", music)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("a", "c")
    check("calculating finishes", tui.wait_for("Calculated", 900), tui.screen()[-800:])
    tui.keys("w", "y", pause=0)
    end = time.monotonic() + 120
    while not tui.entries() and time.monotonic() < end:
        time.sleep(0.002)
    under_way = tui.entries()
    tui.kill_terminal()
    check("it dies with its terminal", tui.wait_gone(), tui.pid)
    print(f"    {len(under_way)} edits were under way when it died", flush=True)
    empty = work / "killed-empty"
    empty.mkdir()
    recovered = tui.scan(empty)
    check("the next draudio starts", recovered.returncode == 0, recovered.stdout[-300:] + recovered.stderr[-300:])
    torn, mixed = [], []
    for f, (pkts, tags) in originals.items():
        if packets(music / f) != pkts:
            torn.append(str(f))
        now = gain_tags(music / f)
        if now != tags and now != gain_tags(scanned / f):
            mixed.append(str(f))
    check("every audio packet is as it was", not torn, torn[:3])
    check("every file has all its old gain tags or all the new ones", not mixed, mixed[:3])
    check("nothing is left in the journal", tui.entries() == [], tui.entries())
    check("no copy is left in the folders", not list(music.rglob(".draudio-*")))
    rest = tui.scan(music)
    check("a scan finishes the job", rest.returncode in (0, 1), rest.stdout[-400:])
    differ = [str(f) for f in originals if (music / f).read_bytes() != (scanned / f).read_bytes()]
    check("and every file ends up as an undisturbed scan leaves it", not differ, differ[:3])


def test_quit_mid_save(testdata, work):
    print("q in the middle of Save")
    music = copy_albums(testdata, work / "quit")
    tui = Tui(work, "quit", music)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("a", "c")
    check("calculating finishes", tui.wait_for("Calculated", 900), tui.screen()[-800:])
    tui.keys("w", "y", pause=0.05)
    tui.keys("q", pause=0)
    check("it says it's finishing first", tui.wait_for("Stopping", 20), tui.screen()[-500:])
    check("then it quits", tui.wait_gone(900))
    albums = {}
    for path in audio_files(music):
        albums.setdefault(path.parent, []).append(bool(gain_tags(path)))
    half = [str(a.relative_to(music)) for a, tagged in albums.items() if any(tagged) and not all(tagged)]
    check("no album is half written", not half, half)
    check("nothing is left in the journal", tui.entries() == [], tui.entries())


def test_drawing_graphs(testdata, work):
    print("d draws graphs beside the files, and nothing else")
    music = copy_albums(testdata, work / "graphs")
    before = snapshot(music)
    tui = Tui(work, "graphs", music)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("a", "d")
    check("it asks first", tui.wait_for("Draw a graph beside each", 10), tui.screen()[-500:])
    tui.keys("y")
    check("drawing finishes", tui.wait_for("Drew graphs of", 900), tui.screen()[-800:])
    tui.keys("q")
    tui.wait_gone()
    after = snapshot(music)
    # Folders gain the graphs, so only files are compared.
    changed = [name for name in before if before[name][3] and before[name] != after.get(name)]
    added = sorted(name for name in after if name not in before)
    audio = [name for name in before if Path(name).suffix.lower() in AUDIO]
    check("every file that was there is exactly as it was", not changed, changed[:5])
    check("a graph was added beside each audio file, and nothing else",
          sorted(added) == sorted(str(Path(n).with_name(Path(n).stem + "-spectrograph.png")) for n in audio),
          (added[:3], len(added), len(audio)))


def retagged(source, target, tags):
    """A copy of `source` with only its MusicBrainz and gain tags changed: those it had go, and
    `tags` are set."""
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, target)
    target.chmod(0o644)
    audio = mutagen.File(target)
    for key in list(audio.keys()):
        upper = key.upper()
        if upper.startswith(("MUSICBRAINZ_", "REPLAYGAIN_", "R128_")) or upper in (
                "ALBUM", "ARTIST", "ALBUMARTIST", "ALBUM ARTIST", "DISCNUMBER", "DISCTOTAL", "TOTALDISCS",
                "TRACKNUMBER", "TRACKTOTAL", "TOTALTRACKS"):
            del audio[key]
    audio.update(tags)
    audio.save()


def test_discs_apart(testdata, work):
    print("B takes a release's discs apart and puts them together again")
    release = "5d3a4f0e-1c2b-4a5d-9e8f-00000000b0c5"
    music = work / "discs"
    flacs = sorted((testdata / ALBUMS[0]).rglob("*.flac"))[:6]
    assert len(flacs) == 6
    discs = {1: [], 2: []}
    for index, flac in enumerate(flacs[:4]):
        disc, track = index // 2 + 1, index % 2 + 1
        target = music / "Paper Lanterns Box" / f"DISC 0{disc}" / f"0{disc}-0{track}.flac"
        retagged(flac, target, {"ALBUM": "Paper Lanterns Box", "ARTIST": "Paper Lanterns",
                                "ALBUMARTIST": "Paper Lanterns", "MUSICBRAINZ_ALBUMID": release,
                                "DISCNUMBER": f"{disc}/2", "TRACKNUMBER": str(track)})
        discs[disc].append(target)
    for index, flac in enumerate(flacs[4:]):
        retagged(flac, music / "Second Wind" / f"0{index + 1}.flac",
                 {"ALBUM": "Second Wind", "ARTIST": "Brackish", "ALBUMARTIST": "Brackish",
                  "TRACKNUMBER": str(index + 1)})
    tui = Tui(work, "discs", music)
    check("the library loads", tui.wait_for(LOADED, 120), tui.screen()[-800:])
    check("the release is one album", "6 files in 2 albums" in tui.screen(), tui.screen()[-800:])
    # Brackish, Second Wind, Paper Lanterns, Paper Lanterns Box.
    tui.keys("Down", "c")
    check("one album calculates", tui.wait_for("Calculated 1 of 1", 600), tui.screen()[-800:])
    check("and would change", "2 would change" in tui.screen(), tui.screen()[-800:])
    tui.keys("Down", "Down", "B", pause=0.5)
    check("B takes the box's discs apart", tui.wait_for("Paper Lanterns Box (disc 2)", 30)
          and "Paper Lanterns Box (disc 1)" in tui.screen(), tui.screen()[-1500:])
    screen = tui.screen()
    check("the album calculated before is still calculated", "2 would change" in screen
          and "calculate again" not in screen, screen[-1500:])
    check("the release is saved in discs_apart", f'discs_apart = ["{release}"]' in tui.config.read_text(),
          tui.config.read_text())
    tui.keys("a", "c")
    check("all three calculate", tui.wait_for("Calculated 3 of 3", 600), tui.screen()[-800:])
    tui.keys("w")
    check("saving asks first", tui.wait_for("Save", 10))
    tui.keys("y")
    check("saving finishes", tui.wait_for("Saved", 600), tui.screen()[-800:])
    tui.keys("q")
    check("it quits", tui.wait_gone(), tui.screen()[-500:])
    gains = {disc: {(mutagen.File(f).get("REPLAYGAIN_ALBUM_GAIN") or [None])[0] for f in files}
             for disc, files in discs.items()}
    check("each disc has one album gain of its own", all(len(g) == 1 and None not in g for g in gains.values())
          and gains[1] != gains[2], gains)
    again = tui.scan("--dry-run", music)
    check("the very ones draudio scan gives under the same settings", again.returncode == 0
          and "Would change 0 files" in again.stdout, again.stdout[-500:])

    # Started with the release apart, and put together again.
    tui = Tui(work, "discs-together", music, f'discs_apart = ["{release}"]\n')
    check("apart from the start", tui.wait_for(LOADED, 120) and "6 files in 3 albums" in tui.screen(),
          tui.screen()[-800:])
    # Brackish, Second Wind, Paper Lanterns, Paper Lanterns Box (disc 1), (disc 2).
    tui.keys("Down", "Down", "Down", "B", pause=0.5)
    check("B puts them together again", tui.wait_for("are one album again", 30)
          and "(disc 1)" not in tui.screen(), tui.screen()[-1500:])
    check("and takes the release out of discs_apart",
          "discs_apart" not in tomllib.loads(tui.config.read_text()), tui.config.read_text())
    tui.keys("a", "c")
    check("both calculate", tui.wait_for("Calculated 2 of 2", 600), tui.screen()[-800:])
    tui.keys("w")
    check("saving asks first", tui.wait_for("Save", 10))
    tui.keys("y")
    check("saving finishes", tui.wait_for("Saved", 600), tui.screen()[-800:])
    tui.keys("q")
    check("it quits", tui.wait_gone(), tui.screen()[-500:])
    gains = {(mutagen.File(f).get("REPLAYGAIN_ALBUM_GAIN") or [None])[0] for f in discs[1] + discs[2]}
    check("the whole release has one album gain", len(gains) == 1 and None not in gains, gains)
    again = tui.scan("--dry-run", music)
    check("the very one draudio scan gives", again.returncode == 0 and "Would change 0 files" in again.stdout,
          again.stdout[-500:])


def contents(root):
    return {str(p.relative_to(root)): p.read_bytes() for p in audio_files(root)}


def test_undo(testdata, work):
    print("u undoes a run, and an undo, as draudio undo does")
    by_tui = copy_albums(testdata, work / "undone-by-tui")
    by_cli = copy_albums(testdata, work / "undone-by-cli")
    originals = {str(p.relative_to(by_tui)): gain_tags(p) for p in audio_files(by_tui)}
    # The command line keeps a state of its own, so its undo can't pick the TUI's runs. Its TUI is
    # only for its settings and state, and goes at once.
    cli = Tui(work, "undo-cli", by_cli)
    cli.kill_terminal()
    cli.wait_gone()
    scanned = cli.scan(by_cli)
    check("the scan finishes", scanned.returncode in (0, 1), scanned.stdout[-500:])

    tui = Tui(work, "undo", by_tui)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("a", "c")
    check("calculating finishes", tui.wait_for("Calculated", 900), tui.screen()[-800:])
    tui.keys("w", "y")
    check("saving finishes", tui.wait_for(re.compile(r"Saved \d+ of"), 900), tui.screen()[-800:])
    check("it saved what the scan did", contents(by_tui) == contents(by_cli))

    tui.keys("u")
    check("u lists the runs", tui.wait_for("Undo a run", 20) and "files written in" in tui.screen(),
          tui.screen()[-1500:])
    tui.keys("Enter")
    check("enter asks first", tui.wait_for("Put back what", 10), tui.screen()[-1500:])
    tui.keys("y")
    check("the undo finishes", tui.wait_for(re.compile(r"Put back \d+ files"), 900), tui.screen()[-1500:])
    check("the albums are as they were before", "no gain tags" in tui.screen(), tui.screen()[-2500:])
    undone = cli.run("undo")
    check("draudio undo finishes", undone.returncode == 0, undone.stdout[-500:] + undone.stderr[-500:])
    differ = [f for f, data in contents(by_tui).items() if data != (by_cli / f).read_bytes()]
    check("every file is byte for byte what draudio undo made", not differ, differ[:3])
    back = {f: gain_tags(by_tui / f) for f in originals}
    check("every gain tag is as it was", back == originals,
          [f for f in originals if back[f] != originals[f]][:3])
    check("nothing is left in the journal", tui.entries() == [], tui.entries())

    # And the undo undone, which puts the run's values back on.
    tui.keys("u")
    check("the undo is listed, newest", tui.wait_for("undid ", 20), tui.screen()[-1500:])
    tui.keys("Home", "Enter")
    check("it says what undoing an undo does", tui.wait_for("That was an undo of", 10),
          tui.screen()[-1500:])
    tui.keys("y")
    end = time.monotonic() + 900
    while time.monotonic() < end and not (tui.run("undo", "--list").stdout.count(": undid ") == 2
                                           and "Putting back" not in tui.screen()):
        time.sleep(0.5)
    check("the undo of the undo finishes", re.search(r"Put back \d+ files", tui.screen()), tui.screen()[-1500:])
    listed = cli.run("undo", "--list").stdout
    name = re.search(r"^(\S+\.jsonl): undid", listed, re.M)
    check("draudio undo --list shows the command line's undo", name is not None, listed)
    redone = cli.run("undo", name.group(1)) if name else None
    check("draudio undo of that undo finishes", redone is not None and redone.returncode == 0,
          redone and redone.stdout[-500:])
    tui.keys("q")
    check("it quits", tui.wait_gone(), tui.screen()[-500:])
    differ = [f for f, data in contents(by_tui).items() if data != (by_cli / f).read_bytes()]
    check("undone twice, every file is byte for byte what draudio undo made", not differ, differ[:3])
    listed = tui.run("undo", "--list").stdout
    check("draudio undo --list shows both of the TUI's undos", listed.count(": undid ") == 2, listed)


def test_resume(testdata, work):
    print("r selects what no earlier run finished, and Save records what was up to date")
    music = copy_albums(testdata, work / "resume")
    first = sorted(p for p in music.iterdir() if p.is_dir())[0]
    # Only for its settings and state, at first.
    tui = Tui(work, "resume", music)
    tui.kill_terminal()
    tui.wait_gone()
    scanned = tui.scan(first)
    check("a scan of one album finishes", scanned.returncode in (0, 1), scanned.stdout[-500:])
    # Touched since, its tags are up to date but no run finished it as it is now.
    later = time.time() + 5
    for path in audio_files(first):
        os.utime(path, (later, later))

    tui = Tui(work, "resume", music, home=tui.home)
    check("the library loads", tui.wait_for(LOADED, 120))
    albums = int(LOADED.search(tui.screen()).group(1))
    time.sleep(2)
    tui.keys("r")
    check("r selects every album, none being finished as it is now",
          tui.wait_for(f"Selected {albums} albums no earlier run finished", 10), tui.screen()[-800:])
    tui.keys("c")
    check("calculating finishes", tui.wait_for("Calculated", 900), tui.screen()[-800:])
    check("the album scanned is up to date", "up to date" in tui.screen(), tui.screen()[-2500:])
    tui.keys("w", "y")
    check("saving finishes", tui.wait_for(re.compile(r"Saved \d+ of \d+ albums, 1 of them up to date"), 900),
          tui.screen()[-800:])
    tui.keys("q")
    check("it quits", tui.wait_gone())

    tui = Tui(work, "resume", music, home=tui.home)
    check("the library loads", tui.wait_for(LOADED, 120))
    check("every album shows it's finished", tui.wait_for("finished by an earlier run", 20), tui.screen()[-2500:])
    tui.keys("r")
    check("r selects none", tui.wait_for(f"Selected 0 albums no earlier run finished. {albums} albums "
                                         "finished", 10), tui.screen()[-800:])
    tui.keys("q")
    tui.wait_gone()
    resumed = tui.scan("--resume", "--dry-run", music)
    check("scan --resume passes over the same", f"{albums} albums skipped, finished by an earlier run"
          in resumed.stdout, resumed.stdout[-800:])


def test_mouse(testdata, work):
    print("A click or the wheel does what's under it")
    music = copy_albums(testdata, work / "mouse")
    before = snapshot(music)
    tui = Tui(work, "mouse", music, linger=True)
    check("the library loads", tui.wait_for(LOADED, 120))
    check("the terminal is asked for clicks and the wheel, in SGR's form",
          tui.flag("mouse_standard_flag") == "1" and tui.flag("mouse_sgr_flag") == "1",
          (tui.flag("mouse_standard_flag"), tui.flag("mouse_sgr_flag")))
    # tmux's any flag is any of them; its all flag is movement, and its button flag dragging.
    check("and not for movement", tui.flag("mouse_all_flag") == "0" and tui.flag("mouse_button_flag") == "0",
          (tui.flag("mouse_all_flag"), tui.flag("mouse_button_flag")))
    tui.click("[ ]", 1)
    check("a click on an album's box selects it", tui.wait_for("1 of", 5), tui.screen()[:600])
    tui.click("/none", 1)
    check("a click on a key below presses it", "selected" not in tui.screen().splitlines()[1], tui.screen()[:600])
    tui.click(" help ")
    check("help opens", tui.wait_for("Any key or click closes this", 5), tui.screen()[-1500:])
    tui.mouse(0, 5, 5)
    check("and a click closes it", "Any key or click" not in tui.screen(), tui.screen()[-1500:])
    review = tui.screen().splitlines()[2]
    rows = [i for i, line in enumerate(tui.screen().splitlines()) if "[ ]" in line]
    tui.mouse(65, 3, rows[0])
    check("the wheel over the library moves through it", tui.screen().splitlines()[2] != review,
          (review, tui.screen().splitlines()[2]))
    tui.keys("q")
    check("it quits", tui.wait_for("draudio-exited", 30), tui.screen()[-500:])
    check("the terminal has the mouse back", tui.flag("mouse_any_flag") == "0" and tui.flag("mouse_sgr_flag") == "0",
          (tui.flag("mouse_any_flag"), tui.flag("mouse_sgr_flag")))
    tui.kill_terminal()
    after = snapshot(music)
    check("nothing was touched", before == after)


def running_under(folder):
    """The processes whose command line names something in `folder`."""
    found = []
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit():
            try:
                command = (entry / "cmdline").read_bytes()
            except OSError:
                continue
            if str(folder).encode() in command:
                found.append(entry.name)
    return found


def test_compare(testdata, work):
    print("C compares two albums as draudio compare does")
    music = work / "compare"
    music.mkdir()
    first, second = music / "1 first copy", music / "2 second copy"
    for copy in (first, second):
        subprocess.run(["cp", "-r", "--reflink=always", str(testdata / ALBUMS[0]), str(copy)], check=True)
    before = snapshot(music)
    tui = Tui(work, "compare", music)
    check("the library loads", tui.wait_for(LOADED, 120))
    tui.keys("C")
    check("with none selected it says to select two", tui.wait_for("Select two albums", 10), tui.screen()[-800:])
    tui.keys("a", "C")
    check("it compares them, and the report opens", tui.wait_for("Bit for bit", 600), tui.screen()[-2500:])
    shown = tui.screen()
    check("the report is the Compare screen's", " Compare " in shown, shown[-2500:])
    # The album folders themselves, as the TUI names them, which may be under the copies.
    folders = [audio_files(copy)[0].parent for copy in (first, second)]
    printed = tui.run("compare", *folders)
    check("draudio compare says they're bit for bit", printed.returncode == 0, printed.stdout[-800:])
    lines = [line.rstrip() for line in shown.splitlines()]
    missing = [line for line in printed.stdout.splitlines()
               if line.strip() and not any(line.rstrip() in shown_line for shown_line in lines)]
    check("every line draudio compare prints is on the screen", not missing, missing[:3])
    tui.keys("v")
    check("v shows the whole report, as -v does", tui.wait_for("Each of A's files", 10), tui.screen()[-2500:])
    tui.keys("Escape")
    check("esc closes it, and the log keeps the verdict",
          tui.wait_for(re.compile(r": Bit for bit: every file of A is a file of B"), 10)
          and "Compared 2 of 2 albums" in tui.screen(), tui.screen()[-800:])
    check("nothing was written", snapshot(music) == before)

    # Quitting doesn't wait for a comparison, which only reads.
    tui.keys("C", pause=0.5)
    check("a second comparison starts", "Comparing" in tui.screen(), tui.screen()[-800:])
    tui.keys("Escape", "q", pause=0.1)
    check("q quits at once, mid-comparison", tui.wait_gone(10), tui.screen()[-800:])
    end = time.monotonic() + 10
    while running_under(music) and time.monotonic() < end:
        time.sleep(0.2)
    check("no decoder is left running", not running_under(music), running_under(music))
    check("still nothing was written", snapshot(music) == before)


def main():
    testdata, work = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    assert not str(work).startswith("/mnt") and not str(testdata).startswith("/mnt"), "local files only"
    assert testdata != work and testdata not in work.parents, "WORK can't be inside the test data"
    testdata, albums = test_albums(testdata)
    ALBUMS[:] = albums["tui_albums"]
    work = fresh(work)
    try:
        test_looking(testdata, work)
        scanned = test_save_matches_scan(testdata, work)
        test_changed_before_save(testdata, work)
        test_killed_mid_save(testdata, work, scanned)
        test_quit_mid_save(testdata, work)
        test_drawing_graphs(testdata, work)
        test_discs_apart(testdata, work)
        test_undo(testdata, work)
        test_resume(testdata, work)
        test_mouse(testdata, work)
        test_compare(testdata, work)
    finally:
        tmux("kill-server")
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
