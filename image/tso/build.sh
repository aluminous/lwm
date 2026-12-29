#!/bin/bash
# Build lwm_tso.ko for one kernel. Runs as root in a fedora:45 arm64 container:
#   build.sh KERNEL_VERSION WORKDIR OUTFILE      (KERNEL_VERSION as in `uname -r`)
# WORKDIR caches the kernel headers and the build between runs.
set -euo pipefail
[ $# = 3 ] || { echo "usage: $0 KERNEL_VERSION WORKDIR OUTFILE" >&2; exit 2; }
KV=$1; SRC=$(cd "$(dirname "$0")" && pwd); OUT=$(realpath -m "$3")
mkdir -p "$2"; W=$(cd "$2" && pwd)
PKG=kernel-devel-$KV; K=$W/$PKG/usr/src/kernels/$KV

dnf -y -q install --setopt=install_weak_deps=False gcc make elfutils-libelf-devel binutils kmod cpio dnf5-plugins

if [ ! -f "$W/$PKG.ok" ]; then
  rm -rf "$W/rpm" "$W/$PKG"; mkdir -p "$W/rpm" "$W/$PKG"
  # Mirrors keep only the newest update; koji keeps every build, with signed copies
  # in a directory named after the key.
  if ! dnf -q download --destdir="$W/rpm" "$PKG"; then
    echo "$PKG isn't in the repositories, trying koji"
    IFS=- read -r ver rel <<< "${KV%.*}"
    base=https://kojipkgs.fedoraproject.org/packages/kernel/$ver/$rel/data/signed
    for key in $(curl -fsSL --retry 3 "$base/" | grep -oE 'href="[0-9a-f]{8}/"' | grep -oE '[0-9a-f]{8}'); do
      curl -fsSL --retry 3 -o "$W/rpm/$PKG.rpm" "$base/$key/${KV##*.}/$PKG.rpm" && break
    done
  fi
  # Require a signature by a key this Fedora release ships
  rpm --import "/usr/share/pki/rpm-gpg/RPM-GPG-KEY-fedora-$(. /etc/os-release; echo $VERSION_ID)-$(uname -m)"
  rpmkeys --define '_pkgverify_level signature' --checksig "$W"/rpm/*.rpm
  # Unpacked rather than installed, so it can't disagree with the container's kernel packages
  (cd "$W/$PKG" && rpm2cpio "$W"/rpm/*.rpm | cpio -idm --quiet)
  touch "$W/$PKG.ok"
fi

# The module keeps its state in bit 63 of the thread flags; arm64 mustn't use that half
if grep -hE '^#[[:space:]]*define[[:space:]]+TIF_[A-Z0-9_]+[[:space:]]+(3[2-9]|[4-9][0-9])\b' \
     "$K/arch/arm64/include/asm/thread_info.h" "$K/include/asm-generic/thread_info_tif.h"; then
  echo "this kernel uses thread flags above 31; check TIF_LWM_TSO in lwm_tso.c" >&2; exit 1
fi

B=$W/build; rm -rf "$B"; mkdir -p "$B"
cp "$SRC/lwm_tso.c" "$SRC/Makefile" "$B/"
make -s -C "$K" M="$B" KCFLAGS=-Werror modules
strip --strip-debug "$B/lwm_tso.ko"
[ "$(modinfo -F vermagic "$B/lwm_tso.ko" | cut -d' ' -f1)" = "$KV" ]
install -D -m644 "$B/lwm_tso.ko" "$OUT"
