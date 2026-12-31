# Debian sid: rsgain, flac and FFmpeg as Debian packages them. Debian has no Monkey's Audio, so
# `mac` is built from source (build-mac.sh).
FROM docker.io/library/debian:sid AS mac
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        build-essential cmake curl ca-certificates unzip
COPY build-mac.sh /
RUN sh /build-mac.sh

FROM docker.io/library/debian:sid
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        python3 python3-mutagen flac ffmpeg rsgain wavpack curl tmux acl findutils btrfs-progs \
    && rm -rf /var/lib/apt/lists/*
COPY --from=mac /usr/local/bin/mac /usr/local/bin/mac
