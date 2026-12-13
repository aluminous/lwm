# lwm

A lightweight Docker/Podman machine for Apple Silicon Macs. One Rust binary
with [libkrun](https://github.com/containers/libkrun) linked in, plus a small
Fedora guest image published to ghcr.io.

```sh
lwm init            # pulls the image, creates the "default" machine
lwm start           # boots in about a second
eval "$(lwm env)"   # DOCKER_HOST for the docker CLI (or: docker context use lwm-default)
docker run -p 8080:80 nginx
curl localhost:8080
```

## What's different

lwm aims for the smallest idle memory a container VM can have on macOS:

- **No systemd, no udev.** PID 1 is a short shell script ([`lwm-init`](image/rootfs/usr/sbin/lwm-init)).
  It loads drivers, configures the network, mounts host directories and starts
  dockerd or `podman system service`.
- **No initramfs left in RAM.** Direct kernel boot (no firmware), and the
  initramfs is emptied by `switch_root`.
- **Read-only, compressed root.** The image is an erofs filesystem shared by
  every machine. Each machine has its own sparse data disk for the overlay's
  upper layer and the engine's storage.
- **Freed guest memory goes back to macOS.** Free page reporting at 16 KiB
  granularity. libkrun's REPLACE mode swaps freed 2 MiB blocks for fresh memory,
  and a patched device returns smaller blocks with `MADV_FREE_REUSABLE`.
  Periodic `memory.reclaim` and compaction in the guest keep the free blocks
  coming.
- **Host files stay in the host page cache.** virtio-fs mounts use DAX, so files
  read through `/Users` are mapped from macOS's page cache instead of being
  copied into guest RAM.

On a 4 GiB machine running dockerd, `top` shows about 730 MB for the VM
process when idle (about 840 MB with 2 GiB DAX windows on all three default
mounts; the default is now 512 MiB). Measurements behind these choices are in
the `krun-lite` notes this project grew out of.

## Commands

| | |
|---|---|
| `lwm init [NAME] [--cpus N] [--memory MiB] [--disk GiB] [--engine docker\|podman]` | create a machine (`--image REF` or `--image-dir DIR` to pick the image) |
| `lwm start [NAME] [--foreground]` | start; waits until the engine answers |
| `lwm stop [NAME]` | clean shutdown (engine stopped, data disk flushed) |
| `lwm list` | machines and their sockets |
| `lwm shell [NAME]` | interactive root shell in the guest |
| `lwm shell [NAME] -- CMD` | run a command (stdin and exit status pass through) |
| `lwm env [NAME]` | `export DOCKER_HOST=...` |
| `lwm logs [NAME]` | lwm, libkrun and guest console logs |
| `lwm rm [NAME]` | delete a machine and its data |

Settings live in `~/.local/share/lwm/machines/NAME/config.toml` (or under
`$LWM_HOME`): CPUs, memory, mounts, DAX window size, and the memory-return
knobs. They apply on the next start.

## Ports

lwm follows the engine's container events and publishes every bound port
through gvproxy, TCP and UDP. `-p 8080:80` listens on all host addresses, as
with Docker; `-p 127.0.0.1:8080:80` listens on host loopback only. Ports bound
only to `::1` aren't forwarded.

## Install

Requirements: an Apple Silicon Mac on macOS 14 or later, and
[gvproxy](https://github.com/containers/gvisor-tap-vsock). gvproxy ships with
podman (`brew install podman`); lwm finds it there or on `PATH`, or you can set
`gvproxy = "/path"` in `config.toml`.

```sh
cargo install --git https://github.com/aluminous/lwm
lwm setup    # adds the hypervisor entitlement (ad-hoc codesign); `start` also does this
```

Tagged releases attach a signed `lwm-aarch64-apple-darwin.tar.gz`.

The docker CLI is optional (`brew install docker`). Any Docker API client
works against `DOCKER_HOST`, and `podman --remote` works with `--engine podman`.

## Image

`image/build.sh` builds the guest image in a `fedora:45` container. The
`image` workflow builds it on an arm64 runner and pushes it to
`ghcr.io/aluminous/lwm-image` as an OCI artifact with four files:
`kernel.gz`, `initrd.img`, `root.erofs` and `lwm.json`. To build and use one locally:

```sh
podman run --rm --privileged -v $PWD/image:/src:ro -v $PWD/out:/out \
  registry.fedoraproject.org/fedora:45 bash /src/build.sh
lwm init dev --image-dir out
```

The image contains Fedora packages: the kernel, moby-engine, podman and
their dependencies. Their sources are Fedora's SRPMs for the versions recorded
in `lwm.json`.

## libkrun

lwm uses libkrun 1.19.8 from crates.io. Two fixes in its device crate are
vendored in [`vendor/krun-devices`](vendor/krun-devices/LWM-PATCHES.md):

1. DAX for read-only virtio-fs mappings on macOS.
2. `MADV_FREE_REUSABLE` for free page reports smaller than 2 MiB.

Two libkrun vsock behaviours shape the design and are worth fixing upstream:

- Connecting to a vsock port before the guest listens on it can wedge the vsock
  muxer, so lwm connects only after the guest reports it is up.
- The muxer writes to host sockets with blocking `send()` on one shared thread,
  so a host client that stops reading stalls every vsock connection. A
  host-side half-close also becomes a full close. lwm's own clients always
  drain their sockets and send stdin in-band.

## License

Apache-2.0. `vendor/krun-devices` is libkrun code (Apache-2.0).
