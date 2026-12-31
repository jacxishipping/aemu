//! CPU-only software rasterizer benchmark and demo driver.
//!
//! Usage:
//!   cargo run --release -p aemu-graphics --example bench
//!   cargo run --release -p aemu-graphics --example bench -- 1280 720 300
//!   cargo run --release -p aemu-graphics --example bench -- 1920 1080 100 --seq
//!   cargo run --release -p aemu-graphics --example bench -- --write-demo /tmp/demo
//!
//! The default run benchmarks 1280x720 for 300 frames, with rayon parallelization and
//! sequentially, with perspective-correct and affine interpolation, and prints the
//! measured wall-clock numbers.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use aemu_core::ImageFormat;
use aemu_graphics::demo::{benchmark, demo_checker_texture, host_fingerprint, render_demo_frame};
use aemu_graphics::raster::SoftwareRasterizer;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut width = 1280u32;
    let mut height = 720u32;
    let mut frames = 300u32;
    let mut sequential_only = false;
    let mut affine_only = false;
    let mut no_perspective = false;
    let mut parallel_only = false;
    let mut write_demo: Option<PathBuf> = None;
    let mut positionals: Vec<u32> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seq" => sequential_only = true,
            "--par" => parallel_only = true,
            "--affine" => affine_only = true,
            "--no-perspective" => no_perspective = true,
            "--write-demo" => {
                i += 1;
                let dir = args.get(i).ok_or("--write-demo needs a directory")?;
                write_demo = Some(PathBuf::from(dir));
            }
            "--help" | "-h" => {
                println!(
                    "usage: bench [WIDTH HEIGHT FRAMES] [--seq|--par] [--affine] [--no-perspective]\n\
                     \x20            [--write-demo DIR]\ndefaults: 1280 720 300"
                );
                return Ok(());
            }
            other => {
                let n: u32 = other
                    .parse()
                    .map_err(|_| format!("unexpected argument '{other}' (try --help)"))?;
                positionals.push(n);
            }
        }
        i += 1;
    }
    if let Some(v) = positionals.first() {
        width = *v;
    }
    if let Some(v) = positionals.get(1) {
        height = *v;
    }
    if let Some(v) = positionals.get(2) {
        frames = *v;
    }
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return Err(format!(
            "invalid size {width}x{height} (max 16384 per side)"
        ));
    }

    println!("host: {}", host_fingerprint());
    println!("surface: {width}x{height}, frames: {}", frames.max(1));

    if let Some(dir) = &write_demo {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let texture = demo_checker_texture();
        let mut r = SoftwareRasterizer::new(width, height).map_err(|e| e.to_string())?;
        render_demo_frame(&mut r, 0.4, width, height, &texture);
        let fb = r.framebuffer();
        let png = fb.encode(ImageFormat::Png).map_err(|e| e.to_string())?;
        let png_path = dir.join(format!("demo_{width}x{height}.png"));
        std::fs::write(&png_path, &png.data).map_err(|e| e.to_string())?;
        let jpeg = fb.encode(ImageFormat::Jpeg).map_err(|e| e.to_string())?;
        let jpeg_path = dir.join(format!("demo_{width}x{height}.jpg"));
        std::fs::write(&jpeg_path, &jpeg.data).map_err(|e| e.to_string())?;
        println!(
            "wrote {} ({} bytes) and {} ({} bytes); last frame stats: {:?}",
            png_path.display(),
            png.data.len(),
            jpeg_path.display(),
            jpeg.data.len(),
            r.stats()
        );
        return Ok(());
    }

    let threads = rayon::current_num_threads();
    let mut count = 0usize;
    for &perspective in &[true, false] {
        if affine_only && perspective {
            continue;
        }
        for &parallel in &[true, false] {
            if sequential_only && parallel {
                continue;
            }
            if parallel_only && !parallel {
                continue;
            }
            if no_perspective && perspective {
                continue;
            }
            if parallel && threads <= 1 {
                println!(
                    "note: only {threads} rayon thread available; parallel builds will not speed up"
                );
            }
            let rep = benchmark(width, height, frames, parallel, perspective)
                .map_err(|e| e.to_string())?;
            println!("RESULT {}", rep.summary());
            count += 1;
        }
    }
    println!("benchmark complete: {count} configuration(s)");
    Ok(())
}
