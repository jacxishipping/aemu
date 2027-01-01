# Phase 3 — virtio-net on the native VMM (Wave 1 + adapter)

Recorded 2027-01-01 on the AEMU native KVM backend (pure-Rust microVM, no QEMU)
using the Alpine `vmlinuz-virt` 6.12 kernel and an initramfs derived from
Alpine's `initramfs-virt` (adds `virtio_net` plus a probe `/init`).

## What landed

- `crates/aemu-virtio/src/net.rs` — virtio-net device model (device id 1,
  modern-only): 12-byte `virtio_net_hdr`, RX/TX split queues, config space with
  MAC + status + max-pairs + MTU; `NetBackend` trait. `VIRTIO_F_VERSION_1` and
  `VIRTIO_NET_F_MAC` only (no offloads, no MRG_RXBUF).
- `crates/aemu-net` — user-mode network on smoltcp: ARP (guest, gateway, DNS),
  DHCP server, ICMP echo, DNS stub, TCP port forwards (guest connections to
  `guest_ip:guest_port` are relayed to `127.0.0.1:host_port`). Adapter-level
  checksum and ARP/DHCP/TCP fixes are part of commit `4fb520f`.
- `crates/aemu-vmm/src/net.rs` — `UserNetBackend`, the `NetBackend` impl that
  drives `aemu_net::UserNet` with a monotonic millisecond clock.
- `crates/aemu-vmm/src/bus.rs` + `vm.rs` — virtio-net attached at MMIO slot 4
  (`NET_MMIO_SLOT = 4`, legacy ISA line 11), `MmioBus::poll_net_rx`, and a
  per-VM net pump thread (`spawn_net_pump`) that wakes the vCPU thread every
  2 ms so the run loop can poll the stack and deliver host-originated frames
  (ARP replies, DHCP offers, TCP responses) into the guest RX queue and raise
  the slot interrupt. Without the pump only guest-notify-triggered frames
  (DHCP request path) moved; TCP responses stalled.
- `VmConfig.virtio_net: Option<NetConfig>` (default `None`; enabled for native
  instances by `VmConfig::from_instance_spec`), `boot_linux --net
  --net-forward HOST:GUEST`.

## Evidence — guest Linux probes virtio-net, DHCP, ICMP and a forwarded TCP port

Initramfs `/init`: `modprobe virtio_net`, `ip link set eth0 up`, BusyBox
`udhcpc` (Alpine default script), then static `ifconfig eth0 10.0.2.16/24`,
`route add default gw 10.0.2.2`, `ping 10.0.2.2`, and
`wget http://10.0.2.15:80/probe.txt` (the port forward `18080:80` relays that
to a Python `http.server` on host `127.0.0.1:18080` serving
`AEMU_FORWARD_OK`).

Command:

```
target/debug/examples/boot_linux --net --net-forward 18080:80 \
  /tmp/aemu-boot/vmlinuz-virt /tmp/initramfs-net.gz 256 60000
```

Serial excerpt:

```
PROBE: starting
PROBE: loaded virtio_net
2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc pfifo_fast state UP qlen 1000
    link/ether 52:54:00:12:34:56 brd ff:ff:ff:ff:ff:ff
udhcpc: broadcasting discover
udhcpc: broadcasting select for 10.0.2.15, server 10.0.2.2
udhcpc: lease of 10.0.2.15 obtained from 10.0.2.2, lease time 3600
64 bytes from 10.0.2.2: seq=0 ttl=64 time=8.130 ms
PROBE: PING_GATEWAY_OK
PROBE: forwarded HTTP request
PROBE: wget_rc=0
AEMU_FORWARD_OK
PROBE: body_end
PROBE: DONE
[    3.241006] reboot: Power down
summary: elapsed_ms=4029 serial_bytes=16827 exit=Shutdown virtio_gpu=false virtio_input=false virtio_net=true
```

Host-side access log:

```
127.0.0.1 - - [01/Jan/2027 05:59:06] "GET /probe.txt HTTP/1.1" 200 -
```

Guest ACPI poweroff (`echo o > /proc/sysrq-trigger`) exits as `Shutdown`.

## Known limitation

The forward contract is `guest_ip:guest_port` → `127.0.0.1:host_port`. A guest
that took the DHCP lease (`10.0.2.15/24`) treats `10.0.2.15` as its own local
address, so Linux never sends frames for that destination over the NIC; the
probe therefore keeps `eth0` on `10.0.2.16` while reaching the forward at
`10.0.2.15:80`. Accepting the gateway address (`10.0.2.2`) or a dedicated
service address as a forward destination is a Wave 2/3 follow-up so a DHCP
guest can reach host-forwarded ports without an address change.
