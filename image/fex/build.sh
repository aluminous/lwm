#!/bin/bash
# Build the x86 emulator (FEX) as one static file, so that binfmt_misc's F flag makes it work in
# every container without mounting anything. Runs as root in a fedora:45 container.
#   build.sh WORKDIR OUTFILE
# Register it with the flags POCF: FEX expects P (argv[0]) whenever it gets O (the opened program),
# and C makes setuid programs work. Without O, programs started by x86 programs lose setuid.
set -euo pipefail
W=$1/fex; OUT=$2; HERE=$(cd "$(dirname "$0")" && pwd)
# FEX-2612.1. The commit hash also pins the submodules.
REPO=https://github.com/FEX-Emu/FEX COMMIT=89de358992ff7d14a789010f320d067866d9697d
SUBMODULES="External/fmt External/jemalloc_glibc External/range-v3 External/rpmalloc
  External/unordered_dense External/vixl External/xxhash External/drm-headers Source/Common/cpp-optparse"

key=$(cat "$HERE/build.sh" "$HERE"/*.patch | sha256sum | cut -d' ' -f1)
if [ -x "$W/FEX-$key" ]; then echo "FEX: using the cached build"; install -D -m755 "$W/FEX-$key" "$OUT"; exit; fi

dnf -y -q install --setopt=install_weak_deps=False git-core clang clang-tools-extra lld llvm cmake ninja-build \
  python3 binutils glibc-static libstdc++-static
rm -rf "$W"; mkdir -p "$W/src"; cd "$W/src"
git init -q .
git fetch -q --depth 1 $REPO $COMMIT
git checkout -q FETCH_HEAD
[ "$(git rev-parse HEAD)" = $COMMIT ]
git submodule update -q --init --depth 1 $SUBMODULES
for p in standalone sigreturn smc-mirrors signal-safepoints; do git apply "$HERE/$p.patch"; done

CC=clang CXX=clang++ cmake -G Ninja -B ../build -DCMAKE_BUILD_TYPE=Release -DENABLE_STANDALONE=ON \
  -DENABLE_OFFLINE_TELEMETRY=OFF -DBUILD_FEXCONFIG=OFF -DBUILD_TESTING=OFF -DBUILD_THUNKS=OFF \
  -DENABLE_LTO=OFF -DENABLE_CCACHE=OFF -DTUNE_CPU=none -DTUNE_ARCH=armv8.4-a
ninja -C ../build FEX
strip -o "$W/FEX" ../build/Bin/FEX
# it must not need a loader, and must stay clear of the 47 bits of address space x86 programs use
readelf -lW "$W/FEX" | awk '$1=="INTERP"{bad=1} $1=="LOAD"{n++; if ($3 "" < "0x0000800000000000") bad=1} END{exit bad||!n}'
mv "$W/FEX" "$W/FEX-$key"
cd /; rm -rf "$W/src" "$W/build"
install -D -m755 "$W/FEX-$key" "$OUT"
