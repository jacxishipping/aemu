# aemu-graphics

Pure-Rust, CPU-only graphics for AEMU: no GPU, no OpenGL/Vulkan, no `unsafe`.
Everything is deterministic safe Rust (with optional rayon row parallelism for large
draws).

## Layout

- `color` — RGBA8 colors and straight-alpha blending (`blend_over`, `blend_to_opaque`,
  `modulate`).
- `framebuffer` — RGBA8888 `Framebuffer` with fill, pixel access, blending `fill_rect`,
  blit / alpha-blended blit, bilinear `resize`, `crop`, `DamageTracker`, a cached
  pre-scaled `Thumbnail`, and PNG/JPEG encoding (`encode`, `encode_png`, `encode_jpeg`,
  `to_screenshot`).
- `texture` — RGBA8888 `Texture` with nearest/bilinear filtering and
  clamp/repeat/mirror wrap modes.
- `raster` — `SoftwareRasterizer`: color/depth clears, filled rects (int and float),
  lines, triangles with the top-left fill rule, affine or perspective-correct
  interpolation, vertex colors, texture modulation, alpha blending, optional depth test,
  viewport + scissor clipping, and a `RasterStats` counter.
- `encode` — PNG/JPEG encoding and PNG decoding.
- `display` — lock-light `FrameStream` / `DisplaySurface` latest-frame handoff with
  immutable `Arc<Frame>` snapshots and screenshot conversion.
- `demo` — deterministic procedural scene + benchmark harness.

## Conventions

- Origin is top-left, +x right, +y down; pixels are sampled at centers `(x + 0.5, y + 0.5)`.
- Integer rects follow the top-left fill rule (`x <= px < x + w`, `y <= py < y + h`).
- Depth `z` is `0..=1`, smaller is nearer; the depth test is strict `<` against a buffer
  cleared to `1.0`.
- Colors are straight alpha; blending treats the destination as opaque.

## Example

```rust
use aemu_graphics::{Color, Framebuffer, ImageFormat};

let mut fb = Framebuffer::new(64, 64).unwrap();
fb.fill(Color::rgb(20, 20, 30));
fb.fill_rect(10, 10, 20, 10, Color::rgb(255, 0, 0));
let png = fb.encode(ImageFormat::Png).unwrap();
assert_eq!(&png.data[..8], b"\x89PNG\r\n\x1a\n");
```

## Measured benchmark

Measured on the build host (x86_64 Linux, 16 hardware threads, release build, CPU only):

```bash
cargo run --release -p aemu-graphics --example bench
```

Default run: 1280×720, 300 frames, 5 triangles / 251,266 pixels per frame (procedural
demo scene with gradients + textures):

| Configuration | Total | FPS | Throughput |
|---|---:|---:|---:|
| Sequential, perspective | 5.42 s | 55.4 | 13.9 Mpx/s |
| Sequential, affine | 4.97 s | 60.4 | 15.2 Mpx/s |
| Rayon parallel (16 threads), perspective | 8.01 s | 37.5 | 9.4 Mpx/s |
| Rayon parallel (16 threads), affine | 5.71 s | 52.5 | 13.2 Mpx/s |

PNG encode of the 1280×720 frame: 4.0–8.7 ms (295–303 KB); JPEG: 8.0–11.1 ms (~66 KB).

Note: for this light scene the rayon path is currently *slower* than the sequential
path because per-draw scheduling overhead dominates at five triangles per frame; the
parallel path helps when single large triangles/rects exceed `PARALLEL_PIXEL_THRESHOLD`
(16,384 pixels). A 640×360 × 120 frame run measured 84–94 FPS parallel vs 216–247 FPS
sequential. Optimizing the parallel dispatch is known follow-up work.

## Tests

```bash
cargo test -p aemu-graphics        # 70 tests (19 unit, 61 integration, 1 doc)
cargo clippy -p aemu-graphics --all-targets
```
