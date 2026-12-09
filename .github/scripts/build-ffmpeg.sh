#!/usr/bin/env bash
# Builds the minimal static libavcodec/libavutil (H.264 + HEVC decoders) from an upstream FFmpeg
# checkout with MSVC. Same configure flags as app/src-tauri/crates/gpu/cpu/scripts/build_ffmpeg.sh;
# only the target arch differs. Runs in an MSYS2 shell (make, pkgconf) with the MSVC environment
# already on PATH (ilammy/msvc-dev-cmd) and nasm on PATH.
# usage: build-ffmpeg.sh <x64|x86> <ffmpeg-source-dir> <install-prefix>
set -euo pipefail
arch=$1; src=$2; prefix=$3
case "$arch" in
  x64) arch_flag=x86_64; os_flag=win64 ;;
  x86) arch_flag=x86_32; os_flag=win32 ;;
  *) echo "::error::unknown arch $arch"; exit 2 ;;
esac
out=$(cygpath -m "$prefix")
cd "$src"
# configure must run in-tree of a fresh clone (one clone per arch; the Makefile records source paths)
./configure --toolchain=msvc --arch="$arch_flag" --target-os="$os_flag" \
  --prefix="$out" --enable-static --disable-shared --disable-programs --disable-doc \
  --disable-everything --disable-autodetect --disable-network --disable-debug \
  --disable-avformat --disable-avdevice --disable-avfilter --disable-swresample --disable-swscale \
  --enable-decoder=h264,hevc --enable-parser=h264,hevc \
  --x86asmexe=nasm --extra-cflags="-MD -O2" --pkg-config-flags=--static
# no .d files: the dependency pipe does not survive a native make's quoting (one-shot build)
nodep='CCDEP=: CXXDEP=: ASDEP=: HOSTCCDEP=:'
make -j"$(nproc)" $nodep
make install $nodep
test -f "$prefix/lib/avcodec.lib" && test -f "$prefix/lib/avutil.lib"
