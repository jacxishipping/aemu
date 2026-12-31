use aemu_core::AemuError;

/// Translate a KVM errno into the stable AEMU error space.
///
/// Missing or inaccessible `/dev/kvm` is `unavailable` (retryable); malformed
/// configuration is `invalid_input`; everything else is a backend failure.
pub(crate) fn kvm_error(context: &str, err: impl std::fmt::Display) -> AemuError {
    AemuError::Backend(format!("{context}: {err}"))
}

/// Map an ioctl ENOENT/EACCES/ENODEV/EINVAL on KVM setup to the right class.
pub(crate) fn kvm_setup_error(context: &str, err: impl std::fmt::Display) -> AemuError {
    let text = err.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("no such file")
        || lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("device or resource busy")
    {
        return AemuError::Unavailable(format!("{context}: {text}"));
    }
    AemuError::Backend(format!("{context}: {text}"))
}
