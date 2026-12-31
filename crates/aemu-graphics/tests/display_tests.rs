//! Integration tests for the lock-light latest-frame store and `aemu_core::Screenshot`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use aemu_graphics::display::{DisplaySurface, FrameStream};
use aemu_graphics::{Color, Framebuffer, ImageFormat, decode_png};

fn solid(w: u32, h: u32, c: Color) -> Framebuffer {
    let mut fb = Framebuffer::new(w, h).unwrap();
    fb.fill(c);
    fb
}

#[test]
fn sequence_numbers_and_snapshots() {
    let stream = FrameStream::new();
    assert!(stream.latest().is_none());
    assert_eq!(stream.latest_seq(), 0);

    let fb = solid(4, 3, Color::rgb(10, 20, 30));
    let seq = stream.publish(fb.clone(), 111);
    assert_eq!(seq, 1);
    assert_eq!(stream.latest_seq(), 1);
    let f1 = stream.latest().unwrap();
    assert_eq!(f1.seq(), 1);
    assert_eq!(f1.captured_at_ms(), 111);
    assert_eq!((f1.width(), f1.height()), (4, 3));
    assert_eq!(
        f1.framebuffer().get_pixel(0, 0),
        Some(Color::rgb(10, 20, 30))
    );
    // Repeated snapshots share the same Arc allocation.
    let f1b = stream.latest().unwrap();
    assert!(Arc::ptr_eq(&f1, &f1b));
    // try_latest returns the same snapshot when the slot is not being written.
    assert!(stream.try_latest().is_some());

    // Publish a second frame; the old snapshot remains valid and unchanged.
    let seq2 = stream.publish(solid(4, 3, Color::rgb(40, 50, 60)), 222);
    assert_eq!(seq2, 2);
    let f2 = stream.latest().unwrap();
    assert_eq!(f2.seq(), 2);
    assert_eq!(f2.captured_at_ms(), 222);
    assert_eq!(
        f2.framebuffer().get_pixel(0, 0),
        Some(Color::rgb(40, 50, 60))
    );
    assert_eq!(
        f1.framebuffer().get_pixel(0, 0),
        Some(Color::rgb(10, 20, 30))
    );
    assert_eq!(f1.seq(), 1);
    assert!(!Arc::ptr_eq(&f1, &f2));
}

#[test]
fn frame_screenshot_and_thumbnail_cache() {
    let mut fb = Framebuffer::new(20, 10).unwrap();
    fb.fill(Color::rgb(100, 110, 120));
    fb.fill_rect(2, 1, 4, 3, Color::RED);
    // Attach a pre-scaled thumbnail before publishing; it must travel with the frame.
    let thumb = fb.thumbnail_now(10).unwrap().clone();
    assert_eq!((thumb.width(), thumb.height()), (10, 5));

    let stream = FrameStream::new();
    stream.publish(fb, 7);
    let f = stream.latest().unwrap();
    let cached = f.thumbnail().expect("thumbnail attached at publish");
    assert_eq!(cached.as_rgba(), thumb.as_rgba());
    assert_eq!(
        cached.encode(ImageFormat::Png).unwrap().data[..8],
        *b"\x89PNG\r\n\x1a\n"
    );

    let shot = f.screenshot(ImageFormat::Png, None, 1234).unwrap();
    assert_eq!((shot.width, shot.height), (20, 10));
    assert_eq!(shot.format, ImageFormat::Png);
    assert_eq!(shot.captured_at_ms, 1234);
    let dec = decode_png(&shot.data).unwrap();
    assert_eq!(dec.get_pixel(2, 1), Some(Color::RED));

    let small = f.screenshot(ImageFormat::Jpeg, Some(10), 1235).unwrap();
    assert_eq!((small.width, small.height), (10, 5));
    assert_eq!(&small.data[..2], &[0xFF, 0xD8]);

    // Stream-level helper: Ok(None) when empty, Some after publish.
    let empty = FrameStream::new();
    assert!(
        empty
            .screenshot(ImageFormat::Png, None, 0)
            .unwrap()
            .is_none()
    );
    let s = stream
        .screenshot(ImageFormat::Png, Some(8), 9)
        .unwrap()
        .unwrap();
    assert_eq!((s.width, s.height), (8, 4));

    // Invalid thumbnail size surfaces as an error.
    assert!(f.screenshot(ImageFormat::Png, Some(0), 0).is_err());
}

