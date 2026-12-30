#!/usr/bin/env python3
"""The TUI's graph viewer in real terminals, on a headless GNOME Shell of its own. Nothing reaches
the desktop: the Shell gets a private D-Bus session, its own Wayland display, and a runtime folder,
GSettings and XDG folders in WORK, as does everything its bus starts, and the music is a local
copy. Each run checks that the desktop's own mounts are still there after it.

    terminal_check.py TESTDATA WORK

TESTDATA is the test data folder, whose draudio-tests.toml names a damaged MP3 to draw. WORK is
deleted before and after, so it has to be empty or made by one of these scripts. Needs gnome-shell,
dbus-run-session and PIL; foot and Ghostty are each tested if they're installed.

For each terminal it checks that draudio picks the right way to draw by asking (Sixel in foot,
kitty's protocol in Ghostty), that the picture it sends is pixel for pixel the graph `draudio
inspect --graphs` saves at that size (to within a step of 2.55 in each colour in Sixel, which gives
colours in hundredths), that the picture shows on the screen where it was sent, unscaled, that b swaps it
for blocks and back to the very same pixels, that closing the viewer leaves nothing behind, and
that the music is untouched. foot is also run at a scale of 2, where the picture still has to
be drawn pixel for pixel, unscaled, so that it's sharp.

What's sent is recorded by a pty relay in this script, which copies the window's size in cells and
pixels to draudio, so draudio sees what it would in the terminal itself. Sixel is decoded by this
script too: ImageMagick 7's reader can't read even its own Sixel.
"""

import base64
import fcntl
import hashlib
import io
import os
import pty
import re
import select
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import termios
import time
import tty
from pathlib import Path

# The script runs itself again with `python3 -I`, for the relay and inside the Shell, and -I leaves
# the script's own folder off the path, so it's put back for workdir.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from workdir import draudio, fresh, mounts_under, test_albums  # noqa: E402

DRAUDIO = draudio()
FILES = 10
# The test data's damaged_mp3, by name, which main fills in from its draudio-tests.toml.
DAMAGED = ""
DISPLAY = "draudio-check-wl"
failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}{'' if ok else ': ' + str(detail)[:400]}", flush=True)
    if not ok:
        failures.append(name)


# The relay: draudio runs on a pty of its own, and everything it writes is kept.

def relay(log_path, argv):
    def copy_size(*_):
        size = fcntl.ioctl(sys.stdin.fileno(), termios.TIOCGWINSZ, b"\0" * 8)
        fcntl.ioctl(master, termios.TIOCSWINSZ, size)
        Path(log_path + ".size").write_text(" ".join(map(str, struct.unpack("4H", size))))
        if pid:
            os.kill(pid, signal.SIGWINCH)

    pid = 0
    pid, master = pty.fork()
    if pid == 0:
        os.execvp(argv[0], argv)
    copy_size()
    signal.signal(signal.SIGWINCH, copy_size)
    saved = termios.tcgetattr(sys.stdin.fileno())
    tty.setraw(sys.stdin.fileno())
    try:
        with open(log_path, "wb") as log:
            while True:
                try:
                    ready, _, _ = select.select([master, sys.stdin.fileno()], [], [])
                except InterruptedError:
                    continue
                if master in ready:
                    try:
                        data = os.read(master, 1 << 16)
                    except OSError:
                        break
                    if not data:
                        break
                    log.write(data)
                    log.flush()
                    os.write(sys.stdout.fileno(), data)
                if sys.stdin.fileno() in ready:
                    data = os.read(sys.stdin.fileno(), 1 << 16)
                    if not data:
                        break
                    os.write(master, data)
    finally:
        termios.tcsetattr(sys.stdin.fileno(), termios.TCSAFLUSH, saved)
    os.waitpid(pid, 0)


# The inside: run in dbus-run-session, so the bus is private.

