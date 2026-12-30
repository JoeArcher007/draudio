# Ubuntu 26.04 LTS: rsgain 3.6 and FFmpeg 8.0, older than Dr. Audiofile needs, so the test here is
# that it says so.
FROM docker.io/library/ubuntu:26.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        python3 flac ffmpeg rsgain \
    && rm -rf /var/lib/apt/lists/*
