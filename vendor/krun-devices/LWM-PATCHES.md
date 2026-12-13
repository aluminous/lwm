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
3. `virtio/vsock/{unix,muxer,muxer_rxq,proxy}.rs`: half-close for host unix
   sockets. When a host client shuts down its write side, the guest gets
   VSOCK_OP_SHUTDOWN(SEND) and data from the guest keeps flowing. Before, the
   connection was reset and in-flight output was lost, so `docker run`,
   `docker exec`, compose and kind lost container output. Sends to a host end
   that's gone now reset the guest connection. The TSI proxies are unchanged.

All three are intended for upstream. `lwm.patch` is the full diff against the
crates.io source (`patch -p1` from this directory's parent).
