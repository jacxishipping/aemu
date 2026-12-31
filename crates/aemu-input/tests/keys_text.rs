use aemu_input::{InputError, map_key, validate_text};

#[test]
fn common_aliases_map_to_android_keyevents() {
    let cases = [
        ("home", "KEYCODE_HOME"),
        ("back", "KEYCODE_BACK"),
        ("enter", "KEYCODE_ENTER"),
        ("tab", "KEYCODE_TAB"),
        ("delete", "KEYCODE_DEL"),
        ("volume_up", "KEYCODE_VOLUME_UP"),
        ("volume_down", "KEYCODE_VOLUME_DOWN"),
        ("power", "KEYCODE_POWER"),
        ("recent", "KEYCODE_APP_SWITCH"),
        ("dpad_up", "KEYCODE_DPAD_UP"),
        ("dpad_down", "KEYCODE_DPAD_DOWN"),
        ("dpad_left", "KEYCODE_DPAD_LEFT"),
        ("dpad_right", "KEYCODE_DPAD_RIGHT"),
        ("dpad_center", "KEYCODE_DPAD_CENTER"),
        ("menu", "KEYCODE_MENU"),
        ("escape", "KEYCODE_ESCAPE"),
        ("forward_del", "KEYCODE_FORWARD_DEL"),
        ("page_up", "KEYCODE_PAGE_UP"),
        ("page_down", "KEYCODE_PAGE_DOWN"),
        ("move_home", "KEYCODE_MOVE_HOME"),
        ("move_end", "KEYCODE_MOVE_END"),
    ];
    for (input, expected) in cases {
        assert_eq!(map_key(input).unwrap(), expected, "input={input}");
    }
}

#[test]
fn aliases_are_trimmed_and_case_insensitive() {
    assert_eq!(map_key("  HOME  ").unwrap(), "KEYCODE_HOME");
    assert_eq!(map_key("Back").unwrap(), "KEYCODE_BACK");
    assert_eq!(map_key("\tVolume_Up\n").unwrap(), "KEYCODE_VOLUME_UP");
    assert_eq!(map_key("Dpad_Left").unwrap(), "KEYCODE_DPAD_LEFT");
}

#[test]
fn keycode_names_pass_through_normalized() {
    assert_eq!(map_key("KEYCODE_ENTER").unwrap(), "KEYCODE_ENTER");
    assert_eq!(map_key("KEYCODE_VOLUME_UP").unwrap(), "KEYCODE_VOLUME_UP");
    assert_eq!(map_key("keycode_home").unwrap(), "KEYCODE_HOME");
    assert_eq!(map_key("KeyCode_A").unwrap(), "KEYCODE_A");
    assert_eq!(map_key("KEYCODE_0").unwrap(), "KEYCODE_0");
    assert_eq!(
        map_key("KEYCODE_MEDIA_PLAY_PAUSE").unwrap(),
        "KEYCODE_MEDIA_PLAY_PAUSE"
    );
    assert_eq!(map_key("KEYCODE_APP_SWITCH").unwrap(), "KEYCODE_APP_SWITCH");
}

#[test]
fn single_characters_and_digits_map() {
    assert_eq!(map_key("a").unwrap(), "KEYCODE_A");
    assert_eq!(map_key("z").unwrap(), "KEYCODE_Z");
    assert_eq!(map_key("A").unwrap(), "KEYCODE_A");
    assert_eq!(map_key("Z").unwrap(), "KEYCODE_Z");
    assert_eq!(map_key("m").unwrap(), "KEYCODE_M");
    for digit in '0'..='9' {
        let input = digit.to_string();
        let expected = format!("KEYCODE_{digit}");
        assert_eq!(map_key(&input).unwrap(), expected);
    }
    assert_eq!(map_key(" ").unwrap(), "KEYCODE_SPACE");
    assert_eq!(map_key("-").unwrap(), "KEYCODE_MINUS");
    assert_eq!(map_key("=").unwrap(), "KEYCODE_EQUALS");
    assert_eq!(map_key("/").unwrap(), "KEYCODE_SLASH");
    assert_eq!(map_key(".").unwrap(), "KEYCODE_PERIOD");
    assert_eq!(map_key(",").unwrap(), "KEYCODE_COMMA");
    assert_eq!(map_key("@").unwrap(), "KEYCODE_AT");
    assert_eq!(map_key("+").unwrap(), "KEYCODE_PLUS");
    assert_eq!(map_key("*").unwrap(), "KEYCODE_STAR");
    assert_eq!(map_key("#").unwrap(), "KEYCODE_POUND");
    assert_eq!(map_key(";").unwrap(), "KEYCODE_SEMICOLON");
    assert_eq!(map_key("'").unwrap(), "KEYCODE_APOSTROPHE");
    assert_eq!(map_key("[").unwrap(), "KEYCODE_LEFT_BRACKET");
    assert_eq!(map_key("]").unwrap(), "KEYCODE_RIGHT_BRACKET");
    assert_eq!(map_key("\\").unwrap(), "KEYCODE_BACKSLASH");
    assert_eq!(map_key("`").unwrap(), "KEYCODE_GRAVE");
}