#[test]
fn display_surface_computes_thumbnail_and_handles_empty() {
    let surface = DisplaySurface::new(Some(8));
    assert!(surface.latest().is_none());
    assert_eq!(surface.latest_seq(), 0);
    assert!(surface.try_latest().is_none());
    assert!(surface.thumbnail().is_none());
    assert!(
        surface
            .screenshot(ImageFormat::Png, None, 0)
            .unwrap()
            .is_none()
    );

    let seq = surface.present(solid(32, 16, Color::GREEN), 1);
    assert_eq!(seq, 1);
    let frame = surface.latest().unwrap();
    let thumb = frame.thumbnail().expect("thumbnail computed at present");
    assert_eq!((thumb.width(), thumb.height()), (8, 4));
    assert_eq!(thumb.as_rgba().len(), 8 * 4 * 4);
    assert_eq!(surface.thumbnail().unwrap().as_rgba(), thumb.as_rgba());

    // Without a configured thumbnail size no thumbnail is attached.
    let plain = DisplaySurface::new(None);
    plain.present(solid(10, 10, Color::RED), 2);
    assert!(plain.latest().unwrap().thumbnail().is_none());
    assert_eq!(plain.stream().latest_seq(), 1);

    // A zero max_dim simply yields no thumbnail rather than panicking.
    let zero = DisplaySurface::new(Some(0));
    zero.present(solid(10, 10, Color::RED), 3);
    assert!(zero.latest().unwrap().thumbnail().is_none());
}

#[test]
fn display_surface_publishes_snapshots_that_do_not_alias() {
    let surface = DisplaySurface::new(None);
    let mut fb = solid(8, 8, Color::rgb(7, 8, 9));
    surface.present(fb.clone(), 0);
    let first = surface.latest().unwrap();
    fb.fill(Color::BLUE);
    surface.present(fb.clone(), 1);
    let second = surface.latest().unwrap();
    assert_eq!(surface.latest_seq(), 2);
    assert_eq!(first.seq(), 1);
    assert_eq!(second.seq(), 2);
    assert_eq!(
        first.framebuffer().get_pixel(0, 0),
        Some(Color::rgb(7, 8, 9))
    );
    assert_eq!(second.framebuffer().get_pixel(0, 0), Some(Color::BLUE));
    let old_px = decode_png(&first.screenshot(ImageFormat::Png, None, 0).unwrap().data).unwrap();
    let new_px = decode_png(&second.screenshot(ImageFormat::Png, None, 1).unwrap().data).unwrap();
    assert_eq!(old_px.get_pixel(5, 5), Some(Color::rgb(7, 8, 9)));
    assert_eq!(new_px.get_pixel(5, 5), Some(Color::BLUE));
}

#[test]
fn multi_producer_consumers_stay_consistent() {
    // 4 producers and 4 consumers hammer a shared DisplaySurface; every snapshot a
    // consumer sees must be internally consistent: every pixel equals the frame's
    // gray tag, and sequence numbers are monotonic per consumer.
    let surface = Arc::new(DisplaySurface::new(Some(8)));
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(9));
    let torn = Arc::new(AtomicU64::new(0));
    let max_seq_seen = Arc::new(AtomicU64::new(0));

    let mut producers = Vec::new();
    for t in 0..4u32 {
        let surface = Arc::clone(&surface);
        let barrier = Arc::clone(&barrier);
        producers.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..400u32 {
                let g = ((t * 400 + i) % 250 + 1) as u8;
                surface.present(solid(16, 12, Color::rgb(g, g, g)), i as u64);
            }
        }));
    }
    let mut consumers = Vec::new();
    for _ in 0..4 {
        let surface = Arc::clone(&surface);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        let torn = Arc::clone(&torn);
        let max_seq_seen = Arc::clone(&max_seq_seen);
        consumers.push(thread::spawn(move || {
            barrier.wait();
            let mut last_seq = 0u64;
            while !stop.load(Ordering::Relaxed) {
                if let Some(frame) = surface.try_latest().or_else(|| surface.latest()) {
                    let seq = frame.seq();
                    assert!(seq >= last_seq, "sequence must not go backwards");
                    last_seq = seq;
                    let data = frame.framebuffer().as_rgba();
                    let first = data[0];
                    if !data
                        .chunks_exact(4)
                        .all(|p| p[0] == first && p[1] == first && p[2] == first && first != 0)
                    {
                        torn.fetch_add(1, Ordering::Relaxed);
                    }
                    max_seq_seen.fetch_max(seq, Ordering::Relaxed);
                    // Also exercise the attached thumbnail path concurrently.
                    if let Some(t) = frame.thumbnail() {
                        assert_eq!((t.width(), t.height()), (8, 6));
                    }
                }
            }
        }));
    }
    barrier.wait();
    for h in producers {
        h.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for h in consumers {
        h.join().unwrap();
    }
    assert_eq!(torn.load(Ordering::Relaxed), 0, "consumers saw torn frames");
    assert_eq!(surface.latest_seq(), 1600);
    assert!(max_seq_seen.load(Ordering::Relaxed) > 0);
    let f = surface.latest().unwrap();
    assert_eq!(f.seq(), 1600);
    let data = f.framebuffer().as_rgba();
    assert!(data.chunks_exact(4).all(|p| p[0] == data[0]));
    assert!(f.thumbnail().is_some());
}
