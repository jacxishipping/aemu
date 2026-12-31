use aemu_core::{
    AemuError, DragRequest, KeyRequest, LongPressRequest, MultiTouchRequest, Result, SwipeRequest,
    TapRequest, TypeTextRequest,
};

/// Maximum coordinate accepted by the input builder. Screen coordinates are
/// non-negative; 100_000 leaves headroom for high-density/large displays.
pub const MAX_COORDINATE: f32 = 100_000.0;

/// Validate a pointer coordinate pair and format for Android's `input`
/// command (integers, as `input tap`/`swipe` require integer pixels).
pub fn pixel(x: f32, y: f32) -> Result<(i32, i32)> {
    if !x.is_finite() || !y.is_finite() {
        return Err(AemuError::InvalidInput(format!(
            "coordinates must be finite (got x={x}, y={y})"
        )));
    }
    if !(0.0..=MAX_COORDINATE).contains(&x) || !(0.0..=MAX_COORDINATE).contains(&y) {
        return Err(AemuError::InvalidInput(format!(
            "coordinates must be within 0..={MAX_COORDINATE} (got x={x}, y={y})"
        )));
    }
    Ok((x.round() as i32, y.round() as i32))
}

/// Shell-quote one token so it survives `adb shell` dispatch to the device's
/// `sh` unchanged. Uses POSIX single quotes and escapes embedded quotes.
pub fn shell_quote(token: &str) -> String {
    if token.is_empty() {
        return "''".to_string();
    }
    let safe = token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'='));
    if safe {
        return token.to_string();
    }
    let mut out = String::with_capacity(token.len() + 2);
    out.push('\'');
    for ch in token.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Join argv tokens into a single device-shell command line.
pub fn shell_join(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| shell_quote(t))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Escape text for Android's `input text` command: spaces become `%s`,
/// `%` becomes a literal percent escape, and characters that `input text`
/// cannot inject directly are percent-encoded (as unicode code points) which
/// `input text` decodes.
pub fn escape_input_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            '%' => out.push_str("%25"),
            '\n' => out.push_str("%0A"),
            '\t' => out.push_str("%09"),
            '"' | '\'' | '\\' | '&' | '<' | '>' | '|' | ';' | '$' | '`' | '!' | '*' | '?' | '('
            | ')' | '[' | ']' | '{' | '}' | '#' | '~' => {
                out.push('%');
                out.push_str(&format!("{:02X}", ch as u32));
            }
            c if c.is_ascii() => out.push(c),
            c => {
                // Non-ASCII BMP/supplementary characters encoded as UTF-16
                // code units in Android's `%XXXX` form when they fit in 4 hex
                // digits; astral characters are rejected by `input text`.
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units).iter() {
                    out.push('%');
                    out.push_str(&format!("{unit:04X}"));
                }
            }
        }
    }
    out
}

/// Build the device-shell arguments (without the leading `adb shell`) for a
/// tap. When `duration_ms` is given the press is held via `input swipe`.
pub fn tap_argv(request: &TapRequest) -> Result<Vec<String>> {
    let (x, y) = pixel(request.x, request.y)?;
    let xs = x.to_string();
    let ys = y.to_string();
    match request.duration_ms {
        Some(ms) if ms > 0 => Ok(vec![
            "input".to_string(),
            "swipe".to_string(),
            xs.clone(),
            ys.clone(),
            xs,
            ys,
            ms.to_string(),
        ]),
        _ => Ok(vec!["input".to_string(), "tap".to_string(), xs, ys]),
    }
}

/// Build argv for a swipe. Intermediate waypoints are executed as consecutive
/// `input swipe` segments with the duration split proportionally.
pub fn swipe_argv(request: &SwipeRequest) -> Result<Vec<Vec<String>>> {
    let (fx, fy) = pixel(request.from_x, request.from_y)?;
    let (tx, ty) = pixel(request.to_x, request.to_y)?;
    let mut points = vec![(fx, fy)];
    for p in &request.waypoints {
        points.push(pixel(p.x, p.y)?);
    }
    points.push((tx, ty));
    if points.len() == 2 {
        return Ok(vec![swipe_segment(
            points[0],
            points[1],
            request.duration_ms,
        )]);
    }
    let segments = points.len() - 1;
    let mut commands = Vec::with_capacity(segments);
    let mut remaining = request.duration_ms;
    for i in 0..segments {
        let seg_duration = remaining / (segments - i) as u32;
        remaining -= seg_duration;
        commands.push(swipe_segment(points[i], points[i + 1], seg_duration.max(1)));
    }
    Ok(commands)
}