def inner(terminal, run_name, work, steps, monitor, scale):
    import gi
    gi.require_version("Gio", "2.0")
    from gi.repository import Gio, GLib

    # GSettings in a file of WORK's, made new for each Shell, saying the "Welcome to Fedora" dialog
    # was shown: since Fedora 45, a Shell whose settings are empty puts it over the terminal, where
    # it takes the keys meant for draudio (seen in foot at scale 2).
    keyfile = work / "shell/config/glib-2.0/settings/keyfile"
    keyfile.parent.mkdir(parents=True, exist_ok=True)
    keyfile.write_text("[org/gnome/shell]\nwelcome-dialog-last-shown-version='999999'\n")
    # The session's own environment, from session_env, which the bus gives what it starts too.
    env = dict(os.environ)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert not (runtime / DISPLAY).exists(), f"{runtime / DISPLAY} is already in use"
    shell = subprocess.Popen(["gnome-shell", "--headless", "--wayland", "--no-x11", "--virtual-monitor", monitor,
                              "--wayland-display", DISPLAY], env=env, stdout=open(work / "shell.log", "w"),
                             stderr=subprocess.STDOUT)
    for _ in range(200):
        if (runtime / DISPLAY).exists():
            break
        time.sleep(0.1)
    time.sleep(4)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    for name in ("org.gnome.Screenshot", "org.gnome.SettingsDaemon.MediaKeys"):
        bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "RequestName",
                      GLib.Variant("(su)", (name, 4)), GLib.VariantType("(u)"), 0, -1, None)

    def call(name, path, iface, method, args=None, reply=None):
        return bus.call_sync(name, path, iface, method, args, reply, 0, 20000, None)

    if scale != 1:
        serial, monitors, _, _ = call("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig",
                                      "org.gnome.Mutter.DisplayConfig", "GetCurrentState").unpack()
        (connector, *_), modes, _ = monitors[0]
        current = next(mode for mode in modes if mode[6].get("is-current"))
        config = [(0, 0, float(scale), 0, True, [(connector, current[0], {})])]
        call("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig", "org.gnome.Mutter.DisplayConfig",
             "ApplyMonitorsConfig", GLib.Variant("(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, config, {})))
        time.sleep(2)

    session = call("org.gnome.Mutter.RemoteDesktop", "/org/gnome/Mutter/RemoteDesktop",
                   "org.gnome.Mutter.RemoteDesktop", "CreateSession", None, GLib.VariantType("(o)")).unpack()[0]
    call("org.gnome.Mutter.RemoteDesktop", session, "org.gnome.Mutter.RemoteDesktop.Session", "Start")
    keysyms = {"Escape": 0xff1b, "Right": 0xff53, "Left": 0xff51, "Up": 0xff52, "Down": 0xff54,
               "Return": 0xff0d, "Shift_L": 0xffe1}

    def key(name):
        sym = keysyms.get(name, ord(name[0]))
        for pressed in (True, False):
            call("org.gnome.Mutter.RemoteDesktop", session, "org.gnome.Mutter.RemoteDesktop.Session",
                 "NotifyKeyboardKeysym", GLib.Variant("(ub)", (sym, pressed)))
            time.sleep(0.03)

    def shot(path):
        call("org.gnome.Shell.Screenshot", "/org/gnome/Shell/Screenshot", "org.gnome.Shell.Screenshot",
             "Screenshot", GLib.Variant("(bbs)", (False, False, str(path))), GLib.VariantType("(bs)"))

    # Out of the Overview the Shell starts in, before the terminal takes the keys.
    for keysym in ("Shift_L", "Escape", "Escape"):
        key(keysym)
        time.sleep(0.3)

    tui = [sys.executable, "-I", str(Path(__file__).resolve()), "--relay", str(work / f"{run_name}.sent"), "--",
           "env", f"XDG_CONFIG_HOME={work / 'tui/config'}", f"XDG_STATE_HOME={work / 'tui/state'}",
           f"XDG_CACHE_HOME={work / 'tui/cache'}", DRAUDIO, "--config", str(work / "config.toml"),
           str(work / "music")]
    term_env = dict(env, WAYLAND_DISPLAY=DISPLAY)
    if terminal == "foot":
        command = ["foot", "--fullscreen", *tui]
    else:
        command = ["ghostty", "--fullscreen=true", "--window-decoration=false", "-e", *tui]
    term = subprocess.Popen(command, env=term_env, stdout=open(work / f"{terminal}.log", "w"),
                            stderr=subprocess.STDOUT)
    time.sleep(5)
    try:
        for step in steps:
            if step.startswith("shot:"):
                shot(work / step[5:])
            elif step.startswith("sleep:"):
                time.sleep(float(step[6:]))
            else:
                key(step[4:])
                time.sleep(0.15)
    finally:
        term.terminate()
        term.wait(10)
        shell.terminate()
        shell.wait(20)


# The outside: set up, run each terminal, and judge what came back.

def decode_sixel(data):
    """(width, height, rows of (r, g, b)) from the first Sixel in `data`, with None where nothing
    was drawn."""
    start = data.index(b"\x1bP")
    body = data[data.index(b"q", start) + 1: data.index(b"\x1b\\", start)].decode("latin-1")
    raster = re.match(r'"(\d+);(\d+);(\d+);(\d+)', body)
    width, height = int(raster[3]), int(raster[4])
    pixels = [[None] * width for _ in range(height)]
    palette, colour, x, band, at = {}, 0, 0, 0, raster.end()
    command = re.compile(r"#(\d+)(?:;2;(\d+);(\d+);(\d+))?|!(\d+)(.)|([?-~])|(\$)|(-)")
    while at < len(body):
        found = command.match(body, at)
        if not found:
            at += 1
            continue
        at = found.end()
        number, r, g, b, repeat, repeated, single, back, down = found.groups()
        if number is not None:
            colour = int(number)
            if r is not None:
                palette[colour] = tuple(round(int(v) * 255 / 100) for v in (r, g, b))
        elif back:
            x = 0
        elif down:
            x, band = 0, band + 6
        else:
            count, char = (int(repeat), repeated) if repeat else (1, single)
            bits = ord(char) - 63
            for row in range(6):
                if bits >> row & 1 and band + row < height:
                    line = pixels[band + row]
                    for column in range(x, min(x + count, width)):
                        line[column] = palette[colour]
            x += count
    return width, height, pixels


def kitty_png(data):
    """The PNG in the first image kitty's protocol was sent, put back together from its chunks."""
    first = data.index(b"\x1b_Ga=T")
    chunks, at = [], first
    while True:
        end = data.index(b"\x1b\\", at)
        control, _, payload = data[at + 3:end].partition(b";")
        chunks.append(payload)
        if b"m=1" not in control:
            break
        at = data.index(b"\x1b_G", end)
    return base64.b64decode(b"".join(chunks))


def differs(a, b):
    """The most any channel of any pixel differs by, between two images of one size."""
    from PIL import ImageChops
    return max(high for _, high in ImageChops.difference(a, b).getextrema())


def find_picture(screen, picture, near, reach, tolerance):
    """Where `picture` is on `screen`, to within `tolerance` in each channel, looking within
    `reach` pixels of `near`. None if it isn't there."""
    width, height = picture.size
    corner = picture.crop((0, 0, 24, 24))
    best = None
    for y in range(max(0, near[1] - reach), min(screen.height - height, near[1] + reach) + 1):
        for x in range(max(0, near[0] - reach), min(screen.width - width, near[0] + reach) + 1):
            if differs(screen.crop((x, y, x + 24, y + 24)), corner) <= tolerance:
                if differs(screen.crop((x, y, x + width, y + height)), picture) <= tolerance:
                    return x, y
    return best


def where_sent(data, at, size_file):
    """Where on the screen, in pixels, the picture sent at `at` was put: the cursor's cell before it,
    times the size of a cell."""
    moves = list(re.finditer(rb"\x1b\[(\d+);(\d+)H", data[:at]))
    rows, columns, width, height = map(int, size_file.read_text().split())
    row, column = int(moves[-1][1]), int(moves[-1][2])
    return (column - 1) * width // columns, (row - 1) * height // rows


def same_pixels(a, b):
    from PIL import ImageChops
    return a.size == b.size and ImageChops.difference(a.convert("RGB"), b.convert("RGB")).getbbox() is None


def reference(work, width, height, name):
    """The graph `draudio inspect --graphs` saves for the damaged MP3 at this size."""
    from PIL import Image
    config = work / f"graphs-{name}.toml"
    config.write_text(f"[graphs]\nwidth = {width}\nheight = {height}\n")
    out = work / f"graphs-{name}"
    env = dict(os.environ, XDG_STATE_HOME=str(work / "tui/state"), XDG_CONFIG_HOME=str(work / "tui/config"))
    subprocess.run([DRAUDIO, "inspect", "--config", str(config), "--graphs", str(out), str(work / "music" / DAMAGED)],
                   capture_output=True, env=env)
    found = sorted(out.rglob("*.png"))
    return Image.open(found[0]).convert("RGB") if found else None


def snapshot(root):
    return {str(p.relative_to(root)): (p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).hexdigest())
            for p in sorted(root.rglob("*")) if p.is_file()}


def session_env(work, runtime):
    """The private session's environment, which its bus hands on to everything it starts: the
    document portal, gvfs, dconf and the rest, as well as the Shell. Each gets a runtime folder of
    WORK's. In the desktop's, the session's document portal and gvfs mount where the desktop's own
    are, and take the desktop's with them when the session ends: every Flatpak then fails to start
    until the desktop's portal is restarted, since each needs its documents at doc/. They get
    WORK's XDG folders too, not the user's settings and data, and no way to the desktop's display
    or sound."""
    env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime), GSETTINGS_BACKEND="keyfile",
               PULSE_SERVER="unix:/nonexistent", XDG_CONFIG_HOME=str(work / "shell/config"),
               XDG_DATA_HOME=str(work / "shell/data"), XDG_CACHE_HOME=str(work / "shell/cache"),
               XDG_STATE_HOME=str(work / "shell/state"))
    for name in ("WAYLAND_DISPLAY", "DISPLAY", "DBUS_SESSION_BUS_ADDRESS"):
        env.pop(name, None)
    return env


