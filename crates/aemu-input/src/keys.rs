//! Mapping from agent-friendly key names to Android keyevent names.
//!
//! [`map_key`] accepts:
//!
//! * Common aliases such as `home`, `back`, `enter`, `tab`, `delete`,
//!   `volume_up`, `volume_down`, `power`, `recent`, and `dpad_*` (see the
//!   alias table in the source for the full list).
//! * Explicit Android keyevent names beginning with `KEYCODE_` (for example
//!   `KEYCODE_ENTER` or `KEYCODE_A`). Case is normalized to uppercase and the
//!   suffix is checked to be non-empty ASCII alphanumerics/underscores, but the
//!   name is otherwise passed through; whether it exists on the device is a
//!   backend concern.
//! * Single printable ASCII characters: letters `a`-`z` / `A`-`Z` map to
//!   `KEYCODE_A`..`KEYCODE_Z`, digits `0`-`9` to `KEYCODE_0`..`KEYCODE_9`,
//!   space to `KEYCODE_SPACE`, and the unshifted punctuation keys listed in
//!   [`char_key_name`] (for example `-` -> `KEYCODE_MINUS`, `/` ->
//!   `KEYCODE_SLASH`).
//!
//! Anything else is rejected with [`InputError::UnknownKey`] rather than
//! guessed. Note that `delete` maps to `KEYCODE_DEL` (backspace); use
//! `forward_del` for forward delete.

use crate::error::{InputError, InputResult};

/// Common lowercase aliases mapped to their Android keyevent names.
const KEY_ALIASES: &[(&str, &str)] = &[
    ("home", "KEYCODE_HOME"),
    ("back", "KEYCODE_BACK"),
    ("enter", "KEYCODE_ENTER"),
    ("tab", "KEYCODE_TAB"),
    ("delete", "KEYCODE_DEL"),
    ("backspace", "KEYCODE_DEL"),
    ("forward_del", "KEYCODE_FORWARD_DEL"),
    ("volume_up", "KEYCODE_VOLUME_UP"),
    ("volume_down", "KEYCODE_VOLUME_DOWN"),
    ("mute", "KEYCODE_MUTE"),
    ("power", "KEYCODE_POWER"),
    ("recent", "KEYCODE_APP_SWITCH"),
    ("app_switch", "KEYCODE_APP_SWITCH"),
    ("dpad_up", "KEYCODE_DPAD_UP"),
    ("dpad_down", "KEYCODE_DPAD_DOWN"),
    ("dpad_left", "KEYCODE_DPAD_LEFT"),
    ("dpad_right", "KEYCODE_DPAD_RIGHT"),
    ("dpad_center", "KEYCODE_DPAD_CENTER"),
    ("dpad_ok", "KEYCODE_DPAD_CENTER"),
    ("escape", "KEYCODE_ESCAPE"),
    ("esc", "KEYCODE_ESCAPE"),
    ("menu", "KEYCODE_MENU"),
    ("search", "KEYCODE_SEARCH"),
    ("space", "KEYCODE_SPACE"),
    ("camera", "KEYCODE_CAMERA"),
    ("page_up", "KEYCODE_PAGE_UP"),
    ("page_down", "KEYCODE_PAGE_DOWN"),
    ("move_home", "KEYCODE_MOVE_HOME"),
    ("move_end", "KEYCODE_MOVE_END"),
    ("insert", "KEYCODE_INSERT"),
    ("media_play_pause", "KEYCODE_MEDIA_PLAY_PAUSE"),
    ("media_play", "KEYCODE_MEDIA_PLAY"),
    ("media_pause", "KEYCODE_MEDIA_PAUSE"),
    ("media_next", "KEYCODE_MEDIA_NEXT"),
    ("media_previous", "KEYCODE_MEDIA_PREVIOUS"),
    ("brightness_up", "KEYCODE_BRIGHTNESS_UP"),
    ("brightness_down", "KEYCODE_BRIGHTNESS_DOWN"),
    ("sleep", "KEYCODE_SLEEP"),
    ("wakeup", "KEYCODE_WAKEUP"),
    ("notification", "KEYCODE_NOTIFICATION"),
    ("settings", "KEYCODE_SETTINGS"),
];

