//! Thread-safe latest-frame handoff for dashboards and screenshot consumers.
//!
//! The producer publishes a completed [`Framebuffer`] by swapping an `Arc<Frame>` into a
//! shared slot; consumers clone the `Arc` (cheap, lock held only for the pointer clone)
//! and encode or inspect it without ever blocking the producer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use aemu_core::{ImageFormat, Screenshot};

use crate::error::GraphicsError;
use crate::framebuffer::{Framebuffer, Thumbnail};

/// One published frame, immutable once shared.
#[derive(Clone, Debug)]
pub struct Frame {
    seq: u64,
    captured_at_ms: u64,
    framebuffer: Framebuffer,
}

impl Frame {
    /// Monotonic sequence number starting at 1 for the first published frame.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Host timestamp (milliseconds) supplied with the frame.
    pub fn captured_at_ms(&self) -> u64 {
        self.captured_at_ms
    }

    /// The complete framebuffer for this frame.
    pub fn framebuffer(&self) -> &Framebuffer {
        &self.framebuffer
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.framebuffer.width()
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.framebuffer.height()
    }

    /// The pre-scaled thumbnail, if one was computed before publishing or cached on the
    /// framebuffer (see [`DisplaySurface::present`]).
    pub fn thumbnail(&self) -> Option<&Thumbnail> {
        self.framebuffer.thumbnail()
    }

    /// Encodes this frame (optionally scaled to `max_dim` on the longest edge) into a
    /// `aemu_core::Screenshot`.
    pub fn screenshot(
        &self,
        format: ImageFormat,
        max_dim: Option<u32>,
        captured_at_ms: u64,
    ) -> Result<Screenshot, GraphicsError> {
        self.framebuffer
            .to_screenshot(format, max_dim, captured_at_ms)
    }
}

#[derive(Debug, Default)]
struct StreamState {
    frame: Option<Arc<Frame>>,
    seq: u64,
}

/// A latest-value store for frames: publishing replaces the previous frame, and readers
/// always get a complete, immutable `Arc<Frame>` snapshot.
#[derive(Debug, Default)]
pub struct FrameStream {
    state: RwLock<StreamState>,
    latest_seq: AtomicU64,
}

impl FrameStream {
    /// Creates an empty stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes `framebuffer` as the latest frame and returns its sequence number
    /// (starting at 1). The framebuffer is moved, not copied. A cached thumbnail (see
    /// [`Framebuffer::thumbnail_now`]) stays attached to the published frame.
    pub fn publish(&self, framebuffer: Framebuffer, captured_at_ms: u64) -> u64 {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.seq += 1;
        let seq = state.seq;
        state.frame = Some(Arc::new(Frame {
            seq,
            captured_at_ms,
            framebuffer,
        }));
        self.latest_seq.store(seq, Ordering::Release);
        seq
    }

    /// Returns a cheap `Arc` snapshot of the latest frame, or `None` if none was published.
    pub fn latest(&self) -> Option<Arc<Frame>> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.frame.clone()
    }

    /// Non-blocking variant of [`Self::latest`]: returns `None` if the slot is currently
    /// being written (or no frame was published yet).
    pub fn try_latest(&self) -> Option<Arc<Frame>> {
        let state = self.state.try_read().ok()?;
        state.frame.clone()
    }

    /// Sequence number of the most recently published frame (0 if none).
    pub fn latest_seq(&self) -> u64 {
        self.latest_seq.load(Ordering::Acquire)
    }

    /// Encodes the latest frame as a `aemu_core::Screenshot`. Returns `Ok(None)` when no
    /// frame has been published.
    pub fn screenshot(
        &self,
        format: ImageFormat,
        max_dim: Option<u32>,
        captured_at_ms: u64,
    ) -> Result<Option<Screenshot>, GraphicsError> {
        match self.latest() {
            Some(frame) => frame.screenshot(format, max_dim, captured_at_ms).map(Some),
            None => Ok(None),
        }
    }
}

