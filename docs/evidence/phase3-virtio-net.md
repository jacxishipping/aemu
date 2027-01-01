# Phase 3 Task A — virtio-net device (`aemu-virtio`)

Commit `3ca1314` on `phase-3`.

## What landed

- `crates/aemu-virtio/src/net.rs` (792 lines): `NetDevice<B: NetBackend>`
  implementing `VirtioDevice`, device id 1 (`DEVICE_TYPE_NET`), exported from
  the crate root along with `NetBackend`, `NetStats`, `MacAddr`, `DEFAULT_MAC`,
  `DEFAULT_MTU` and the feature/status constants.
- Config space: MAC at `0x00..0x06`, link `Status` at `0x06` (backed by
  `VIRTIO_NET_S_LINK_UP` and the backend's `link_up()`), `MQ` at `0x08`,
  `MaxPairs` at `0x0a`, `MTU` at `0x0c`.
- Features: `VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC` (mergeable RX buffers off).
- Two queues: 0 = RX (host→guest), 1 = TX (guest→host), 12-byte
  `virtio_net_hdr` prefix stripped on TX and prepended on RX.
- RX delivery: frames polled from the backend are written as header+payload
  into available guest buffers; a frame with no buffer, or larger than a queue's
  buffers, is dropped and counted. TX frames are dropped while the link is down.
- `reset` clears queue state and pending frames but keeps backend and MAC;
  queue reset drops pending frames only for the RX queue.
- `SharedMem`-based unit tests with a recording backend cover TX/RX framing,
  ring wrapping, link-down drops, buffer-size edge cases, and queue reset.

## Verification

```
$ cargo test -p aemu-virtio
test result: ok. 75 passed; 0 failed; 0 ignored
$ cargo clippy -p aemu-virtio --all-targets -- -D warnings   # clean
$ cargo fmt -p aemu-virtio -- --check                        # clean
```

## Limits

- No `VIRTIO_NET_F_MRG_RXBUF`, no checksum/GSO offloads (features not offered).
- The user-mode network adapter and slot 4 wiring arrive in Wave 2.