def end_session(runtime):
    """Unmounts what the session left mounted in its runtime folder and deletes the folder. Returns
    what's still mounted, if anything is, and then leaves the folder, since deleting it would reach
    into the mounts. Its document portal unmounts its own when the bus goes, so it's waited for."""
    for _ in range(100):
        if not mounts_under(runtime):
            break
        time.sleep(0.1)
    fusermount = shutil.which("fusermount3") or shutil.which("fusermount")
    for point in sorted(mounts_under(runtime), key=lambda p: len(p.parts), reverse=True):
        if fusermount:
            subprocess.run([fusermount, "-u", "-z", str(point)], capture_output=True)
    left = sorted(map(str, mounts_under(runtime)))
    if not left:
        shutil.rmtree(runtime, ignore_errors=True)
    return left


def run_terminal(work, terminal, scale=1):
    from PIL import Image
    label = terminal if scale == 1 else f"{terminal} at scale {scale}"
    print(f"{label}")
    name = terminal if scale == 1 else f"{terminal}-x{scale}"
    runtime = work / f"run-{name}"
    runtime.mkdir(mode=0o700)
    # A Unix socket's path can't be longer than 107 bytes, and the Shell's is the longest.
    assert len(os.fsencode(runtime / DISPLAY)) < 96, f"{runtime} is too long a path for the sockets in it"
    desktop = Path(os.environ["XDG_RUNTIME_DIR"]) if os.environ.get("XDG_RUNTIME_DIR") else None
    desktop_mounts = mounts_under(desktop) if desktop else {}
    for old in work.glob(f"{name}-*.png"):
        old.unlink()
    rights = sorted(p.name for p in (work / "music").glob("*.mp3")).index(DAMAGED)
    steps = ["sleep:3", f"shot:{name}-1-library.png", "key:p", "sleep:6", f"shot:{name}-2-first.png"]
    steps += ["key:Right"] * rights + ["sleep:7", f"shot:{name}-3-rio.png", "key:b", "sleep:4",
                                       f"shot:{name}-4-blocks.png", "key:b", "sleep:6", f"shot:{name}-5-back.png",
                                       "key:Escape", "sleep:3", f"shot:{name}-6-closed.png", "key:q", "sleep:2"]
    sent = work / f"{name}.sent"
    sent.unlink(missing_ok=True)
    with open(work / f"{name}-session.log", "w") as log:
        subprocess.run(["dbus-run-session", "--", sys.executable, "-I", str(Path(__file__).resolve()), "--inner",
                        terminal, name, str(work), str(scale), *steps], timeout=600, stdout=log,
                       stderr=subprocess.STDOUT, env=session_env(work, runtime))
    left = end_session(runtime)
    check(f"{label}: nothing the session mounted is left", not left, left)
    if desktop:
        # Only what was there before has to be there still, the very same mount: the desktop may
        # mount something of its own meanwhile.
        now = mounts_under(desktop)
        gone = sorted(str(point) for point, mount in desktop_mounts.items() if now.get(point) != mount)
        check(f"{label}: the desktop's own mounts in {desktop} are still there", not gone, gone)
    shots = {key: work / f"{name}-{key}.png" for key in
             ("1-library", "2-first", "3-rio", "4-blocks", "5-back", "6-closed")}
    check(f"{label}: every screenshot was taken", all(p.exists() for p in shots.values()),
          [k for k, p in shots.items() if not p.exists()])
    check(f"{label}: what draudio sent was recorded", sent.exists())
    if not all(p.exists() for p in shots.values()) or not sent.exists():
        return None
    data = sent.read_bytes()
    picture, at, tolerance = None, None, 0
    if terminal == "foot":
        check(f"{label}: draudio chose Sixel by asking", b"\x1bP" in data and b"\x1b_Ga=T" not in data)
        if b"\x1bP" in data:
            # The last picture sent is the damaged MP3's, shown again after blocks.
            at = data.rfind(b"\x1bP")
            width, height, pixels = decode_sixel(data[at:])
            undrawn = sum(row.count(None) for row in pixels)
            check(f"{label}: the Sixel draws every one of its {width}x{height} pixels", undrawn == 0, undrawn)
            picture = Image.new("RGB", (width, height))
            picture.putdata([pixel or (255, 0, 255) for row in pixels for pixel in row])
            # Sixel gives colours in hundredths, so a channel can be off by up to 2 of 255.
            tolerance = 2
    else:
        check(f"{label}: draudio chose kitty's protocol by asking", b"\x1b_Ga=T" in data and b"\x1bP" not in data)
        if b"\x1b_Ga=T" in data:
            at = data.rfind(b"\x1b_Ga=T")
            picture = Image.open(io.BytesIO(kitty_png(data[at:]))).convert("RGB")
            check(f"{label}: draudio deletes its pictures when it takes them down", b"\x1b_Ga=d" in data)
    if picture is not None:
        expected = reference(work, picture.width, picture.height, name)
        off = None if expected is None or expected.size != picture.size else differs(picture, expected)
        precision = " to within Sixel's colours" if tolerance else ""
        check(f"{label}: the picture sent is the graph inspect saves at {picture.width}x{picture.height}, "
              f"pixel for pixel{precision}",
              off is not None and off <= tolerance, (off, None if expected is None else expected.size))

    library, rio, blocks, back, closed = (Image.open(shots[k]).convert("RGB") for k in
                                          ("1-library", "3-rio", "4-blocks", "5-back", "6-closed"))
    if picture is not None:
        near = where_sent(data, at, Path(str(sent) + ".size"))
        # A scaled screen's capture can come out shifted, so look further there.
        reach = 24 if scale == 1 else 160
        found = find_picture(rio, picture, near, reach, tolerance + 2)
        print(f"    the picture was sent for {near} and is at {found} on the screen", flush=True)
        check(f"{label}: the screen shows the picture, pixel for pixel, unscaled", found is not None)
        check(f"{label}: blocks take its place", find_picture(blocks, picture, near, reach, tolerance + 2) is None)
        check(f"{label}: closing the viewer leaves nothing of it behind",
              find_picture(closed, picture, near, reach, tolerance + 2) is None)
    check(f"{label}: blocks draw something else", not same_pixels(rio, blocks))
    check(f"{label}: going back from blocks shows the very same pixels", same_pixels(rio, back))
    return picture.size if picture is not None else None


