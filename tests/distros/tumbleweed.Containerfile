# openSUSE Tumbleweed: flac and FFmpeg as openSUSE packages them, and rsgain from the
# multimedia:apps repository, as Tumbleweed users get it.
FROM docker.io/opensuse/tumbleweed:latest
RUN zypper -n --gpg-auto-import-keys ar -f \
        https://download.opensuse.org/repositories/multimedia:/apps/openSUSE_Tumbleweed/ multimedia-apps \
    && zypper -n --gpg-auto-import-keys refresh \
    && zypper -n in --no-recommends python3 python313-mutagen flac ffmpeg rsgain wavpack mac tmux acl \
        coreutils findutils btrfsprogs \
    && zypper clean -a
