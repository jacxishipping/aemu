//! Android SDK emulator (AVD) compatibility backend for AEMU.
//!
//! `AvdBackend` generates AVD configuration, reserves emulator console/ADB
//! port pairs, launches the SDK `emulator` headless with SwiftShader
//! (`-gpu swiftshader_indirect`), waits for `sys.boot_completed=1` through
//! `aemu-android`'s ADB client, drives snapshots through `adb emu`, and stops
//! processes cleanly. All invocations are argv vectors; no host shell is used.

pub mod backend;
pub mod config;
pub mod ports;
pub mod process;
pub mod tools;

pub use backend::{
    AvdBackend, AvdRecord, AvdRecordStart, AvdStartOptions, SnapshotOp, validate_snapshot_name,
};
pub use config::{AvdConfig, SOFTWARE_GPU_MODE, parse_system_image, resolve_emulator_gpu_mode};
pub use ports::{FIRST_CONSOLE_PORT, LAST_CONSOLE_PORT, PortAllocator};
pub use process::{ProcessSpawner, SystemSpawner};
pub use tools::{SdkTools, default_avd_home};
