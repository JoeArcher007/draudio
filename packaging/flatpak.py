#!/usr/bin/env python3
"""Builds Dr. Audiofile as a Flatpak: one file that carries the rsgain and FFmpeg it needs.

    flatpak.py [TARBALLS]

TARBALLS is the folder packaging/release.py put its tarballs in, target/dist by default. The
Flatpak goes beside them as draudio-VERSION-ARCH.flatpak, with the program from this machine's
tarball in it, so it's the same program and not another build.

It's built in a container (packaging/flatpak/Containerfile), so nothing on this machine changes. The
runtime and SDK, about 1.8 GB, and what's already built are kept in Podman volumes for next time. The
container is privileged, since flatpak-builder makes sandboxes of its own, but it's still run as you,
with no root outside it. Sources are fetched first and checked against the manifest's checksums, and
each module is then built with no network.

Install it with `flatpak install --user FILE`. It isn't on Flathub, so it doesn't update by itself.
"""

import platform
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
PROJECT = HERE.parent
STAGE = PROJECT / "target/flatpak"
IMAGE = "localhost/draudio-flatpak-build"
APP = "ca.ngwnn.DrAudiofile"
FLATHUB = "https://dl.flathub.org/repo/flathub.flatpakrepo"


def run(command):
    print("+ " + " ".join(map(str, command))[:160], flush=True)
    subprocess.run(command, check=True)


def in_container(*command):
    run([
        "podman", "run", "--rm", "--privileged",
        "-v", f"{STAGE}:/work",
        "-v", "draudio-flatpak-runtimes:/var/lib/flatpak",
        "-v", "draudio-flatpak-state:/state",
        "-w", "/work", IMAGE, *command,
    ])


def main():
    folder = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else PROJECT / "target/dist"
    arch = platform.machine()
    found = sorted(folder.glob(f"draudio-*-{arch}-linux.tar.gz"))
    if len(found) != 1:
        sys.exit(f"flatpak.py: {folder} has {len(found)} tarballs for {arch}, and needs one: run packaging/release.py")
    name = found[0].name.removesuffix("-linux.tar.gz")

    shutil.rmtree(STAGE, ignore_errors=True)
    STAGE.mkdir(parents=True)
    with tarfile.open(found[0]) as tar:
        tar.extractall(STAGE, filter="data")
    (STAGE / f"{name}-linux").rename(STAGE / "draudio")
    shutil.copy(HERE / f"flatpak/{APP}.yml", STAGE)

    run(["podman", "build", "-q", "-t", IMAGE, str(HERE / "flatpak")])
    in_container("flatpak-builder", "--install-deps-from=flathub", "--install-deps-only", "--state-dir=/state",
                 "build", f"{APP}.yml")
    in_container("flatpak-builder", "--force-clean", "--disable-rofiles-fuse", "--state-dir=/state",
                 "--default-branch=stable", "--repo=repo", "build", f"{APP}.yml")
    in_container("flatpak", "build-bundle", f"--runtime-repo={FLATHUB}", "repo", f"{name}.flatpak", APP, "stable")

    out = folder / f"{name}.flatpak"
    shutil.move(STAGE / out.name, out)
    print(f"{out}  {out.stat().st_size / 1e6:.1f} MB")


if __name__ == "__main__":
    main()
