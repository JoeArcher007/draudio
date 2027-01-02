#!/usr/bin/env python3
"""Builds Dr. Audiofile for release: a static program for x86_64 and for aarch64 (ARM64), each in a
tarball with its man pages, shell completions, notices and an installer, and in a Flatpak.

    release.py [OUT] [--no-flatpak]

Everything is built in a container (packaging/Containerfile), so nothing on this machine changes:
Rust and its musl targets, so the program carries its C library inside it and runs on any Linux
with no glibc to match, and cargo-about for the crates' notices. Crates are fetched first, then
the build and the notices run with no network. The tarballs are the same, byte for byte, for the
same commit: files are dated by the commit, owned by root, and in order.

OUT defaults to target/dist. The tarballs go there with SHA256SUMS, and are named
draudio-VERSION-ARCH-linux.tar.gz. packaging/flatpak.py then makes a Flatpak from each, which
--no-flatpak leaves out. Everything in OUT is then what to upload, once the checks in docs/SPEC.md
§11 pass. A release is built from the commit packaging/stamp.py makes, whose version is its own time:
from any other, this says so, since its version is an earlier release's.
"""

import gzip
import hashlib
import io
import shutil
import subprocess
import sys
import tarfile
import tomllib
from pathlib import Path

import flatpak
from stamp import version_at

HERE = Path(__file__).resolve().parent
PROJECT = HERE.parent
BUILD = PROJECT / "target/musl"
IMAGE = "localhost/draudio-build"
REGISTRY = "draudio-cargo-registry"
TARGETS = {"x86_64": "x86_64-unknown-linux-musl", "aarch64": "aarch64-unknown-linux-musl"}
EXECUTABLE = {"draudio", "install.sh"}


def run(command, **options):
    print("+ " + " ".join(map(str, command))[:160], flush=True)
    subprocess.run(command, check=True, **options)


def in_container(*command, network=False):
    run([
        "podman", "run", "--rm", "--security-opt", "label=disable",
        *([] if network else ["--network=none"]),
        "-v", f"{PROJECT}:/src:ro", "-v", f"{BUILD}:/out", "-v", f"{REGISTRY}:/usr/local/cargo/registry",
        "-w", "/src", "-e", "CARGO_TARGET_DIR=/out", IMAGE, *command,
    ])


def commit():
    """The commit being built, its time, and whether the tree has changes not in it."""
    def git(*args):
        return subprocess.run(["git", *args], cwd=PROJECT, capture_output=True, text=True,
                              check=True).stdout.strip()
    return git("rev-parse", "--short=12", "HEAD"), int(git("log", "-1", "--format=%ct")), \
        bool(git("status", "--porcelain"))


def tarball(path, root, files, when):
    """`files` (name in the tarball -> local path) as a gzipped tarball under `root/`, the same
    bytes every time: in order, dated `when`, owned by root, with no time in the gzip header."""
    data = io.BytesIO()
    folders = {root} | {f"{root}/{parent}" for name in files for parent in Path(name).parents
                        if str(parent) != "."}
    with tarfile.open(fileobj=data, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for folder in sorted(folders):
            info = tarfile.TarInfo(folder)
            info.type, info.mode, info.mtime = tarfile.DIRTYPE, 0o755, when
            tar.addfile(info)
        for name in sorted(files):
            source = Path(files[name])
            info = tarfile.TarInfo(f"{root}/{name}")
            info.size, info.mtime = source.stat().st_size, when
            info.mode = 0o755 if name in EXECUTABLE else 0o644
            with open(source, "rb") as content:
                tar.addfile(info, content)
    with open(path, "wb") as out, gzip.GzipFile(fileobj=out, mode="wb", mtime=0, filename="") as packed:
        packed.write(data.getvalue())


def main():
    args = [arg for arg in sys.argv[1:] if arg != "--no-flatpak"]
    if len(args) > 1 or any(arg.startswith("-") for arg in args):
        sys.exit(__doc__.strip())
    out = Path(args[0]).resolve() if args else PROJECT / "target/dist"
    version = tomllib.loads((PROJECT / "Cargo.toml").read_text())["package"]["version"]
    revision, when, changed = commit()
    if version != version_at(when):
        print(f"NOTE: {revision} isn't a release commit, which packaging/stamp.py makes: this build calls itself "
              f"{version} all the same, so don't hand it out", flush=True)
    if changed:
        print(f"NOTE: the tree has changes not in {revision}; the build is of the tree as it is", flush=True)
    BUILD.mkdir(parents=True, exist_ok=True)
    run(["podman", "build", "-q", "-t", IMAGE, str(HERE)])
    in_container("cargo", "fetch", "--locked", network=True)
    in_container("cargo", "build", "--release", "--frozen", *(f"--target={t}" for t in TARGETS.values()))
    in_container("cargo", "about", "generate", "--frozen", "-c", "packaging/about.toml",
                 "packaging/about.hbs", "-o", "/out/THIRD-PARTY-LICENSES.txt")

    # Man pages and completions are text, the same from either build: made by the one that runs here.
    made = BUILD / "generated"
    shutil.rmtree(made, ignore_errors=True)
    native = BUILD / TARGETS["x86_64"] / "release/draudio"
    run([native, "--generate-man", made / "man"])
    shells = {"bash": "draudio.bash", "zsh": "_draudio", "fish": "draudio.fish"}
    (made / "completions").mkdir(parents=True)
    for shell, name in shells.items():
        (made / "completions" / name).write_bytes(
            subprocess.run([native, "--generate-completions", shell], capture_output=True, check=True).stdout)

    common = {
        "install.sh": HERE / "install.sh",
        "README.md": PROJECT / "README.md",
        "LICENSE": PROJECT / "LICENSE",
        "licences/THIRD-PARTY-LICENSES.txt": BUILD / "THIRD-PARTY-LICENSES.txt",
        "licences/unifont-OFL-1.1.txt": PROJECT / "assets/unifont/OFL-1.1.txt",
        "licences/unifont-README.md": PROJECT / "assets/unifont/README.md",
        **{f"desktop/{file.name}": file for file in sorted((HERE / "desktop").iterdir())},
        **{f"desktop/{icon.name}": icon for icon in sorted((PROJECT / "assets/icon").glob("*.svg"))},
        **{f"man/{page.name}": page for page in sorted((made / "man").glob("*.1"))},
        **{f"completions/{name}": made / "completions" / name for name in shells.values()},
    }
    out.mkdir(parents=True, exist_ok=True)
    # An earlier release's files would be taken for this one's.
    for old in (*out.glob("draudio-*-linux.tar.gz"), *out.glob("draudio-*.flatpak")):
        old.unlink()
    sums = []
    for arch, target in TARGETS.items():
        root = f"draudio-{version}-{arch}-linux"
        path = out / f"{root}.tar.gz"
        tarball(path, root, {"draudio": BUILD / target / "release/draudio", **common}, when)
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        sums.append(f"{digest}  {path.name}\n")
        print(f"{path}  {path.stat().st_size / 1e6:.1f} MB  {digest[:16]}", flush=True)
    (out / "SHA256SUMS").write_text("".join(sums))
    if "--no-flatpak" not in sys.argv:
        flatpak.build(out)
    print(f"Built {version} from {revision}{' with changes' if changed else ''}: {out}")


if __name__ == "__main__":
    main()