#[test]
fn unknown_keys_are_rejected_clearly() {
    let unknowns = [
        "",
        "   ",
        "not_a_key",
        "homee",
        "key",
        "KEYCODE_",
        "KEYCODE_BAD-NAME",
        "KEYCODE_HOME!",
        "KEYCODE_é",
        "KEYCODE",
        "ééééé",
        "KÉYCODE_HOME",
        "KEYCODÉ_HOME",
        "!",
        "?",
        "é",
        "ab",
        "🚀",
        "\u{0000}",
        "home\0",
        "ctrl_c",
        "hyper",
        "dpad",
        "volume",
        "volume_up_extra",
    ];
    for input in unknowns {
        let err = map_key(input).unwrap_err();
        match &err {
            InputError::UnknownKey(reported) => {
                assert_eq!(reported, input, "error should report the original key");
            }
            other => panic!("input={input:?} yielded unexpected error {other:?}"),
        }
        // The display message names the offending key and hints at valid forms.
        let message = err.to_string();
        assert!(message.contains("unknown key"), "message={message}");
        assert!(message.contains("KEYCODE_"), "message={message}");
    }
}

#[test]
fn key_error_converts_to_aemu_invalid_input() {
    let err: aemu_core::AemuError = InputError::UnknownKey("nope".to_string()).into();
    assert!(matches!(err, aemu_core::AemuError::InvalidInput(message) if message.contains("nope")));
}

#[test]
fn valid_text_is_accepted() {
    let valid = [
        "",
        "hello world",
        "Hello, World! 123",
        "line one\nline two",
        "tab\tseparated",
        "trailing newline\n",
        "café",
        "日本語のテキスト",
        "emoji 🚀👍",
        "shell chars $&|;<>*?\"'\\`(){}[]~",
        "Kabul — ۲۰۲۶",
    ];
    for text in valid {
        assert!(validate_text(text).is_ok(), "text={text:?}");
    }
}

#[test]
fn text_rejects_nul() {
    for text in ["\0", "a\0b", "\0leading", "trailing\0"] {
        let err = validate_text(text).unwrap_err();
        match &err {
            InputError::InvalidText(message) => {
                assert!(message.contains("NUL"), "message={message}");
            }
            other => panic!("text={text:?} yielded unexpected error {other:?}"),
        }
    }
}

#[test]
fn text_rejects_control_characters_except_newline_and_tab() {
    let controls = [
        '\u{0001}', // SOH
        '\u{0007}', // BEL
        '\u{0008}', // BS
        '\u{000B}', // vertical tab
        '\u{000C}', // form feed
        '\u{000D}', // carriage return
        '\u{001B}', // ESC
        '\u{001F}', // unit separator
        '\u{007F}', // DEL
        '\u{0080}', // C1
        '\u{0085}', // NEL
        '\u{009B}', // CSI
    ];
    for c in controls {
        let text = format!("before{c}after");
        let err = validate_text(&text).unwrap_err();
        match &err {
            InputError::InvalidText(message) => {
                assert!(
                    message.contains(&format!("U+{:04X}", c as u32)),
                    "message={message}"
                );
            }
            other => panic!("char U+{:04X} yielded unexpected error {other:?}", c as u32),
        }
    }
}

#[test]
fn text_error_reports_character_index() {
    let err = validate_text("abc\u{0007}def").unwrap_err();
    let message = err.to_string();
    assert!(message.contains("char index 3"), "message={message}");
    assert!(message.contains("U+0007"), "message={message}");
}

#[test]
fn text_error_converts_to_aemu_invalid_input() {
    let err: aemu_core::AemuError = InputError::InvalidText("bad".to_string()).into();
    assert!(matches!(err, aemu_core::AemuError::InvalidInput(message) if message.contains("bad")));
}