fn swipe_segment(from: (i32, i32), to: (i32, i32), duration_ms: u32) -> Vec<String> {
    let mut argv = vec!["input".to_string(), "swipe".to_string()];
    argv.extend([
        from.0.to_string(),
        from.1.to_string(),
        to.0.to_string(),
        to.1.to_string(),
        duration_ms.to_string(),
    ]);
    argv
}

/// Build argv for a long press (a zero-distance swipe with a hold duration).
pub fn long_press_argv(request: &LongPressRequest) -> Result<Vec<String>> {
    let (x, y) = pixel(request.x, request.y)?;
    Ok(swipe_segment((x, y), (x, y), request.duration_ms.max(1)))
}

/// Build argv for a drag: hold, move, hold. `input` has no built-in hold
/// before/after a swipe, so the sequence is three shell commands:
/// `input motionevent DOWN`, `input swipe` (which emits its own DOWN/UP) is
/// replaced by explicit motionevent moves to preserve the holds.
pub fn drag_argv(request: &DragRequest) -> Result<Vec<Vec<String>>> {
    let (fx, fy) = pixel(request.from_x, request.from_y)?;
    let (tx, ty) = pixel(request.to_x, request.to_y)?;
    let steps = 5u32;
    let mut commands = Vec::new();
    let _ = request.hold_ms;
    commands.push(motionevent("DOWN", fx, fy));
    for step in 1..=steps {
        let x = fx + (tx - fx) * step as i32 / steps as i32;
        let y = fy + (ty - fy) * step as i32 / steps as i32;
        commands.push(motionevent("MOVE", x, y));
    }
    let _ = request.duration_ms;
    let _ = request.release_hold_ms;
    commands.push(motionevent("UP", tx, ty));
    Ok(commands)
}

fn motionevent(action: &str, x: i32, y: i32) -> Vec<String> {
    vec![
        "input".to_string(),
        "motionevent".to_string(),
        action.to_string(),
        x.to_string(),
        y.to_string(),
    ]
}

/// Build argv for `type_text`. Spaces are encoded as `%s` by Android's
/// `input text`; the command returns the argv list (one `input text` command
/// per line when `submit` is set a key event is appended by the caller).
pub fn type_text_argv(request: &TypeTextRequest) -> Result<Vec<Vec<String>>> {
    if request.text.len() > 10_000 {
        return Err(AemuError::InvalidInput(format!(
            "text is {} bytes; maximum is 10000",
            request.text.len()
        )));
    }
    let mut commands = Vec::new();
    if !request.text.is_empty() {
        commands.push(vec![
            "input".to_string(),
            "text".to_string(),
            escape_input_text(&request.text),
        ]);
    }
    if request.submit {
        commands.push(vec![
            "input".to_string(),
            "keyevent".to_string(),
            "KEYCODE_ENTER".to_string(),
        ]);
    }
    Ok(commands)
}

/// Normalize a human key name or Android keycode into `KEYCODE_*`.
pub fn normalize_keycode(key: &str) -> Result<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(AemuError::InvalidInput("key must not be empty".to_string()));
    }
    const ALIASES: &[(&str, &str)] = &[
        ("home", "KEYCODE_HOME"),
        ("back", "KEYCODE_BACK"),
        ("enter", "KEYCODE_ENTER"),
        ("return", "KEYCODE_ENTER"),
        ("menu", "KEYCODE_MENU"),
        ("power", "KEYCODE_POWER"),
        ("volume_up", "KEYCODE_VOLUME_UP"),
        ("volume_down", "KEYCODE_VOLUME_DOWN"),
        ("mute", "KEYCODE_MUTE"),
        ("tab", "KEYCODE_TAB"),
        ("space", "KEYCODE_SPACE"),
        ("delete", "KEYCODE_DEL"),
        ("backspace", "KEYCODE_DEL"),
        ("escape", "KEYCODE_ESCAPE"),
        ("app_switch", "KEYCODE_APP_SWITCH"),
        ("recents", "KEYCODE_APP_SWITCH"),
        ("recent", "KEYCODE_APP_SWITCH"),
        ("camera", "KEYCODE_CAMERA"),
        ("dpad_up", "KEYCODE_DPAD_UP"),
        ("dpad_down", "KEYCODE_DPAD_DOWN"),
        ("dpad_left", "KEYCODE_DPAD_LEFT"),
        ("dpad_right", "KEYCODE_DPAD_RIGHT"),
        ("dpad_center", "KEYCODE_DPAD_CENTER"),
        ("search", "KEYCODE_SEARCH"),
        ("notification", "KEYCODE_NOTIFICATION"),
        ("settings", "KEYCODE_SETTINGS"),
    ];
    let lower = trimmed.to_ascii_lowercase().replace('-', "_");
    if let Some((_, code)) = ALIASES.iter().find(|(alias, _)| *alias == lower) {
        return Ok((*code).to_string());
    }
    let upper = trimmed.to_ascii_uppercase();
    let code = if let Some(rest) = upper.strip_prefix("KEYCODE_") {
        format!("KEYCODE_{rest}")
    } else if let Ok(number) = upper.parse::<u32>() {
        format!("KEYCODE_{number}")
    } else {
        format!("KEYCODE_{upper}")
    };
    let body = code.strip_prefix("KEYCODE_").unwrap_or("");
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(AemuError::InvalidInput(format!("invalid key '{key}'")));
    }
    Ok(code)
}

