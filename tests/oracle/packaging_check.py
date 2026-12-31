#!/usr/bin/env python3
"""Checks what a release puts on a system beside the program: the menu entry, the AppStream
metadata and the icon by their standards' own validators, the icon's contrast, install.sh into
folders with awkward names and out again, and stamp.py's release commit, in a clone.

    packaging_check.py WORK

Nothing is written outside WORK, which is deleted before and after. A validator that isn't
installed is a `skip`.
"""

import itertools
import os
import re
import shutil
import struct
import subprocess
import sys
import tomllib
from pathlib import Path

from workdir import PROJECT, fresh

sys.path.insert(0, str(PROJECT / "packaging"))
from stamp import version_at  # noqa: E402

APP = "ca.ngwnn.DrAudiofile"
DESKTOP = PROJECT / "packaging/desktop"
ICONS = PROJECT / "assets/icon"
SCREEN = "#0d1117"

failures = []


def check(name, ok, detail=""):
    print(f"  {'pass' if ok else 'FAIL'}  {name}")
    if not ok:
        failures.append(name)
        if detail:
            print(f"        {str(detail)[:2000]}")


def run(*command, **options):
    return subprocess.run([str(part) for part in command], capture_output=True, text=True, **options)


def luminance(colour):
    """WCAG 2's relative luminance."""
    channels = [int(colour[at:at + 2], 16) / 255 for at in (1, 3, 5)]
    linear = [c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4 for c in channels]
    return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]


def contrast(one, other):
    low, high = sorted((luminance(one), luminance(other)))
    return (high + 0.05) / (low + 0.05)


def test_icon():
    print("The icon's contrast, by WCAG 2")
    text = (ICONS / f"{APP}.svg").read_text()
    colours = {"#" + "".join(c * 2 for c in found[1:]) if len(found) == 4 else found
               for found in re.findall(r'(?:fill|stroke)="(#[0-9a-f]+)"', text)}
    marks = colours - {SCREEN}
    ratios = {colour: round(contrast(colour, SCREEN), 2) for colour in marks}
    check("every shape has 7:1 or more with the screen, AAA's for text", len(marks) == 3
          and min(ratios.values()) >= 7, ratios)
    steps = range(0, 256, 15)
    worst = min(max(contrast(behind, "#ffffff"), contrast(behind, SCREEN))
                for behind in ("#%02x%02x%02x" % rgb for rgb in itertools.product(steps, repeat=3)))
    check("whatever it's drawn on, its frame or its screen has 4:1 or more", worst >= 4, worst)
    symbolic = (ICONS / f"{APP}-symbolic.svg").read_text()
    check("the symbolic one is one colour, with no strokes", len(set(re.findall(r'fill="(#\w+)"', symbolic))) == 1
          and "stroke" not in symbolic.split("-->")[1])


def test_standards():
    print("The menu entry and the metadata, by their standards")
    entry, metainfo = DESKTOP / f"{APP}.desktop", DESKTOP / f"{APP}.metainfo.xml"
    if shutil.which("desktop-file-validate"):
        result = run("desktop-file-validate", entry)
        check("desktop-file-validate", result.returncode == 0 and not result.stdout, result.stdout + result.stderr)
    else:
        print("  skip  desktop-file-validate isn't installed")
    if shutil.which("appstreamcli"):
        result = run("appstreamcli", "validate", "--no-net", metainfo)
        wrong = [line for line in result.stdout.splitlines() if re.match(r"[EW]: ", line)]
        check("appstreamcli validate", not wrong, result.stdout)
    else:
        print("  skip  appstreamcli isn't installed")
    text = metainfo.read_text()
    pictures = {p.name for p in (PROJECT / "docs/screenshots").glob("*.png")}
    shown = set(re.findall(r"/main/docs/screenshots/([^<]+)</image>", text))
    check("the metadata shows every screenshot there is, and no other", pictures and shown == pictures,
          (sorted(shown), sorted(pictures)))
    in_readme = set(re.findall(r"\]\(docs/screenshots/([^)]+)\)", (PROJECT / "README.md").read_text()))
    check("and so does the README", in_readme == pictures, sorted(in_readme))
    # A PNG's width and height are the first things in it, after its signature and IHDR's header.
    sizes = {p.name: struct.unpack(">II", p.read_bytes()[16:24]) for p in (PROJECT / "docs/screenshots").glob("*.png")}
    check("every screenshot is the size the metadata says", set(sizes.values()) == {(1600, 900)}
          and text.count('width="1600" height="900"') == len(sizes), sizes)
    check("the metadata names the menu entry and the program", f">{APP}.desktop<" in text
          and "<binary>draudio</binary>" in text and f"<id>{APP}</id>" in text)


