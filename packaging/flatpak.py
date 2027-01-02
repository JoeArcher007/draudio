#!/usr/bin/env python3
"""Builds Dr. Audiofile as a Flatpak, for x86_64 and for aarch64 (ARM64): each is one file that
carries the rsgain and FFmpeg it needs.

    flatpak.py [TARBALLS]

packaging/release.py runs this last, so a release has them. By itself, it makes them again from
TARBALLS, the folder the tarballs are in, target/dist by default. Each goes beside its tarball as
draudio-VERSION-ARCH.flatpak, with the program from that tarball in it, so it's the same program and
not another build, and is added to SHA256SUMS.

They're built in a container (packaging/flatpak/Containerfile), so nothing on this machine changes:
the aarch64 one under QEMU, which only your own containers are told of (packaging/flatpak/emulated,
Linux 6.7 or newer). The runtimes and SDKs, about 1.9 GB for each architecture, and what's already built
are kept in Podman volumes for next time. The container is privileged, since flatpak-builder makes
sandboxes of its own, but it's still run as you, with no root outside it. Sources are fetched first
and checked against the manifest's checksums, and each module is then built with no network.

Install one with `flatpak install --user FILE`. It isn't on Flathub, so it doesn't update by itself.
"""

import hashlib
import platform
import shutil
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
PROJECT = HERE.parent
STAGE = PROJECT / "target/flatpak"
IMAGE = "localhost/draudio-flatpak-build"
APP = "ca.ngwnn.DrAudiofile"
FLATHUB = "https://dl.flathub.org/repo/flathub.flatpakrepo"
ARCHES = ("x86_64", "aarch64")


def in_container(arch, *command):
    """Runs a command in the build container, in `arch`'s folder, with its output in build.log."""
    stage = STAGE / arch
    print(f"+ {arch}: " + " ".join(command)[:150], flush=True)
    with open(stage / "build.log", "ab") as log:
        done = subprocess.run([
            "podman", "run", "--rm", "--privileged",
            "-v", f"{stage}:/work",
            "-v", "draudio-flatpak-runtimes:/var/lib/flatpak",
            "-v", "draudio-flatpak-state:/state",
            "-w", "/work", IMAGE, *(["emulated"] if arch != platform.machine() else []), *command,
        ], stdout=log, stderr=subprocess.STDOUT)
    if done.returncode != 0:
        end = (stage / "build.log").read_text(errors="replace").splitlines()[-30:]
        raise RuntimeError(f"flatpak.py: the {arch} build failed, and {stage}/build.log ends:\n" + "\n".join(end))


def prepare(arch, tarball, name):
    """Unpacks the tarball beside the manifest, and fetches the runtime and SDK."""
    stage = STAGE / arch
    stage.mkdir(parents=True)
    with tarfile.open(tarball) as tar:
        tar.extractall(stage, filter="data")
    (stage / f"{name}-linux").rename(stage / "draudio")
    shutil.copy(HERE / f"flatpak/{APP}.yml", stage)
    in_container(arch, "flatpak-builder", f"--arch={arch}", "--install-deps-from=flathub", "--install-deps-only",
                 f"--state-dir=/state/{arch}", "build", f"{APP}.yml")


def make(arch, name):
    """Builds the Flatpak, and returns where it is."""
    began = time.monotonic()
    in_container(arch, "flatpak-builder", f"--arch={arch}", "--force-clean", "--disable-rofiles-fuse",
                 f"--state-dir=/state/{arch}", "--default-branch=stable", "--repo=repo", "build", f"{APP}.yml")
    in_container(arch, "flatpak", "build-bundle", f"--arch={arch}", f"--runtime-repo={FLATHUB}", "repo",
                 f"{name}.flatpak", APP, "stable")
    print(f"{arch} took {(time.monotonic() - began) / 60:.0f} min", flush=True)
    return STAGE / arch / f"{name}.flatpak"


def build(folder):
    """Makes a Flatpak from each tarball in `folder`, and puts them there and in its SHA256SUMS."""
    names = {}
    for arch in ARCHES:
        found = sorted(folder.glob(f"draudio-*-{arch}-linux.tar.gz"))
        if len(found) != 1:
            sys.exit(f"flatpak.py: {folder} has {len(found)} tarballs for {arch}, and needs one: run packaging/release.py")
        names[arch] = (found[0], found[0].name.removesuffix("-linux.tar.gz"))

    shutil.rmtree(STAGE, ignore_errors=True)
    subprocess.run(["podman", "build", "-q", "-t", IMAGE, str(HERE / "flatpak")], check=True)
    # Flatpak installs one thing at a time; the builds share nothing, so they run together.
    for arch, (tarball, name) in names.items():
        prepare(arch, tarball, name)
    made, failed = {}, []

    def one(arch, name):
        try:
            made[arch] = make(arch, name)
        except RuntimeError as error:
            failed.append(str(error))
    threads = [threading.Thread(target=one, args=(arch, name)) for arch, (_, name) in names.items()]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    if failed or len(made) != len(names):
        sys.exit("\n\n".join(failed) or "flatpak.py: a build stopped")

    sums = folder / "SHA256SUMS"
    lines = [line for line in sums.read_text().splitlines() if not line.endswith(".flatpak")]
    for arch in ARCHES:
        out = folder / made[arch].name
        shutil.move(made[arch], out)
        digest = hashlib.sha256(out.read_bytes()).hexdigest()
        lines.append(f"{digest}  {out.name}")
        print(f"{out}  {out.stat().st_size / 1e6:.1f} MB  {digest[:16]}", flush=True)
    sums.write_text("\n".join(lines) + "\n")


if __name__ == "__main__":
    build(Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else PROJECT / "target/dist")
