<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.svg">
    <img alt="lwm" src="assets/wordmark.svg" height="96">
  </picture>
</h1>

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
  upper layer and the engine's storage. Space freed in it, say by deleting an
  image, goes back to macOS within 10 minutes, or when the machine stops.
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
| `lwm upgrade [NAME]` | switch to the newest guest image now; restarts the machine if it's running |
| `lwm stop [NAME]` | clean shutdown (engine stopped, data disk flushed) |
| `lwm status [NAME]` | state, uptime, memory and disk use, image, ports; exits 1 unless the engine answers |
| `lwm df [NAME]` | what takes up the data disk: images, containers, volumes, build cache |
| `lwm list` | machines and their sockets |
| `lwm shell [NAME]` | interactive root shell in the guest |
| `lwm shell [NAME] [-i] -- CMD` | run a command; its exit status passes through, and `-i` sends stdin |
| `lwm env [NAME]` | `export DOCKER_HOST=...` |
| `lwm ports [NAME]` | published ports, and ports that couldn't be published |
| `lwm logs [NAME]` | lwm, libkrun and guest console logs since the last start; `lwm.log.old` beside `config.toml` has the start before |
| `lwm rm [NAME]` | delete a machine and its data |

Settings live in `~/.local/share/lwm/machines/NAME/config.toml` (or under
`$LWM_HOME`): CPUs, memory, mounts, DAX window size, x86 emulation, timezone,
certificate trust, registries, and the memory-return knobs. They apply on the
next start, which warns about settings it doesn't know or that are in the wrong
table. The path of a shared folder can't have spaces in it.

## Pulling images behind a custom CA

`lwm init` and `lwm upgrade` trust the certificates macOS trusts, so a corporate
root CA that is trusted in the keychain works for downloading guest images. To
use a PEM bundle instead of the keychain for these downloads, set `SSL_CERT_FILE`.
The engine inside the VM trusts CAs added to the keychain too, but doesn't use
`SSL_CERT_FILE`; see
[Registries](#registries-ca-certificates-and-mirrors).

## Upgrades

Machines keep their guest image current. A running machine checks its image
reference once a day and downloads a newer image in the background; the next
`lwm start` switches to it. If the new image doesn't come up, lwm goes back to
the old one and doesn't pick that image automatically again. `lwm upgrade`
does it all right away. Images that no machine uses any more are removed after
an upgrade, the daily check and `lwm rm`.

An upgrade keeps containers, images, volumes, networks and root's home. Other
changes made to the VM's root filesystem (say, packages installed from
`lwm shell`) are reset, because they could hide files from the new image. The
previous root layer stays in `/data/root/upper.prev` until the next upgrade.

To stay on one image, set `auto_upgrade = false` in `config.toml`, or create
the machine with a digest (`--image ghcr.io/aluminous/lwm-image@sha256:...`).
`lwm start --foreground` doesn't switch images. The lwm binary itself is
upgraded separately, with `cargo install --force`.

## Ports

lwm follows the engine's container events and publishes every bound port
through gvproxy, TCP and UDP. `-p 8080:80` is reachable at `localhost:8080`.
By default lwm listens only on the Mac's 127.0.0.1, so containers aren't
exposed to your network. Set `expose_all = true` in `config.toml` to listen on
all addresses, as Docker does. An explicit `-p 127.0.0.1:8080:80` always stays
on loopback. Ports bound only to `::1` aren't forwarded, and neither are
`--network host` containers or processes listening directly in the VM.

A port that's already taken on the Mac can't be published. Port 5000, for
example, belongs to AirPlay Receiver. The container still starts, so check
with `lwm ports`, which lists published ports and the ones that failed.

## Registries: CA certificates and mirrors

