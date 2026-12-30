# Arch: flac and FFmpeg as Arch packages them, and rsgain built from the AUR, as Arch users get it.
FROM docker.io/library/archlinux:latest
RUN pacman -Syu --noconfirm --needed python python-mutagen flac ffmpeg wavpack mac tmux acl \
        findutils btrfs-progs base-devel git cmake libebur128 taglib fmt libinih \
    && useradd -m builder \
    && su builder -c 'cd ~ && git clone -q https://aur.archlinux.org/rsgain.git && cd rsgain \
        && makepkg --noconfirm' \
    && pacman -U --noconfirm /home/builder/rsgain/rsgain-*.pkg.tar.zst \
    && userdel -r builder && pacman -Scc --noconfirm
