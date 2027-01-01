# Phase 3 evidence — virtio-net on the native KVM platform

Date: 2027-01-01. Host: Linux x86_64, `/dev/kvm`, no GPU; Alpine `vmlinuz-virt`
(6.12.115-0-virt) + an initramfs built from Alpine's `initramfs-virt` with a
custom `/init`.

## What was wired

- `aemu-vmm` gains `src/net.rs` (`UserNetBackend`): adapts `aemu-net`'s
  `UserNet` to `aemu_virtio::net::NetBackend`, with a monotonic millisecond
  clock and buffered replies from `process_guest_frame`.
- `MmioBus` gains `MmioDevice::Net(Box<VirtioMmio<NetDevice<UserNetBackend>>>)`
  on slot 4 (legacy ISA IRQ line 11), `attach_net`, `net`, `net_mut`, and
  `write_net` (queue-notify → `adopt_geometry` → `process_queue` → queue IRQ
  only when work completed).
- `VmConfig.virtio_net: Option<NetConfig>` (serde, default `None`), where
  `NetConfig` carries guest/gateway/DNS IPv4 addresses, prefix, MTU and TCP
  `forward` pairs; it converts into `aemu_net::UserNetConfig`.
  `VmConfig::from_instance_spec` enables it for `BackendKind::Native`.
- The user-mode network defaults to `10.0.2.15/24`, gateway `10.0.2.2`, DNS
  `10.0.2.3`, MAC `52:54:00:12:34:56`, MTU 1500.
- `boot_linux` example: `--net` enables the device and `--net-forward
  HOST:GUEST` adds a forward.

## Real KVM boot (virtio-net + DHCP)

Command:

```
cargo run -p aemu-vmm --example boot_linux -- --net \
  /tmp/aemu-boot/vmlinuz-virt /tmp/aemu-net-test.gz 256 25000
```

Guest init mounts proc/sys/dev, runs `modprobe virtio_net`, brings `eth0` up
and runs `udhcpc`. Serial console:

```
AEMU_NET_TEST_START
...
2: eth0: <BROADCAST,MULTICAST> mtu 1500 qdisc noop state DOWN qlen 1000
    link/ether 52:54:00:12:34:56 brd ff:ff:ff:ff:ff:ff
udhcpc: broadcasting discover
udhcpc: broadcasting select for 10.0.2.15, server 10.0.2.2
udhcpc: lease of 10.0.2.15 obtained from 10.0.2.2, lease time 3600
2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> ... state UP qlen 1000
    inet 10.0.2.15/24 scope global eth0
default via 10.0.2.2 dev eth0
10.0.2.0/24 dev eth0 scope link  src 10.0.2.15
AEMU_NET_TEST_DONE
```

Boot completed in 2.5 s wall time (`exit=Shutdown` via ACPI S5).

## Findings and limits

- **TCP port forwards were exercised by the `aemu-net` integration tests only,
  not from a real Linux guest.** The forward listens on
  `guest_ip:guest_port`; a real guest routing traffic to its own address
  (`10.0.2.15`) short-circuits via the loopback device, so the SYN never
  reaches `eth0`. Connecting to an address the guest does not own (gateway or
  peer address) would reach the wire but smoltcp only accepts packets addressed
  to the interface's single address. Fixing this (host-to-guest ADB forwarding)
  is a Wave 3 follow-up: either an additional interface address for forwards or
  a host-listener → smoltcp-client relay.
- The native platform still boots Linux only; no Android userspace yet.