CAs that you or your organization added to the Mac as trusted (set to "Always
Trust" in the keychain, or installed by MDM) are trusted in the VM automatically.
lwm reads them again at each start, so restart the machine after a change. Apple's
built-in roots aren't copied; the VM has its own list. Neither are exceptions for a
single site or app. To turn this off, set
`trust_mac_certs = false` at the top level of `config.toml`.

For everything else, add a `[registries]` table to the machine's `config.toml`,
then restart the machine:

```toml
[registries]
# CAs that aren't in the keychain: PEM files on the Mac, trusted by the engine
# (and curl etc.) in the VM
ca_certs = ["~/certs/corp-root-ca.pem"]

# plain HTTP, or a certificate that can't be verified
insecure = ["registry.lab:5000"]

[registries.mirrors]
# pulls try the mirrors in order, then the registry itself
"docker.io" = ["https://mirror.corp.example"]
"ghcr.io" = ["harbor.corp.example/ghcr-proxy"]
"quay.io" = ["http://10.0.0.5:5000"]
```

A mirror is `host[:port]`, optionally followed by a `/namespace`, such as a
Harbor proxy-cache project. `https://` is assumed. Mirrors work for any
registry with both engines:

- **Docker** gets one containerd `hosts.toml` per registry under
  `/etc/docker/certs.d/` in the VM. Docker 29 uses the containerd image store,
  so this works beyond Docker Hub. `daemon.json`'s `registry-mirrors` only
  covers Docker Hub.
- **Podman** gets `/etc/containers/registries.conf.d/50-lwm.conf`.

CA certificates from both sources go into the VM's system trust store. Images you
build and containers you run keep their own trust stores. That includes kind's
nodes, which also need their own mirror settings (`containerdConfigPatches`).

## Timezone

The VM uses the Mac's timezone and follows it while running, so it stays right
when you travel. To pin it, set `timezone = "UTC"` (or another name, such as
`"Europe/Paris"`) in `config.toml` and restart the machine.

Containers start in UTC unless their image says otherwise. To give one the Mac's
timezone, use any of these:

```sh
docker run -v /etc/localtime:/etc/localtime:ro ...
docker run -e TZ=Asia/Seoul ...    # the image needs tzdata
podman run --tz=local ...          # with --engine podman
```

## amd64 images

x86 images can run through [FEX](https://github.com/FEX-Emu/FEX), which is part
of the guest image. This is behind a cargo feature that is off by default, so
the released binary doesn't have it. Build lwm with it, then restart the machine:

```sh
cargo install --git https://github.com/aluminous/lwm --features x86-emulation
```

Then:

```sh
docker run --rm --platform linux/amd64 alpine uname -m    # x86_64
docker build --platform linux/amd64 .
```

The kernel opens FEX once at boot and uses that copy everywhere, so nothing is
mounted into containers. That covers nested ones too, such as an amd64 container
or build in a docker-in-docker pod on kind.

x86 programs expect stricter memory ordering than Arm gives them. A small kernel
module, `lwm_tso`, turns on Apple Silicon's x86 ordering for the emulated threads
only. Without it, FEX orders memory in software, which is slower.

32-bit x86 (`linux/386`) images work too.

To turn emulation off for one machine, set `x86_emulation = false` in `config.toml` and restart
the machine.

## Tested with

- `docker run --rm -it -p 8080:80 ...`: tty, exit status, cleanup and the port
  all work
- docker compose: builds, service DNS, named volumes, bind mounts from `/Users`
  and `/private/tmp`, published ports
- kind: `kind create cluster` (Ready in about 30 s), host `kubectl`,
  `extraPortMappings`, `kubectl exec`/`logs`/`port-forward`, `kind load docker-image`
- `--engine podman`: the Docker-compatible API and published ports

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
in `lwm.json`. The build leaves out device trees and the drivers for sound, cameras,
GPUs and sensors, which the VM doesn't have, and checks that this didn't change the
modules that containers, their networks and VPNs use.

It also contains two programs built from source by `image/build.sh`:

- FEX (MIT), from the release pinned in `image/fex/build.sh` plus these patches
  in `image/fex`:
  - `standalone.patch` makes FEX one static file that runs without its helper
    server and leaves no files in containers, keeps setuid programs safe from
    their caller's settings, and fixes a crash in 32-bit Alpine.
  - `sigreturn.patch` stops signals from overwriting a program's stack. It's
    [an open upstream fix](https://github.com/FEX-Emu/FEX/pull/6263).
  - `smc-mirrors.patch` stops FEX from running old code after a program changes
    it through a second mapping, which crashed the .NET SDK.
  - `signal-safepoints.patch` delivers signals only where the program's state is
    consistent, and applies what the handler changes. Without it,
    [Go](https://github.com/FEX-Emu/FEX/issues/5810) and multithreaded .NET
    programs crash.

  To update FEX, change the pin, drop the patches that upstream has taken, check
  that the others still apply, rebuild the image, and run `image/fex/test/run.sh`
  against a machine that uses it.
- `lwm_tso` (GPL-2.0), from `image/tso`, built for the image's kernel.

## libkrun

lwm uses libkrun 2.0.0 from crates.io. One change to its device crate is
vendored in [`vendor/krun-devices`](vendor/krun-devices/LWM-PATCHES.md):
`MADV_FREE_REUSABLE` for free page reports smaller than 2 MiB.

Connecting to a vsock port before the guest listens on it could wedge the vsock
muxer in libkrun 1.x, so lwm connects only after the guest reports it is up.

## License

Apache-2.0. `vendor/krun-devices` is libkrun code (Apache-2.0). The kernel module
in `image/tso` is GPL-2.0. The patches in `image/fex` change FEX, which is MIT.
