#!/bin/bash
# Build the lwm guest image. Runs as root in a fedora:45 container:
#   podman run --rm --privileged -v $PWD/image:/src:ro -v $PWD/out:/out [-v cache:/work] \
#     registry.fedoraproject.org/fedora:45 bash /src/build.sh
# Output in /out: kernel.gz (arm64 Image, gzip), initrd.img, root.erofs, lwm.json
set -euxo pipefail
SRC=${SRC:-/src}; OUT=${OUT:-/out}; W=${WORK:-/work}; R=$W/root; I=$W/initrd
VERSION=${LWM_IMAGE_VERSION:-dev}
mkdir -p $OUT $W
[ -n "${CLEAN:-}" ] && rm -rf $R
if [ -n "${FEDORA_MIRROR:-}" ]; then   # e.g. https://dl.fedoraproject.org/pub/fedora/linux
  for r in fedora fedora-updates; do
    sed -e 's/^metalink=/#metalink=/' -e 's/^#baseurl=/baseurl=/' -e "s|http://download.example/pub/fedora/linux|$FEDORA_MIRROR|" \
      /usr/share/dnf5/repos.d/$r.repo > /etc/yum.repos.d/$r.repo
  done
  printf '[fedora-cisco-openh264]\nenabled=0\n' > /etc/yum.repos.d/fedora-cisco-openh264.repo
fi
dnf -y -q install --setopt=install_weak_deps=False busybox cpio gzip zstd kmod erofs-utils e2fsprogs file

# root filesystem
PACKAGES="kernel-core kernel-modules-core kernel-modules moby-engine podman iproute iptables-nft socat procps-ng util-linux-core
  bash coreutils kmod findutils grep gawk e2fsprogs ca-certificates tzdata"
# all of them in a new root; in a cached one, those the list has gained since
missing=$(for p in $PACKAGES; do rpm --root=$R -q --whatprovides $p > /dev/null 2>&1 || echo $p; done)
[ -z "$missing" ] || dnf -y --installroot=$R --releasever=45 --use-host-config --setopt=install_weak_deps=False install $missing
chroot $R fstrim --version   # lwm-init needs it, and would only log that it's missing
KV=$(ls $R/usr/lib/modules | grep -v 16k | head -1); echo "kernel $KV"
(cd $SRC/rootfs && find . -type f) | while read -r f; do m=644; [ -x "$SRC/rootfs/$f" ] && m=755; install -D -m$m "$SRC/rootfs/$f" "$R/$f"; done
mkdir -p $R/data $R/lower $R/Users $R/Volumes $R/private

# x86 emulation: a static FEX, and the module that gives its threads x86 memory
# ordering. $R is cached between builds, so remove the old copies first.
rm -rf $R/usr/lib/lwm/fex $R/usr/lib/modules/$KV/extra $W/fex.out $W/lwm_tso.ko
bash $SRC/fex/build.sh $W/fex $W/fex.out
bash $SRC/tso/build.sh $KV $W/tso $W/lwm_tso.ko
install -D -m755 $W/fex.out $R/usr/lib/lwm/fex
install -D -m644 $W/lwm_tso.ko $R/usr/lib/modules/$KV/extra/lwm_tso.ko
depmod -b $R $KV

# kernel: Fedora's vmlinuz is an EFI zboot image; libkrun wants the arm64 Image inside it
VMLINUZ=$R/usr/lib/modules/$KV/vmlinuz
if [ "$(dd if=$VMLINUZ bs=1 skip=4 count=4 status=none)" = zimg ]; then
  off=$(od -An -tu4 -j8 -N4 $VMLINUZ | tr -d ' '); size=$(od -An -tu4 -j12 -N4 $VMLINUZ | tr -d ' ')
  comp=$(dd if=$VMLINUZ bs=1 skip=24 count=8 status=none | tr -d '\0')
  dd if=$VMLINUZ bs=4M iflag=skip_bytes,count_bytes skip=$off count=$size status=none > $W/payload
  case $comp in gzip) gzip -dc $W/payload;; zstd) zstd -qdc $W/payload;; xz|lzma) xz -dc $W/payload;; *) echo "zboot: $comp?"; exit 1;; esac > $W/Image
else
  cp $VMLINUZ $W/Image
