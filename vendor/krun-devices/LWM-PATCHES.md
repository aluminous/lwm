# krun-devices 0.1.0-2.0.0, patched for lwm

Unmodified source of the `krun-devices` crate from crates.io (libkrun v2.0.0,
Apache-2.0, https://github.com/containers/libkrun), plus `lwm.patch`:

- `virtio/balloon/macos.rs`: free page reports that REPLACE can't swap for a
  fresh VM object (smaller than 2 MiB) are released with MADV_FREE_REUSABLE
  instead of MADV_FREE when `KRUN_SMALL_RELEASE=reusable` is set.

It is intended for upstream. `lwm.patch` is the full diff against the crates.io
source (`patch -p1` from this directory's parent).

Two patches that lwm carried for libkrun 1.19.8 are no longer needed. 2.0.0 has
half-close for vsock connections to host unix sockets. It also has DAX for
read-only virtio-fs mappings, but lwm doesn't use DAX: 2.0.0's `FsDevice` never
calls `set_map_sender` on macOS, so no file can be mapped into the guest.
