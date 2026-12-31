# Alpine edge: rsgain, flac and FFmpeg on musl, as Alpine packages them. GNU coreutils for
# `cp --reflink`, which busybox's cp doesn't take, and util-linux-misc for prlimit. Alpine has no
# Monkey's Audio, so `mac` is built from source (build-mac.sh).
FROM docker.io/library/alpine:edge AS mac
RUN apk add --no-cache build-base cmake curl unzip
COPY build-mac.sh /
RUN sh /build-mac.sh

FROM docker.io/library/alpine:edge
RUN apk add --no-cache python3 py3-mutagen flac ffmpeg rsgain wavpack curl tmux acl coreutils findutils \
        btrfs-progs util-linux-misc libstdc++
COPY --from=mac /usr/local/bin/mac /usr/local/bin/mac
