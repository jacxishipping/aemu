//! Deterministic, pure-Rust input planning for AEMU.
//!
//! Converts transport-agnostic gesture requests from [`aemu_core`] into
//! timestamped pointer samples and validates key/text input. It performs no
//! I/O, has no randomness, and never panics on invalid input.
//!
//! See [`GesturePlanner`] for the timing, sampling, coordinate-bound and
//! sample-cap rules, [`map_key`] for key mapping, and [`validate_text`] for text
//! validation.

pub mod error;
pub mod keys;
pub mod planner;
pub mod text;
pub mod types;

pub use error::{InputError, InputResult};
pub use keys::map_key;
pub use planner::{
    DEFAULT_MAX_SAMPLES, DEFAULT_SAMPLE_INTERVAL_MS, DEFAULT_TAP_DURATION_MS, GesturePlanner,
    validate_coordinate,
};
pub use text::validate_text;
pub use types::{DisplayBounds, GesturePlan, PointerAction, PointerSample};
