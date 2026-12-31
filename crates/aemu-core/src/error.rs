use std::fmt;

/// Unified error type crossing every AEMU crate and the MCP boundary.
///
/// Each variant maps to a stable machine-readable code so agents can branch on
/// failures without parsing prose.
#[derive(Debug, thiserror::Error)]
pub enum AemuError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("operation not supported by this backend: {0}")]
    Unsupported(String),
    #[error("backend error: {0}")]
    Backend(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

impl AemuError {
    /// Stable error code used in MCP tool error payloads.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::InvalidInput(_) => "invalid_input",
            Self::Conflict(_) => "conflict",
            Self::Unavailable(_) => "unavailable",
            Self::Timeout(_) => "timeout",
            Self::Unsupported(_) => "unsupported",
            Self::Backend(_) => "backend_error",
            Self::Io(_) => "io_error",
            Self::Serialization(_) => "serialization_error",
        }
    }

    /// Whether retrying the identical call may succeed without changing input.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_) | Self::Unavailable(_) | Self::Io(_) | Self::Backend(_)
        )
    }
}

impl From<uuid::Error> for AemuError {
    fn from(value: uuid::Error) -> Self {
        Self::InvalidInput(value.to_string())
    }
}

impl From<chrono::ParseError> for AemuError {
    fn from(value: chrono::ParseError) -> Self {
        Self::InvalidInput(value.to_string())
    }
}

/// Structured JSON form of [`AemuError`] for wire protocols.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl From<&AemuError> for ErrorPayload {
    fn from(value: &AemuError) -> Self {
        Self {
            code: value.code().to_string(),
            message: value.to_string(),
            retryable: value.retryable(),
        }
    }
}

impl fmt::Display for ErrorPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

pub type Result<T> = std::result::Result<T, AemuError>;
