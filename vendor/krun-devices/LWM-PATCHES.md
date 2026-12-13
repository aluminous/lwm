# krun-devices 0.1.0-1.19.8, patched for lwm

Unmodified source of the `krun-devices` crate from crates.io (libkrun v1.19.8,
Apache-2.0, https://github.com/containers/libkrun), plus `lwm.patch`:

1. `virtio/fs/macos/passthrough.rs`: virtio-fs DAX windows are always mmapped
   PROT_READ|PROT_WRITE from an O_RDWR fd (MAP_PRIVATE fallback for files the
   host can't write). The worker maps every window into the guest RWX, and
   Hypervisor.framework refuses to map a read-only host mapping writable, so
   read-only SETUPMAPPING failed with HV_ERROR.
2. `virtio/balloon/macos.rs`: free page reports that REPLACE can't swap for a
   fresh VM object (smaller than 2 MiB) are released with MADV_FREE_REUSABLE
   instead of MADV_FREE when `KRUN_SMALL_RELEASE=reusable` is set.

Both are intended for upstream.
