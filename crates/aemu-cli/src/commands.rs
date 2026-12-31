//! Subcommand implementations for the `aemu` binary.

use crate::{Command, UpArgs, default_data_dir, http};
use aemu_core::device::SwipeRequest;
use aemu_core::{AgentControl, BackendKind, InstanceId, InstanceSpec};
use aemu_input::{DisplayBounds, GesturePlanner};
use aemu_runtime::{AemuRuntime, RuntimeConfig};
use serde_json::{Value, json};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

fn runtime(data_dir: Option<std::path::PathBuf>) -> aemu_core::Result<AemuRuntime> {
    let mut config = RuntimeConfig::new(data_dir.unwrap_or_else(default_data_dir));
    if let Some(avd_home) = std::env::var_os("ANDROID_AVD_HOME").filter(|v| !v.is_empty()) {
        config = config.with_avd_home(std::path::PathBuf::from(avd_home));
    }
    AemuRuntime::new(
        config,
        Arc::new(aemu_android::runner::SystemRunner::new()),
        Arc::new(aemu_compat::SystemSpawner::new()),
    )
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

/// Execute one parsed command.
pub fn execute(command: Command) -> aemu_core::Result<()> {
    match command {
        Command::Help | Command::Version => Ok(()),
        Command::Doctor { json } => doctor(json),
        Command::Instances { json } => instances(json),
        Command::Up(args) => up(args),
        Command::Down { name, force } => down(name, force),
        Command::Delete { name } => delete_instance(name),
        Command::Bench { json } => bench(json),
        Command::Serve { listen } => serve(&listen),
        Command::McpStdio => crate::mcp::serve_stdio(runtime(None)?),
    }
}

fn doctor(json_mode: bool) -> aemu_core::Result<()> {
    let rt = runtime(None)?;
    let health = block_on(rt.health())?;
    let caps = block_on(rt.backend_capabilities())?;
    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "health": health,
                "capabilities": caps,
            }))?
        );
        return Ok(());
    }
    println!("aemu {} · data dir {}", health.version, health.data_dir);
    println!(
        "host: kvm={} adb={} sdk-emulator={} software-rendering={}",
        yes_no(health.kvm_available),
        yes_no(health.adb_available),
        yes_no(health.sdk_emulator_available),
        yes_no(health.software_rendering)
    );
    for cap in caps {
        println!(
            "\nbackend {}: {}",
            cap.backend.as_str(),
            if cap.available {
                "available"
            } else {
                "unavailable"
            }
        );
        println!(
            "  software_gpu={} snapshots={} adb_shell={} full_android_ui={} multi_instance={}",
            yes_no(cap.software_gpu),
            yes_no(cap.snapshots),
            yes_no(cap.adb_shell),
            yes_no(cap.full_android_ui),
            yes_no(cap.multi_instance)
        );
        println!("  {}", cap.notes);
    }
    Ok(())
}

fn instances(json_mode: bool) -> aemu_core::Result<()> {
    let rt = runtime(None)?;
    let list = block_on(rt.list_instances())?;
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if list.is_empty() {
        println!("no instances (create one with `aemu up <name>` or the create_instance MCP tool)");
        return Ok(());
    }
    println!(
        "{:<20} {:<12} {:<10} {:<6} {:<8} {:<8} ERROR",
        "ID", "BACKEND", "STATE", "BOOTED", "CONSOLE", "ADB"
    );
    for i in list {
        println!(
            "{:<20} {:<12} {:<10} {:<6} {:<8} {:<8} {}",
            i.id.0,
            i.backend.as_str(),
            format!("{:?}", i.state).to_lowercase(),
            yes_no(i.booted),
            i.console_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
            i.adb_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
            i.last_error.unwrap_or_default()
        );
    }
    Ok(())
}

