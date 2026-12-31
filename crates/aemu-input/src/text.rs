//! Text validation for typing into an Android device.
//!
//! The validator accepts UTF-8 text and rejects:
//!
//! * NUL (`U+0000`).
//! * Every other control character as defined by [`char::is_control`]
//!   (`C0`, `DEL`, and `C1` including `\r`, `\u{0085}`, `\u{001B}`) **except**
//!   newline (`\n`) and tab (`\t`).
//!
//! Empty text is allowed (a no-op); callers that require content should check
//! for it themselves. Non-ASCII printable characters (emoji, accented letters,
//! CJK) are allowed here; how they are transmitted is backend-specific.
//!
//! # ADB escaping (handled elsewhere)
//!
//! This crate deliberately returns the raw, validated string. ADB-based
//! backends are responsible for transport escaping before invoking
//! `adb shell input text`: in particular spaces must be encoded as `%s`,
//! shell metacharacters (`&`, `|`, `;`, `(`, `)`, `<`, `>`, `*`, `?`, `$`,
//! quotes, backslash, ...) must be shell-quoted or escaped, and multiline text
//! or tabs are not reliably typeable through `input text` (backends typically
//! split on newlines, send `KEYCODE_ENTER`, or use another injection path).
//! Newline and tab are accepted by validation so that those backends can make
//! that choice; they are not passed through verbatim to `adb shell input text`.

use crate::error::{InputError, InputResult};

/// Validate text for typing, rejecting NUL and control characters other than
/// `\n` and `\t`.
pub fn validate_text(text: &str) -> InputResult<()> {
    for (index, c) in text.chars().enumerate() {
        if c == '\0' {
            return Err(InputError::InvalidText(format!(
                "NUL character at char index {index} is not allowed"
            )));
        }
        if c.is_control() && c != '\n' && c != '\t' {
            return Err(InputError::InvalidText(format!(
                "control character U+{:04X} at char index {index} is not allowed (only newline and tab are permitted)",
                c as u32
            )));
        }
    }
    Ok(())
}
