//! Shared, transport-agnostic types for the AEMU agent emulator.
//!
//! `aemu-core` has no dependency on KVM, ADB, the Android SDK, or MCP. Every
//! other crate speaks in these types, which keeps backend swaps and MCP tests
//! mechanical.

pub mod config;
pub mod control;
pub mod device;
pub mod error;
pub mod instance;

pub use config::*;
pub use control::*;
pub use device::*;
pub use error::{AemuError, ErrorPayload, Result};
pub use instance::*;

/// Version reported by the binary and MCP `initialize` response.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