fn up(args: UpArgs) -> aemu_core::Result<()> {
    let backend =
        BackendKind::from_str(&args.backend).map_err(aemu_core::AemuError::InvalidInput)?;
    let memory_mb = args.memory_mb.unwrap_or(match backend {
        BackendKind::AndroidAvd => 2048,
        BackendKind::Native => 512,
    });
    let cpus = args.cpus.unwrap_or(match backend {
        BackendKind::AndroidAvd => 4,
        BackendKind::Native => 1,
    });
    let mut spec = InstanceSpec {
        name: args.name.clone(),
        backend,
        memory_mb,
        cpus,
        ..InstanceSpec::default()
    };
    match backend {
        BackendKind::AndroidAvd => {
            spec.system_image = args
                .image
                .clone()
                .unwrap_or_else(|| "system-images;android-34;google_apis;x86_64".to_string());
        }
        BackendKind::Native => {
            let kernel = args.kernel.clone().ok_or_else(|| {
                aemu_core::AemuError::InvalidInput(
                    "native backend requires --kernel <bzImage>".to_string(),
                )
            })?;
            spec.kernel = Some(kernel);
            spec.initrd = args.initrd.clone();
        }
    }
    let rt = runtime(args.data_dir.clone())?;
    if let Some(ms) = args.wait_ms {
        drop(rt);
        let mut config = RuntimeConfig::new(args.data_dir.clone().unwrap_or_else(default_data_dir));
        if let Some(avd_home) = args.avd_home.clone() {
            config = config.with_avd_home(avd_home);
        } else if let Some(avd_home) =
            std::env::var_os("ANDROID_AVD_HOME").filter(|v| !v.is_empty())
        {
            config = config.with_avd_home(std::path::PathBuf::from(avd_home));
        }
        config.boot_timeout_ms = ms;
        config.native_boot_wait_ms = ms;
        let rt = AemuRuntime::new(
            config,
            Arc::new(aemu_android::runner::SystemRunner::new()),
            Arc::new(aemu_compat::SystemSpawner::new()),
        )?;
        return up_with_runtime(rt, spec, args.quick_boot);
    }
    up_with_runtime(rt, spec, args.quick_boot)
}

fn up_with_runtime(rt: AemuRuntime, spec: InstanceSpec, quick_boot: bool) -> aemu_core::Result<()> {
    let id = InstanceId::new(spec.name.clone());
    let list = block_on(rt.list_instances())?;
    let exists = list.iter().any(|i| i.id == id);
    if !exists {
        let created = block_on(rt.create_instance(spec))?;
        println!("created {} ({})", created.id, created.backend);
    }
    let started = block_on(rt.start_instance(&id, quick_boot))?;
    println!("{}", serde_json::to_string_pretty(&started)?);
    if let Some(tail) = &started.console_tail {
        if !tail.is_empty() {
            println!("--- console tail ---\n{tail}");
        }
    }
    Ok(())
}

fn down(name: String, force: bool) -> aemu_core::Result<()> {
    let rt = runtime(None)?;
    let id = InstanceId::new(name);
    let stopped = block_on(rt.stop_instance(&id, force))?;
    println!("{}", serde_json::to_string_pretty(&stopped)?);
    Ok(())
}

fn delete_instance(name: String) -> aemu_core::Result<()> {
    let rt = runtime(None)?;
    let id = InstanceId::new(name);
    block_on(rt.delete_instance(&id))?;
    println!("deleted {id}");
    Ok(())
}