/// Convenience wrapper around [`FrameStream`] that keeps a pre-scaled thumbnail cache for
/// dashboard consumers.
#[derive(Debug)]
pub struct DisplaySurface {
    stream: FrameStream,
    thumb_max_dim: Option<u32>,
}

impl DisplaySurface {
    /// Creates a surface. When `thumb_max_dim` is `Some(n)`, every presented frame has
    /// its bilinear thumbnail (fit inside `n` px on the longest edge) computed before
    /// publishing, so dashboards can read it without resampling.
    pub fn new(thumb_max_dim: Option<u32>) -> Self {
        Self {
            stream: FrameStream::new(),
            thumb_max_dim,
        }
    }

    /// Publishes the next frame and returns its sequence number. Any previously published
    /// frame is released once its last `Arc` snapshot is dropped.
    pub fn present(&self, mut framebuffer: Framebuffer, captured_at_ms: u64) -> u64 {
        if let Some(max_dim) = self.thumb_max_dim {
            // A zero max_dim or odd size simply leaves the thumbnail cache empty.
            let _ = framebuffer.thumbnail_now(max_dim);
        }
        self.stream.publish(framebuffer, captured_at_ms)
    }

    /// Snapshots the latest frame.
    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.stream.latest()
    }

    /// Non-blocking latest snapshot.
    pub fn try_latest(&self) -> Option<Arc<Frame>> {
        self.stream.try_latest()
    }

    /// Latest sequence number (0 if nothing was presented).
    pub fn latest_seq(&self) -> u64 {
        self.stream.latest_seq()
    }

    /// The underlying frame stream.
    pub fn stream(&self) -> &FrameStream {
        &self.stream
    }

    /// Snapshot of the latest frame's pre-scaled thumbnail (a pixel copy), if configured.
    pub fn thumbnail(&self) -> Option<Thumbnail> {
        self.latest().and_then(|f| f.thumbnail().cloned())
    }

    /// Encodes the latest frame into a `Screenshot` (scaled to `max_dim` if given, using
    /// bilinear downscaling; the pre-scaled thumbnail is not reused for arbitrary sizes).
    pub fn screenshot(
        &self,
        format: ImageFormat,
        max_dim: Option<u32>,
        captured_at_ms: u64,
    ) -> Result<Option<Screenshot>, GraphicsError> {
        self.stream.screenshot(format, max_dim, captured_at_ms)
    }
}

impl Default for DisplaySurface {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Color;
    use crate::encode::decode_png;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::thread;

    fn solid(w: u32, h: u32, c: Color) -> Framebuffer {
        let mut fb = Framebuffer::new(w, h).unwrap();
        fb.fill(c);
        fb.clear_damage();
        fb
    }

    #[test]
    fn publish_and_snapshot() {
        let stream = FrameStream::new();
        assert!(stream.latest().is_none());
        assert_eq!(stream.latest_seq(), 0);
        assert!(
            stream
                .screenshot(ImageFormat::Png, None, 0)
                .unwrap()
                .is_none()
        );

        let fb = solid(8, 6, Color::RED);
        let seq = stream.publish(fb, 100);
        assert_eq!(seq, 1);
        let frame = stream.latest().unwrap();
        assert_eq!(frame.seq(), 1);
        assert_eq!(frame.captured_at_ms(), 100);
        assert_eq!((frame.width(), frame.height()), (8, 6));
        assert_eq!(frame.framebuffer().get_pixel(3, 2), Some(Color::RED));
        // Same snapshot is returned twice and shares the allocation.
        let again = stream.latest().unwrap();
        assert!(Arc::ptr_eq(&frame, &again));

        let seq2 = stream.publish(solid(4, 4, Color::BLUE), 200);
        assert_eq!(seq2, 2);
        let f2 = stream.latest().unwrap();
        assert_eq!(f2.seq(), 2);
        assert_eq!((f2.width(), f2.height()), (4, 4));
        // The old snapshot remains valid and unchanged after publishing a new frame.
        assert_eq!((frame.width(), frame.height()), (8, 6));
        assert_eq!(frame.framebuffer().get_pixel(3, 2), Some(Color::RED));
        assert_eq!(stream.latest_seq(), 2);
    }

