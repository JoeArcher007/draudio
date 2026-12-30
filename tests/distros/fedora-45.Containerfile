# Fedora 45: rsgain, flac and FFmpeg as Fedora packages them, ffmpeg-free being Fedora's own FFmpeg.
# util-linux for prlimit, which the image's util-linux-core leaves out.
FROM docker.io/library/fedora:45
RUN dnf install -y --setopt=install_weak_deps=False python3 python3-mutagen flac ffmpeg-free rsgain \
        mac wavpack tmux acl coreutils findutils btrfs-progs util-linux \
    && dnf clean all