def main():
    if sys.argv[1:2] == ["--relay"]:
        relay(sys.argv[2], sys.argv[4:])
        return
    if sys.argv[1:2] == ["--inner"]:
        terminal, name, work, scale = sys.argv[2], sys.argv[3], Path(sys.argv[4]), float(sys.argv[5])
        inner(terminal, name, work, sys.argv[6:], os.environ.get("DRAUDIO_MONITOR", "1600x1000"), scale)
        return
    testdata, work = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    assert not str(work).startswith("/mnt") and not str(testdata).startswith("/mnt"), "local files only"
    assert testdata != work and testdata not in work.parents, "WORK can't be inside the test data"
    missing = [tool for tool in ("gnome-shell", "dbus-run-session") if not shutil.which(tool)]
    if missing:
        sys.exit(f"needs {', '.join(missing)}")
    global DAMAGED
    root, albums = test_albums(testdata)
    damaged = root / albums["damaged_mp3"]
    DAMAGED = damaged.name
    work = fresh(work)
    music = work / "music"
    music.mkdir()
    for path in sorted(damaged.parent.glob("*.mp3"))[:FILES]:
        subprocess.run(["cp", "--reflink=always", str(path), str(music)], check=True)
    (work / "config.toml").write_text("")
    before = snapshot(music)
    sizes = {}
    chosen = os.environ.get("DRAUDIO_TERMINALS", "foot ghostty").split()
    for terminal in ("foot", "ghostty"):
        if terminal not in chosen:
            continue
        if shutil.which(terminal):
            sizes[terminal] = run_terminal(work, terminal)
        else:
            print(f"{terminal} isn't installed, so it's not tested")
    if shutil.which("foot") and "foot" in chosen:
        run_terminal(work, "foot", scale=2)
    check("the music is untouched", snapshot(music) == before)
    mounted = sorted(map(str, mounts_under(work)))
    check("nothing is mounted in WORK at the end", not mounted, mounted)
    if "--keep" not in sys.argv and not mounted:
        shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