/// Map a key name, keycode, or single printable ASCII character to an Android
/// keyevent name (e.g. `"home"` -> `"KEYCODE_HOME"`).
///
/// Input is trimmed; aliases are matched case-insensitively. Returns
/// [`InputError::UnknownKey`] for anything unrecognized, including multi-byte
/// characters, multi-character words that are not aliases or `KEYCODE_*`, and
/// shifted punctuation that has no standalone Android keycode.
pub fn map_key(key: &str) -> InputResult<String> {
    // A bare space is the space key, not padding to trim away.
    if key == " " {
        return Ok("KEYCODE_SPACE".to_string());
    }
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(InputError::UnknownKey(key.to_string()));
    }

    if let Some(name) = single_char_key(trimmed) {
        return Ok(name.to_string());
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some((_, name)) = KEY_ALIASES.iter().find(|(alias, _)| *alias == lower) {
        return Ok((*name).to_string());
    }

    // Compare raw bytes so arbitrary multi-byte UTF-8 can never slice inside a
    // character; if the prefix matches, byte 8 is guaranteed to be a boundary.
    const PREFIX: &[u8] = b"KEYCODE_";
    if trimmed.len() >= PREFIX.len()
        && trimmed.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
    {
        let suffix = &trimmed[PREFIX.len()..];
        if !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            let mut name = String::with_capacity(trimmed.len());
            name.push_str("KEYCODE_");
            name.push_str(&suffix.to_ascii_uppercase());
            return Ok(name);
        }
        return Err(InputError::UnknownKey(key.to_string()));
    }

    Err(InputError::UnknownKey(key.to_string()))
}

/// Return the Android keyevent name for a single printable ASCII character, if
/// it maps directly to an unshifted key. Letters are case-insensitive; shifted
/// symbols (`!`, `?`, `:`, ...) return `None`.
fn single_char_key(input: &str) -> Option<&'static str> {
    let mut chars = input.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    char_key_name(c)
}

/// Maps one ASCII character to its Android keyevent name.
fn char_key_name(c: char) -> Option<&'static str> {
    let name = match c {
        'a'..='z' => LETTER_KEYS[(c as u8 - b'a') as usize],
        'A'..='Z' => LETTER_KEYS[(c as u8 - b'A') as usize],
        '0'..='9' => DIGIT_KEYS[(c as u8 - b'0') as usize],
        ' ' => "KEYCODE_SPACE",
        '-' => "KEYCODE_MINUS",
        '=' => "KEYCODE_EQUALS",
        '[' => "KEYCODE_LEFT_BRACKET",
        ']' => "KEYCODE_RIGHT_BRACKET",
        '\\' => "KEYCODE_BACKSLASH",
        ';' => "KEYCODE_SEMICOLON",
        '\'' => "KEYCODE_APOSTROPHE",
        '/' => "KEYCODE_SLASH",
        '`' => "KEYCODE_GRAVE",
        ',' => "KEYCODE_COMMA",
        '.' => "KEYCODE_PERIOD",
        '@' => "KEYCODE_AT",
        '+' => "KEYCODE_PLUS",
        '*' => "KEYCODE_STAR",
        '#' => "KEYCODE_POUND",
        _ => return None,
    };
    Some(name)
}

const LETTER_KEYS: [&str; 26] = [
    "KEYCODE_A",
    "KEYCODE_B",
    "KEYCODE_C",
    "KEYCODE_D",
    "KEYCODE_E",
    "KEYCODE_F",
    "KEYCODE_G",
    "KEYCODE_H",
    "KEYCODE_I",
    "KEYCODE_J",
    "KEYCODE_K",
    "KEYCODE_L",
    "KEYCODE_M",
    "KEYCODE_N",
    "KEYCODE_O",
    "KEYCODE_P",
    "KEYCODE_Q",
    "KEYCODE_R",
    "KEYCODE_S",
    "KEYCODE_T",
    "KEYCODE_U",
    "KEYCODE_V",
    "KEYCODE_W",
    "KEYCODE_X",
    "KEYCODE_Y",
    "KEYCODE_Z",
];

const DIGIT_KEYS: [&str; 10] = [
    "KEYCODE_0",
    "KEYCODE_1",
    "KEYCODE_2",
    "KEYCODE_3",
    "KEYCODE_4",
    "KEYCODE_5",
    "KEYCODE_6",
    "KEYCODE_7",
    "KEYCODE_8",
    "KEYCODE_9",
];
