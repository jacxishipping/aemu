//! Android device-control primitives for AEMU: argument-safe ADB client,
//! emulator console client, UI hierarchy XML parser, logcat/crash parsers and
//! input gesture command builders.
//!
//! Every external command is expressed as an argv vector passed through a
//! [`runner::CommandRunner`]; the default [`runner::SystemRunner`] spawns real
//! processes and kills them at the timeout. Tests use fake runners/transports
//! so no device or SDK is needed.

pub mod adb;
pub mod console;
pub mod gestures;
pub mod logs;
pub mod runner;
pub mod ui;

pub use adb::{AdbClient, InstallSource};
pub use console::{
    ConsoleTransport, EmulatorConsoleClient, TcpConsoleTransport, default_auth_token_path,
    read_auth_token,
};
pub use gestures::{
    key_event_argv, long_press_argv, multi_touch_argv, normalize_keycode, shell_quote, tap_argv,
    type_text_argv,
};
pub use runner::{CommandOutput, CommandRunner, CommandSpec, SharedRunner, SystemRunner};