def unpacked(folder):
    """A release as its tarball unpacks, with a stand-in for the program."""
    names = {"README.md": PROJECT / "README.md", "LICENSE": PROJECT / "LICENSE",
             "install.sh": PROJECT / "packaging/install.sh"}
    names.update({f"desktop/{file.name}": file for file in DESKTOP.iterdir()})
    names.update({f"desktop/{file.name}": file for file in ICONS.glob("*.svg")})
    for name, source in names.items():
        (folder / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(source, folder / name)
    for name in ("man/draudio.1", "completions/draudio.bash", "completions/_draudio", "completions/draudio.fish",
                 "licences/THIRD-PARTY-LICENSES.txt"):
        (folder / name).parent.mkdir(exist_ok=True)
        (folder / name).write_text("stand-in\n")
    (folder / "draudio").write_text("#!/bin/sh\necho draudio 2026.01.050907\n")
    (folder / "install.sh").chmod(0o755)


def program_of(entry):
    """The program a desktop would run for a menu entry, by GLib's own reading of it."""
    script = ("import sys\nfrom gi.repository import Gio, GLib\n"
              "app = Gio.DesktopAppInfo.new_from_filename(sys.argv[1])\n"
              "words = GLib.shell_parse_argv(app.get_commandline())[1]\n"
              "print(words[words[0] == 'env'].replace('%%', '%'))")
    return run(sys.executable, "-I", "-c", script, entry)


def test_install(work):
    print("install.sh, into folders of any name, and out again")
    release = work / "release"
    release.mkdir()
    unpacked(release)
    glib = run(sys.executable, "-I", "-c", "from gi.repository import Gio; Gio.DesktopAppInfo").returncode == 0
    if not glib:
        print("  skip  GLib's Python bindings aren't installed, so how a desktop reads the menu entry isn't checked")
    for name in ("plain", "with a space", 'odd "$HOME" `id` \\ 100% é'):
        prefix = work / name
        theme = prefix / "share/icons/hicolor"
        theme.mkdir(parents=True)
        os.utime(theme, (0, 0))
        kept = prefix / "share/applications/other.desktop"
        kept.parent.mkdir(parents=True)
        kept.write_text("someone else's\n")
        result = run(release / "install.sh", "--prefix", prefix)
        listed = (prefix / "share/doc/draudio/installed-files").read_text().splitlines()
        entry = prefix / f"share/applications/{APP}.desktop"
        check(f"{name}: installed, every file listed", result.returncode == 0 and len(listed) == 12
              and all(Path(path).is_file() for path in listed)
              and (theme / f"scalable/apps/{APP}.svg").is_file(), result.stdout + result.stderr)
        check(f"{name}: an icon cache there is out of date", theme.stat().st_mtime > 0)
        if glib:
            program = program_of(entry)
            check(f"{name}: a desktop runs the program installed", program.stdout == f"{prefix}/bin/draudio\n",
                  program.stdout + program.stderr + entry.read_text())
        if shutil.which("desktop-file-validate"):
            result = run("desktop-file-validate", entry)
            check(f"{name}: its menu entry is still valid", result.returncode == 0, result.stdout)
        result = run(release / "install.sh", "--uninstall", "--prefix", prefix)
        left = [path for path in prefix.rglob("*") if path.is_file()]
        check(f"{name}: taken out again, and nothing else", result.returncode == 0 and left == [kept], left)

    # Everything install.sh may run. Not awk, which a small system can be without.
    tools = work / "tools"
    tools.mkdir()
    for tool in ("sh", "cut", "dirname", "id", "install", "mktemp", "rm", "rmdir", "touch"):
        (tools / tool).symlink_to(shutil.which(tool))
    # A name in an old encoding, whose last byte bash would take together with what follows it.
    prefix = work / os.fsdecode(b"caf\xe9 \xe9\\ 5%")
    result = subprocess.run([tools / "sh", release / "install.sh", "--prefix", prefix], capture_output=True,
                            env={**os.environ, "PATH": str(tools)}, timeout=60)
    check("with none but the plainest tools there, it installs", result.returncode == 0, result.stderr)
    entry = prefix / f"share/applications/{APP}.desktop"
    program = os.fsencode(f"{prefix}/bin/draudio").replace(b"\\", b"\\" * 4).replace(b"%", b"%%")
    check("and a folder's name that isn't text is in the menu entry byte for byte", entry.is_file()
          and b'\nExec=env "' + program + b'"\n' in entry.read_bytes(), entry.is_file() and entry.read_bytes()[:400])


def test_stamp(work):
    print("stamp.py's release commit, in a clone")
    clone = work / "clone"
    env = {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null",
           "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@example.org",
           "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@example.org"}

    def git(*args, **more):
        result = run("git", *args, cwd=clone, env={**env, **more})
        assert result.returncode == 0, result.stderr
        return result.stdout.strip()

    # The files as they are here, committed or not, in a repository of their own.
    for name in ("Cargo.toml", "Cargo.lock", "packaging", "src/main.rs", "src/lib.rs"):
        target = clone / name
        target.parent.mkdir(parents=True, exist_ok=True)
        source = PROJECT / name
        if source.is_dir():
            shutil.copytree(source, target, ignore=shutil.ignore_patterns("__pycache__"))
        else:
            shutil.copy(source, target)
    git("init", "-q")
    git("add", "-A")
    git("commit", "-q", "-m", "Before", GIT_COMMITTER_DATE="1700000000 +0000")
    stamp = [sys.executable, "-B", clone / "packaging/stamp.py"]
    (clone / "stray").write_text("not committed\n")
    result = run(*stamp, env=env)
    check("a tree with changes in it is refused, and left as it was", result.returncode != 0
          and "commit them first" in result.stderr and git("status", "--porcelain") == "?? stray", result.stderr)
    (clone / "stray").unlink()
    result = run(*stamp, env=env)
    check("the release is committed", result.returncode == 0 and not git("status", "--porcelain"),
          result.stdout + result.stderr)
    when = int(git("log", "-1", "--format=%ct"))
    shown = run("date", "-u", "-d", f"@{when}", "+%Y.%-m.%-d%H%M").stdout.strip()
    version = tomllib.loads((clone / "Cargo.toml").read_text())["package"]["version"]
    locked = {package["name"]: package["version"]
              for package in tomllib.loads((clone / "Cargo.lock").read_text())["package"]}["draudio"]
    check("its version is its own time", version == locked == shown, (version, locked, shown))
    check("its tag is its version", git("tag", "--points-at", "HEAD") == f"v{shown}", git("tag"))
    check("and so are its message and the metadata's release", git("log", "-1", "--format=%s") == f"Release {shown}"
          and f'<release version="{shown}" timestamp="{when}"/>'
          in (clone / f"packaging/desktop/{APP}.metainfo.xml").read_text())
    check("only the three files with a version in them changed",
          len(git("show", "--name-only", "--format=", "HEAD").splitlines()) == 3)
    early = {1799140020: "2027.1.50907", 1803859200: "2027.3.10000", 1823126820: "2027.10.100007"}
    check("a time early in a month or a day is one Cargo takes too",
          {when: version_at(when) for when in early} == early, [version_at(when) for when in early])
    result = run("cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version=1", cwd=clone)
    check("Cargo takes it", result.returncode == 0, result.stderr)
    if shutil.which("appstreamcli"):
        result = run("appstreamcli", "validate", "--no-net", clone / f"packaging/desktop/{APP}.metainfo.xml")
        check("and AppStream takes its release", "release" not in result.stdout, result.stdout)
    result = run(*stamp, env=env)
    check("a second in the same minute is refused, or the next minute's is another", result.returncode != 0
          or int(git("log", "-1", "--format=%ct")) > when, result.stdout + result.stderr)


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    work = fresh(Path(sys.argv[1]).resolve())
    test_icon()
    test_standards()
    test_install(work)
    test_stamp(work)
    shutil.rmtree(work, ignore_errors=True)
    print(f"\n{len(failures)} failed: {failures}" if failures else "\nEverything passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