fn bench(json_mode: bool) -> aemu_core::Result<()> {
    let results = run_benchmarks()?;
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        println!("AEMU local benchmarks (synthetic, CPU-only)");
        for item in results.as_array().into_iter().flatten() {
            println!(
                "  {:<28} {:>8.2} {}  ({})",
                item["name"].as_str().unwrap_or("?"),
                item["value"].as_f64().unwrap_or(0.0),
                item["unit"].as_str().unwrap_or(""),
                item["notes"].as_str().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn run_benchmarks() -> aemu_core::Result<Value> {
    let mut items = Vec::new();
    // Framebuffer fill at 1080x2400 RGBA8888.
    let (w, h) = (1080u32, 2400u32);
    let mut fb = aemu_graphics::Framebuffer::new(w, h)
        .map_err(|e| aemu_core::AemuError::Backend(e.to_string()))?;
    let start = Instant::now();
    for i in 0..10 {
        fb.fill(aemu_graphics::Color::rgba(i as u8, 80, 160, 255));
    }
    let elapsed = start.elapsed().as_secs_f64().max(1e-9);
    items.push(json!({
        "name": "framebuffer.fill",
        "value": 10.0 / elapsed,
        "unit": "fills/s",
        "notes": format!("{w}x{h} RGBA8888")
    }));

    // PNG encode.
    let start = Instant::now();
    let png = fb
        .encode_png()
        .map_err(|e| aemu_core::AemuError::Backend(e.to_string()))?;
    let encode_s = start.elapsed().as_secs_f64().max(1e-9);
    items.push(json!({
        "name": "png.encode",
        "value": encode_s * 1000.0,
        "unit": "ms",
        "notes": format!("{w}x{h}, {} bytes", png.data.len())
    }));

    // PNG decode.
    let start = Instant::now();
    let decoded = aemu_graphics::decode_png(&png.data)
        .map_err(|e| aemu_core::AemuError::Backend(e.to_string()))?;
    let decode_s = start.elapsed().as_secs_f64().max(1e-9);
    items.push(json!({
        "name": "png.decode",
        "value": decode_s * 1000.0,
        "unit": "ms",
        "notes": format!("{}x{}", decoded.width(), decoded.height())
    }));

    // JPEG encode.
    let start = Instant::now();
    let jpeg = fb
        .encode_jpeg(80)
        .map_err(|e| aemu_core::AemuError::Backend(e.to_string()))?;
    let jpeg_s = start.elapsed().as_secs_f64().max(1e-9);
    items.push(json!({
        "name": "jpeg.encode",
        "value": jpeg_s * 1000.0,
        "unit": "ms",
        "notes": format!("{w}x{h} q80, {} bytes", jpeg.data.len())
    }));

    // Input planner throughput: 1000 swipe plans.
    let planner = GesturePlanner::new(DisplayBounds::new(w, h));
    let request = SwipeRequest {
        from_x: 10.0,
        from_y: 10.0,
        to_x: (w - 10) as f32,
        to_y: (h - 10) as f32,
        duration_ms: 300,
        waypoints: Vec::new(),
    };
    let start = Instant::now();
    let mut samples = 0usize;
    for _ in 0..1000 {
        let plan = planner
            .plan_swipe(&request)
            .map_err(|e| aemu_core::AemuError::Backend(e.to_string()))?;
        samples += plan.samples.len();
    }
    let plan_s = start.elapsed().as_secs_f64().max(1e-9);
    items.push(json!({
        "name": "input.plan_swipe",
        "value": 1000.0 / plan_s,
        "unit": "plans/s",
        "notes": format!("{samples} samples total")
    }));

    // Gesture command building throughput.
    let start = Instant::now();
    let mut bytes = 0usize;
    for _ in 0..10_000 {
        let argv = aemu_android::tap_argv(&aemu_core::device::TapRequest {
            x: 540.0,
            y: 1200.0,
            duration_ms: None,
        })
        .map_err(|e| aemu_core::AemuError::Backend(e.to_string()))?;
        bytes += argv.len();
    }
    let tap_s = start.elapsed().as_secs_f64().max(1e-9);
    items.push(json!({
        "name": "input.tap_argv",
        "value": 10_000.0 / tap_s,
        "unit": "calls/s",
        "notes": format!("{bytes} argv tokens")
    }));

    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "display": format!("{w}x{h}"),
        "results": items,
    }))
    .map(|value| {
        // Bench output shape expected by `bench()`: array at top level of
        // `results`; unwrap for printing convenience.
        value.get("results").cloned().unwrap_or(Value::Null)
    })
}

fn serve(listen: &str) -> aemu_core::Result<()> {
    let rt = runtime(None)?;
    let listener = http::bind(listen)
        .map_err(|err| aemu_core::AemuError::Unavailable(format!("cannot bind {listen}: {err}")))?;
    let local = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| listen.to_string());
    println!("AEMU dashboard: http://{local}/  (API: /health, /api/state, /api/instances)");
    if let Ok(token) = std::env::var("AEMU_MCP_TOKEN") {
        if !token.is_empty() {
            println!("MCP HTTP requires bearer token AEMU_MCP_TOKEN");
        }
    }
    let rt = Arc::new(rt);
    http::serve(listener, rt);
    Ok(())
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmarks_run_and_emit_numbers() {
        let results = run_benchmarks().unwrap();
        let items = results.as_array().unwrap();
        assert_eq!(items.len(), 6);
        for item in items {
            assert!(item["value"].as_f64().unwrap() > 0.0);
            assert!(item["name"].is_string());
        }
    }
}
