#!/bin/sh
# Builds Monkey's Audio's `mac` from its maker's source, into /usr/local/bin, for a system that
# doesn't package it. The tests use it to make APE files to decode; Dr. Audiofile itself decodes
# them with the system's FFmpeg. 13.18 is the version Fedora 45 packages; the hash pins the zip.
set -eu
version=1318
sum=39cbcdbaf7f3e47cde7cfcb671b7a52ba05ee04c91a986d3eca6a653489c6954
cd /tmp
curl -sSfLO "https://monkeysaudio.com/files/MAC_${version}_SDK.zip"
echo "$sum  MAC_${version}_SDK.zip" | sha256sum -c -
unzip -q "MAC_${version}_SDK.zip" -d mac
cmake -S mac -B mac/build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED=OFF
cmake --build mac/build -j"$(nproc)"
install -D -m 755 "$(find mac/build -type f -name mac -perm -u+x | head -1)" /usr/local/bin/mac
/usr/local/bin/mac 2>&1 | head -1
