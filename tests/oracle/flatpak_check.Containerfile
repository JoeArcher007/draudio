# What flatpak_check.py checks an aarch64 Flatpak in, on x86_64: the image packaging/flatpak.py builds
# them in, which can run aarch64 programs, with the tools the x86_64 program it's compared with needs.
FROM localhost/draudio-flatpak-build
RUN dnf -y --setopt=install_weak_deps=False install python3 python3-mutagen flac ffmpeg-free rsgain && dnf clean all
