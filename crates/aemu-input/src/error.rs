use aemu_core::AemuError;

/// Error returned while planning or validating input.
///
/// Every variant describes invalid caller input; none of them should be
/// retried unchanged. All variants convert into [`AemuError::InvalidInput`] so
/// higher layers can propagate them with `?`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// The display bounds are unusable (for example zero width or height).
    #[error("invalid display bounds: {0}")]
    InvalidBounds(String),

    /// A coordinate is NaN, infinite, or lies outside the display.
    #[error("invalid coordinate: {0}")]
    InvalidCoordinate(String),

    /// A duration that must be positive was zero, or otherwise invalid.
    #[error("invalid duration: {0}")]
    InvalidDuration(String),

    /// A touch stroke or multi-touch request has no usable path.
    #[error("invalid stroke: {0}")]
    InvalidStroke(String),

    /// Two strokes in one multi-touch request use the same pointer id.
    #[error("duplicate pointer id: {0}")]
    DuplicatePointerId(u32),

    /// A plan cannot fit into the configured sample cap.
    #[error("too many samples: plan requires at least {required} samples, limit is {limit}")]
    TooManySamples { required: usize, limit: usize },

    /// A key name or keycode could not be mapped to an Android keyevent name.
    #[error(
        "unknown key '{0}'; expected a known alias (e.g. home, back, enter, volume_up, dpad_up), a KEYCODE_* name, or a single ASCII letter or digit"
    )]
    UnknownKey(String),

    /// Text contains a NUL or a disallowed control character.
    #[error("invalid text: {0}")]
    InvalidText(String),
}

impl From<InputError> for AemuError {
    fn from(value: InputError) -> Self {
        Self::InvalidInput(value.to_string())
    }
}

/// Convenience result alias for this crate.
pub type InputResult<T> = std::result::Result<T, InputError>;
