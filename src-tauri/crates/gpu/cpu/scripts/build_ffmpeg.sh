#!/bin/sh
# Builds a minimal static libavcodec/libavutil (H.264 + HEVC decoders) with MSVC into
# third_party/ffmpeg-build. Run through build_ffmpeg.cmd (sets up the MSVC env and nasm).
set -e
here="$(cd "$(dirname "$0")/.." && pwd)"
out="$(cygpath -m "$here/third_party/ffmpeg-build")"
# in-tree: configure then uses "." as the source path; a native (non-MSYS) make cannot
# read the /c/... paths an out-of-tree build writes into the Makefile
cd "$here/third_party/ffmpeg"
[ -f ffbuild/config.mak ] && [ -z "$FF_RECONFIGURE" ] || ./configure --toolchain=msvc --arch=x86_64 --target-os=win64 \
  --prefix="$out" --enable-static --disable-shared --disable-programs --disable-doc \
  --disable-everything --disable-autodetect --disable-network --disable-debug \
  --disable-avformat --disable-avdevice --disable-avfilter --disable-swresample --disable-swscale \
  --enable-decoder=h264,hevc --enable-parser=h264,hevc \
  --x86asmexe=nasm --extra-cflags="-MD -O2" --pkg-config-flags=--static
# no .d files: the awk dependency pipe does not survive a native make's quoting (one-shot build)
nodep='CCDEP=: CXXDEP=: ASDEP=: HOSTCCDEP=:'
make -j16 $nodep
make install $nodep