    #[test]
    fn screenshot_from_stream() {
        let stream = FrameStream::new();
        stream.publish(solid(20, 10, Color::rgb(10, 20, 30)), 7);
        let shot = stream
            .screenshot(ImageFormat::Png, Some(10), 55)
            .unwrap()
            .unwrap();
        assert_eq!((shot.width, shot.height), (10, 5));
        assert_eq!(shot.format, ImageFormat::Png);
        assert_eq!(shot.captured_at_ms, 55);
        let dec = decode_png(&shot.data).unwrap();
        assert_eq!(dec.get_pixel(3, 2), Some(Color::rgb(10, 20, 30)));
    }

    #[test]
    fn display_surface_caches_thumbnail() {
        let surface = DisplaySurface::new(Some(8));
        surface.present(solid(32, 16, Color::GREEN), 1);
        let frame = surface.latest().unwrap();
        let thumb = frame.thumbnail().expect("thumbnail computed at present");
        assert_eq!((thumb.width(), thumb.height()), (8, 4));
        assert_eq!(thumb.as_rgba().len(), 8 * 4 * 4);
        assert_eq!(surface.thumbnail().unwrap(), thumb.clone());
        let enc = thumb.encode(ImageFormat::Png).unwrap();
        assert!(decode_png(&enc.data).is_ok());
    }

    #[test]
    fn concurrent_publishers_and_readers_never_see_torn_frames() {
        let surface = Arc::new(DisplaySurface::new(Some(16)));
        let stop = Arc::new(AtomicBool::new(false));
        let max_seq_seen = Arc::new(AtomicU64::new(0));
        let torn = Arc::new(AtomicU64::new(0));

        // Two producer threads publish single-color frames tagged by color.
        let mut producers = Vec::new();
        for t in 0..2u64 {
            let surface = Arc::clone(&surface);
            producers.push(thread::spawn(move || {
                for i in 0..200u64 {
                    let v = ((t * 200 + i) % 250 + 1) as u8;
                    surface.present(solid(24, 16, Color::rgb(v, v, v)), i);
                }
            }));
        }
        // Two consumer threads verify every snapshot is internally consistent.
        let barrier = Arc::new(Barrier::new(3));
        let mut consumers = Vec::new();
        for _ in 0..2 {
            let surface = Arc::clone(&surface);
            let stop = Arc::clone(&stop);
            let max_seq_seen = Arc::clone(&max_seq_seen);
            let torn = Arc::clone(&torn);
            let barrier = Arc::clone(&barrier);
            consumers.push(thread::spawn(move || {
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    if let Some(frame) = surface.try_latest().or_else(|| surface.latest()) {
                        max_seq_seen.fetch_max(frame.seq(), Ordering::Relaxed);
                        let data = frame.framebuffer().as_rgba();
                        let first = data[0];
                        // Every 4 bytes must hold the same gray value across the frame.
                        for px in data.chunks_exact(4) {
                            if px[0] != first || px[1] != first || px[2] != first || first == 0 {
                                torn.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                        }
                        if let Some(thumb) = frame.thumbnail() {
                            if thumb.width() != 16 || thumb.height() != 11 {
                                torn.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }));
        }
        barrier.wait();
        for p in producers {
            p.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        for c in consumers {
            c.join().unwrap();
        }
        assert_eq!(torn.load(Ordering::Relaxed), 0);
        assert_eq!(surface.latest_seq(), 400);
        assert!(max_seq_seen.load(Ordering::Relaxed) > 0);
        let last = surface.latest().unwrap();
        assert_eq!(last.seq(), 400);
    }
}
