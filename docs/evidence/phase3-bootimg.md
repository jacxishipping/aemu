# Phase 3 Task D — Android boot images (`aemu-bootimg`)

Commit `5491a32` on `phase-3`.

## What landed

New crate `crates/aemu-bootimg` with four modules:

- `bootimg.rs`: `BootImage::parse` for `boot.img` header v2 (1660-byte header,
  page size at `0x24`, cmdline + extra_cmdline merged), v3/v4 (1580/1584-byte
  headers on a fixed 4096-byte page; v4 `signature_size` at `0x62c`, signature
  pages skipped, trailing bootconfig payloads recognised when they fit exactly).
  `VendorBoot::parse` for `vendor_boot.img` v3 (2112-byte) and v4 (2128-byte)
  headers: page-aligned ramdisk, DTB, vendor ramdisk table, vendor bootconfig.
- `ramdisk.rs`: `is_gzip`, `gzip_decompress`, `gzip_compress` (flate2, rust
  backend), `merge_initrd` (gzip inputs decompressed; base padded to 4 bytes,
  concatenated base-first, which is valid newc for Linux initramfs).
- `bootconfig.rs`: `parse_bootconfig` / `parse_bootconfig_checked` (footer
  `[u32 padded_size][u32 checksum][#BOOTCONFIG\n]`), `render_bootconfig[_text]`,
  `bootconfig_checksum` (wrapping 32-bit byte sum of padded text, matching Linux
  `xbc_calc_checksum`), and `minimal_android(MinimalAndroidConfig)` emitting an
  `androidboot.*` key set for a CPU-only virtual display (minigbm,
  drm_hwcomposer, ANGLE, lavapipe, `opengles.version=196609`, optional
  `adbd.tcp.port`, serialno and hypervisor keys).

Layouts were checked against upstream AOSP `bootimg.h` / `mkbootimg.py` and
Linux `init/main.c` + `bootconfig.h`. Notably, AOSP boot v4 does **not** carry
bootconfig; bootconfig lives in `vendor_boot` v4, so the plan's guessed
`0x400`/`0x4400` offsets were replaced by the real layouts.

## Verification

```
$ cargo test -p aemu-bootimg
test result: ok. 15 passed; 0 failed; 0 ignored
$ cargo clippy -p aemu-bootimg --all-targets -- -D warnings   # clean
$ cargo fmt -p aemu-bootimg -- --check                        # clean
```

Tests build synthetic images in memory and round-trip every parser: v2/v3/v4
boot, v3/v4 vendor_boot (including non-default page size and bootconfig),
gzip round trip, mixed gzip/raw initrd merge, bootconfig render/parse/checksum,
footer trailing alignment bytes, the minimal Android key set, and malformed
magic/truncation/out-of-bounds errors.

## Limits

- Nested `key { ... }` bootconfig blocks are not supported (dotted keys only).
- Vendor v4 ramdisk table entries and boot signature contents are skipped,
  used only for offset math.
- `merge_initrd` concatenates newc archives; it does not extract or
  de-duplicate files.
- Not yet wired into the `aemu-vmm` loader (Wave 2).