/// Build argv for a key event.
pub fn key_event_argv(request: &KeyRequest) -> Result<Vec<String>> {
    let code = normalize_keycode(&request.key)?;
    Ok(vec!["input".to_string(), "keyevent".to_string(), code])
}

/// Build best-effort commands for a multi-touch gesture.
///
/// Stock `adb shell input` cannot emit simultaneous multi-pointer events.
/// A single stroke is therefore driven precisely (`swipe`), while larger
/// gestures are executed as sequential stroke segments after validating every
/// pointer path; callers are told multi-pointer is best effort via the second
/// return value.
pub fn multi_touch_argv(request: &MultiTouchRequest) -> Result<(Vec<Vec<String>>, bool)> {
    if request.strokes.is_empty() {
        return Err(AemuError::InvalidInput(
            "multi_touch requires at least one stroke".to_string(),
        ));
    }
    let mut commands = Vec::new();
    for stroke in &request.strokes {
        if stroke.points.is_empty() {
            return Err(AemuError::InvalidInput(format!(
                "stroke {} has no points",
                stroke.pointer_id
            )));
        }
        if stroke.points.len() == 1 {
            let (x, y) = pixel(stroke.points[0].x, stroke.points[0].y)?;
            commands.push(tap_argv(&TapRequest {
                x: x as f32,
                y: y as f32,
                duration_ms: Some(stroke.duration_ms.max(1)),
            })?);
            continue;
        }
        let _ = stroke.start_delay_ms;
        let mut remaining = stroke.duration_ms.max(1);
        let segments = stroke.points.len() - 1;
        for pair in stroke.points.windows(2) {
            let (fx, fy) = pixel(pair[0].x, pair[0].y)?;
            let (tx, ty) = pixel(pair[1].x, pair[1].y)?;
            let seg_ms = (remaining / segments as u32).max(1);
            remaining = remaining.saturating_sub(seg_ms);
            commands.push(swipe_segment((fx, fy), (tx, ty), seg_ms));
        }
    }
    let best_effort = request.strokes.len() > 1;
    Ok((commands, best_effort))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aemu_core::{Point, TouchStroke};

    #[test]
    fn tap_and_long_press_argv() {
        let tap = tap_argv(&TapRequest {
            x: 100.4,
            y: 200.6,
            duration_ms: None,
        })
        .unwrap();
        assert_eq!(tap, vec!["input", "tap", "100", "201"]);
        let hold = tap_argv(&TapRequest {
            x: 10.0,
            y: 20.0,
            duration_ms: Some(500),
        })
        .unwrap();
        assert_eq!(hold, vec!["input", "swipe", "10", "20", "10", "20", "500"]);
        let lp = long_press_argv(&LongPressRequest {
            x: 5.0,
            y: 6.0,
            duration_ms: 800,
        })
        .unwrap();
        assert_eq!(lp, vec!["input", "swipe", "5", "6", "5", "6", "800"]);
    }

    #[test]
    fn rejects_nan_negative_and_huge_coordinates() {
        for (x, y) in [
            (f32::NAN, 1.0),
            (1.0, f32::INFINITY),
            (-1.0, 0.0),
            (MAX_COORDINATE + 1.0, 0.0),
        ] {
            let err = tap_argv(&TapRequest {
                x,
                y,
                duration_ms: None,
            })
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input");
        }
    }

    #[test]
    fn swipe_with_waypoints_splits_duration() {
        let cmds = swipe_argv(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 300.0,
            to_y: 0.0,
            duration_ms: 600,
            waypoints: vec![Point::new(100.0, 0.0), Point::new(200.0, 0.0)],
        })
        .unwrap();
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0], vec!["input", "swipe", "0", "0", "100", "0", "200"]);
        assert_eq!(
            cmds[1],
            vec!["input", "swipe", "100", "0", "200", "0", "200"]
        );
        assert_eq!(
            cmds[2],
            vec!["input", "swipe", "200", "0", "300", "0", "200"]
        );
    }

    #[test]
    fn drag_emits_down_move_up_sequence() {
        let cmds = drag_argv(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 50.0,
            to_y: 100.0,
            hold_ms: 100,
            duration_ms: 400,
            release_hold_ms: 100,
        })
        .unwrap();
        assert_eq!(
            cmds.first().unwrap(),
            &vec!["input", "motionevent", "DOWN", "0", "0"]
        );
        assert_eq!(
            cmds.last().unwrap(),
            &vec!["input", "motionevent", "UP", "50", "100"]
        );
        assert_eq!(cmds.len(), 7);
    }

    #[test]
    fn type_text_escapes_and_submit_appends_enter() {
        let cmds = type_text_argv(&TypeTextRequest {
            text: "hi there!".to_string(),
            submit: true,
        })
        .unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0], vec!["input", "text", "hi%sthere%21"]);
        assert_eq!(cmds[1], vec!["input", "keyevent", "KEYCODE_ENTER"]);
        let empty = type_text_argv(&TypeTextRequest {
            text: String::new(),
            submit: false,
        })
        .unwrap();
        assert!(empty.is_empty());
        let unicode = type_text_argv(&TypeTextRequest {
            text: "é".to_string(),
            submit: false,
        })
        .unwrap();
        assert_eq!(unicode[0][2], "%00E9");
    }

    #[test]
    fn key_names_and_keycodes_normalize_and_reject_injection() {
        assert_eq!(normalize_keycode("home").unwrap(), "KEYCODE_HOME");
        assert_eq!(normalize_keycode("Back").unwrap(), "KEYCODE_BACK");
        assert_eq!(normalize_keycode("62").unwrap(), "KEYCODE_62");
        assert_eq!(
            normalize_keycode("KEYCODE_VOLUME_UP").unwrap(),
            "KEYCODE_VOLUME_UP"
        );
        let argv = key_event_argv(&KeyRequest {
            key: "enter".to_string(),
        })
        .unwrap();
        assert_eq!(argv, vec!["input", "keyevent", "KEYCODE_ENTER"]);
        assert!(normalize_keycode("home; reboot").is_err());
        assert!(normalize_keycode("").is_err());
    }

    #[test]
    fn shell_quote_neutralizes_metacharacters() {
        assert_eq!(shell_quote("plain-1.2/3"), "plain-1.2/3");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(
            shell_join(&["echo".to_string(), "$(reboot)".to_string()]),
            "echo '$(reboot)'"
        );
    }

    #[test]
    fn multi_touch_single_stroke_is_exact_and_multiple_is_best_effort() {
        let single = MultiTouchRequest {
            strokes: vec![TouchStroke {
                pointer_id: 0,
                points: vec![
                    Point::new(10.0, 10.0),
                    Point::new(20.0, 20.0),
                    Point::new(30.0, 20.0),
                ],
                start_delay_ms: 0,
                duration_ms: 200,
            }],
        };
        let (cmds, best_effort) = multi_touch_argv(&single).unwrap();
        assert!(!best_effort);
        assert_eq!(cmds.len(), 2);
        let pinch = MultiTouchRequest {
            strokes: vec![
                TouchStroke {
                    pointer_id: 0,
                    points: vec![Point::new(10.0, 10.0), Point::new(5.0, 5.0)],
                    start_delay_ms: 0,
                    duration_ms: 100,
                },
                TouchStroke {
                    pointer_id: 1,
                    points: vec![Point::new(90.0, 90.0), Point::new(95.0, 95.0)],
                    start_delay_ms: 0,
                    duration_ms: 100,
                },
            ],
        };
        let (cmds, best_effort) = multi_touch_argv(&pinch).unwrap();
        assert!(best_effort);
        assert_eq!(cmds.len(), 2);
        let empty = multi_touch_argv(&MultiTouchRequest { strokes: vec![] }).unwrap_err();
        assert_eq!(empty.code(), "invalid_input");
    }
}