fi
file $W/Image | grep -q 'ARM64' || file $W/Image | grep -qi 'arm64\|aarch64'
gzip -9 -n -c $W/Image > $OUT/kernel.gz

# initramfs: static busybox, the block/erofs/overlay modules, and mke2fs for the first boot
rm -rf $I; mkdir -p $I/bin $I/sbin $I/mods $I/etc
cp $(command -v busybox) $I/bin/busybox
: > $I/mods.order
for spec in $(modprobe -a -d $R -S $KV --show-depends virtio_mmio virtio_blk erofs overlay ext4 2>/dev/null | awk '/^insmod/{print $2}' | awk '!s[$0]++'); do
  b=$(basename $spec); b=${b%.xz}; b=${b%.zst}
  case $spec in *.xz) xz -dc $spec;; *.zst) zstd -qdc $spec;; *) cat $spec;; esac > $I/mods/$b
  echo $b >> $I/mods.order
done
cat $I/mods.order
cp $R/usr/sbin/mke2fs $I/sbin/; cp $R/etc/mke2fs.conf $I/etc/ 2>/dev/null || true
for lib in $(chroot $R ldd /usr/sbin/mke2fs | grep -o '/[^ ]*'); do mkdir -p $I$(dirname $lib); cp -L $R$lib $I$lib; done
install -m755 $SRC/initrd-init $I/init
(cd $I && find . | cpio -o -H newc --quiet | gzip -9) > $OUT/initrd.img

# trim a copy (the cached root stays intact for the next build), then pack it read-only
S=$W/stage; rm -rf $S; cp -a $R $S
rm -rf $S/var/cache/* $S/var/lib/dnf $S/var/log/* $S/usr/share/doc $S/usr/share/man $S/usr/share/info \
  $S/usr/lib/modules/$KV/vmlinuz $S/boot/* $S/usr/lib/firmware
find $S/usr/share/locale -mindepth 1 -maxdepth 1 ! -name 'en*' -exec rm -rf {} + 2>/dev/null || true
# Hardware the VM never has: device trees (libkrun makes its own), sound, cameras and TV,
# GPUs, sensors. Network drivers stay, because containers and VPNs use some of them.
M=$S/usr/lib/modules/$KV
rm -rf $M/dtb $M/kernel/sound $M/kernel/drivers/{media,gpu,iio}
rm -f $S/usr/bin/containerd-stress   # a load tester
depmod -b $S $KV
# What containers, their networks, VPNs and volumes may load, whether or not lwm-init loads
# it, must come out as it went in: the same modules, with the same dependencies.
bad=
deps() { modprobe -d $1 -S $KV --show-depends $2 | sed "s|$1/|/|"; }
for m in virtio_blk virtio_net virtio_balloon virtio_console virtiofs vmw_vsock_virtio_transport \
         overlay erofs ext4 xfs btrfs fuse nfs cifs loop dm_mod dm_crypt dm_thin_pool \
         bridge br_netfilter veth vxlan geneve macvlan macvtap ipvlan ipvtap dummy ifb bonding vrf tun \
         nf_tables nft_compat nft_chain_nat nft_ct nft_masq nft_nat nft_redir nft_reject_inet nft_fib_inet \
         iptable_nat iptable_filter xt_MASQUERADE xt_addrtype xt_conntrack xt_comment xt_mark xt_nat \
         xt_multiport xt_statistic xt_set ip_set ip_set_hash_ip ip_set_hash_net ip_vs ip_vs_rr nf_conntrack_netlink \
         wireguard ppp_generic pppoe esp4 esp6 xfrm_user xfrm_interface sctp sch_htb sch_netem cls_bpf; do
  want=$(deps $R $m) && [ "$want" = "$(deps $S $m)" ] || bad="$bad $m"
done
[ -z "$bad" ] || { echo "missing or changed modules:$bad" >&2; exit 1; }
rm -f $OUT/root.erofs
mkfs.erofs -zlz4hc,12 -T0 --all-root -Eztailpacking $OUT/root.erofs $S > /dev/null
rm -rf $S

cat > $OUT/lwm.json <<J
{"version": "$VERSION", "kernel": "$KV", "kernel_format": "image-gz",
 "cmdline": "console=hvc0 loglevel=4 quiet"}
J
ls -la $OUT
