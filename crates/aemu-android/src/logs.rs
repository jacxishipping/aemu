use aemu_core::{FailureEvent, FailureKind, LogEntry, LogLevel, LogQuery, LogResult};
use regex::Regex;
use std::sync::OnceLock;

/// Parse `logcat -v threadtime` output into structured entries.
///
/// Lines that do not match the threadtime format (for example continuation
/// lines of a multi-line message, or the `--------- beginning of main`
/// separators) are attached to the previous entry when possible, otherwise
/// skipped.
pub fn parse_logcat_threadtime(text: &str) -> Vec<LogEntry> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^(\d\d-\d\d)\s+(\d\d:\d\d:\d\d\.\d+)\s+(\d+)\s+(\d+)\s+([VDIWEFA])\s+(.*?)\s*:\s?(.*)$",
        )
        .expect("threadtime regex is valid")
    });
    static YEAR: OnceLock<i32> = OnceLock::new();
    let year = *YEAR.get_or_init(|| {
        chrono::Utc::now()
            .format("%Y")
            .to_string()
            .parse()
            .unwrap_or(2025)
    });
    let mut entries: Vec<LogEntry> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.starts_with("--------- beginning of") || line.trim().is_empty() {
            continue;
        }
        if let Some(caps) = re.captures(line) {
            let date = &caps[1];
            let time = &caps[2];
            let pid = caps[3].parse::<u32>().ok();
            let tid = caps[4].parse::<u32>().ok();
            let level = match &caps[5] {
                "V" => LogLevel::Verbose,
                "D" => LogLevel::Debug,
                "I" => LogLevel::Info,
                "W" => LogLevel::Warn,
                "E" => LogLevel::Error,
                "F" | "A" => LogLevel::Fatal,
                _ => LogLevel::Debug,
            };
            let tag = caps[6].trim().to_string();
            let timestamp = format!("{year}-{date}T{time}");
            entries.push(LogEntry {
                timestamp: Some(timestamp),
                pid,
                tid,
                level,
                tag,
                message: caps[7].to_string(),
            });
        } else if let Some(last) = entries.last_mut() {
            last.message.push('\n');
            last.message.push_str(line);
        }
    }
    entries
}

fn level_rank(level: LogLevel) -> u8 {
    match level {
        LogLevel::Verbose => 0,
        LogLevel::Debug => 1,
        LogLevel::Info => 2,
        LogLevel::Warn => 3,
        LogLevel::Error => 4,
        LogLevel::Fatal => 5,
    }
}

/// Apply a [`LogQuery`] to parsed log entries.
///
/// `package` keeps entries whose message, tag, or tag prefix mentions the
/// package name (logcat lines rarely carry an explicit package column, and
/// apps commonly tag with their package or class name).
pub fn filter_logs(entries: Vec<LogEntry>, query: &LogQuery) -> LogResult {
    let min = query.min_level.map(level_rank).unwrap_or(0);
    let tags_lower: Vec<String> = query.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
    let mut filtered: Vec<LogEntry> = entries
        .into_iter()
        .filter(|e| level_rank(e.level) >= min)
        .filter(|e| {
            query
                .package
                .as_deref()
                .is_none_or(|pkg| e.message.contains(pkg) || e.tag.contains(pkg))
        })
        .filter(|e| {
            tags_lower.is_empty()
                || tags_lower
                    .iter()
                    .any(|t| e.tag.to_ascii_lowercase().contains(t))
        })
        .filter(|e| {
            query
                .since
                .as_deref()
                .is_none_or(|since| e.timestamp.as_deref().is_some_and(|ts| ts >= since))
        })
        .collect();
    let limit = query.lines as usize;
    let truncated = limit > 0 && filtered.len() > limit;
    if truncated {
        let drop = filtered.len() - limit;
        filtered.drain(..drop);
    }
    LogResult {
        entries: filtered,
        truncated,
    }
}

fn package_in(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"\b([a-zA-Z][a-zA-Z0-9_]*(?:\.[a-zA-Z0-9_]+){1,})\b").unwrap());
    re.captures(text).map(|c| c[1].to_string())
}

/// Extract crash, native-crash, ANR and system error events from logcat text.
///
/// Recognized markers include `FATAL EXCEPTION`, `Process: <pkg>` crash
/// headers, `ANR in <pkg>`, `Fatal signal N (SIG...)` / tombstone dumps from
/// debuggerd, and the EventLog `am_crash` / `am_anr` lines.
pub fn parse_failures(text: &str) -> Vec<FailureEvent> {
    let timestamp_re = Regex::new(r"^(\d\d-\d\d\s+\d\d:\d\d:\d\d\.\d+)").unwrap();
    let process_re = Regex::new(r"Process:\s*([A-Za-z0-9_.]+)").unwrap();
    let anr_re = Regex::new(r"ANR in\s+([A-Za-z0-9_.]+)").unwrap();
    let fatal_signal_re = Regex::new(r"Fatal signal \d+ \(([^)]+)\).*?pid (\d+)").unwrap();
    let am_crash_re =
        Regex::new(r"am_crash:\s*\[[^\]]*?,\s*(\d+),\s*([A-Za-z0-9_.]+),\s*([A-Za-z0-9_.]+)")
            .unwrap();
    let am_anr_re = Regex::new(r"am_anr\s*:?\s*\[[^\]]*?,\s*(\d+),\s*([A-Za-z0-9_.]+)").unwrap();

    let lines: Vec<&str> = text.lines().collect();
    let mut events = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let ts = timestamp_re.captures(line).map(|c| c[1].to_string());

        // JVM crash: "FATAL EXCEPTION: main" followed (within a few lines) by
        // "Process: <pkg>, PID: <n>" and then the exception line.
        if line.contains("FATAL EXCEPTION") {
            let mut package = None;
            let mut message = line.trim().to_string();
            let mut details = Vec::new();
            let mut j = i;
            let end = (i + 12).min(lines.len());
            while j < end {
                let l = lines[j];
                details.push(l.trim_end().to_string());
                if let Some(c) = process_re.captures(l) {
                    package = Some(c[1].to_string());
                } else if j > i
                    && package.is_some()
                    && message == line.trim()
                    && !l.trim_start().starts_with("Process:")
                    && !l.trim().is_empty()
                {
                    // First non-header line after Process: is the exception;
                    // strip the threadtime prefix and tag up to the message.
                    message = strip_logcat_prefix(l);
                }
                if j > i && l.contains("--- beginning of") {
                    break;
                }
                j += 1;
            }
            events.push(FailureEvent {
                kind: FailureKind::AppCrash,
                package,
                message,
                timestamp: ts,
                details: details.join("\n"),
            });
            i = j;
            continue;
        }

        if let Some(c) = anr_re.captures(line) {
            let mut details = vec![line.trim_end().to_string()];
            if i + 1 < lines.len() && lines[i + 1].contains("Reason:") {
                details.push(lines[i + 1].trim_end().to_string());
            }
            events.push(FailureEvent {
                kind: FailureKind::Anr,
                package: Some(c[1].to_string()),
                message: line.trim().to_string(),
                timestamp: ts,
                details: details.join("\n"),
            });
            i += 1;
            continue;
        }

        if let Some(c) = fatal_signal_re.captures(line) {
            // Scan the surrounding tombstone block for the process name line
            // ">>> pkg <<<".
            let mut package = None;
            let mut details = Vec::new();
            let start = i;
            let mut end = i + 1;
            while end < (i + 30).min(lines.len()) && lines[end].contains(" F DEBUG") {
                end += 1;
            }
            for l in &lines[start..end] {
                details.push(l.trim_end().to_string());
                if package.is_none() {
                    if let Some(p) = extract_tombstone_package(l) {
                        package = Some(p);
                    }
                }
            }
            events.push(FailureEvent {
                kind: FailureKind::NativeCrash,
                package,
                message: format!("Fatal signal {} (pid {})", &c[1], &c[2]),
                timestamp: ts,
                details: details.join("\n"),
            });
            i = end;
            continue;
        }

        if let Some(c) = am_crash_re.captures(line) {
            events.push(FailureEvent {
                kind: FailureKind::AppCrash,
                package: Some(c[2].to_string()),
                message: format!("am_crash pid {}: {}", &c[1], &c[3]),
                timestamp: ts,
                details: line.trim_end().to_string(),
            });
            i += 1;
            continue;
        }
        if let Some(c) = am_anr_re.captures(line) {
            events.push(FailureEvent {
                kind: FailureKind::Anr,
                package: Some(c[2].to_string()),
                message: line.trim().to_string(),
                timestamp: ts,
                details: line.trim_end().to_string(),
            });
            i += 1;
            continue;
        }

        // Watchdog / system_server crash markers.
        if line.contains("WATCHDOG KILLING SYSTEM PROCESS")
            || line.contains("System server crashed")
            || line.contains("system_server died")
        {
            events.push(FailureEvent {
                kind: FailureKind::SystemCrash,
                package: Some("android".to_string()),
                message: line.trim().to_string(),
                timestamp: ts,
                details: line.trim_end().to_string(),
            });
        } else if line.contains(" E ")
            && (line.contains("FATAL") || line.contains("Exception"))
            && !line.contains("FATAL EXCEPTION")
        {
            // Only surface explicit error lines that carry an exception name,
            // to avoid reporting every noisy error-level log line.
            events.push(FailureEvent {
                kind: FailureKind::Error,
                package: package_in(line),
                message: line.trim().to_string(),
                timestamp: ts,
                details: line.trim_end().to_string(),
            });
        }
        i += 1;
    }
    events
}

fn strip_logcat_prefix(line: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^\d\d-\d\d\s+\d\d:\d\d:\d\d\.\d+\s+\d+\s+\d+\s+[VDIWEFA]\s+.*?\s*:\s?")
            .unwrap()
    });
    if let Some(m) = re.find(line) {
        line[m.end()..].to_string()
    } else {
        line.trim().to_string()
    }
}

fn extract_tombstone_package(line: &str) -> Option<String> {
    let start = line.find(">>> ")?;
    let rest = &line[start + 4..];
    let end = rest.find(" <<<")?;
    let name = rest[..end].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGCAT: &str = "--------- beginning of main\r\n12-31 10:00:00.123  1234  1234 D ActivityManager: Start proc 5678:com.example.app/u0a123 for activity\r\n12-31 10:00:01.000  5678  5678 I com.example.app: Hello world\r\n12-31 10:00:02.000  5678  5700 W System.err: warning from com.example.app\r\n12-31 10:00:03.000  1234  1234 E AndroidRuntime: FATAL EXCEPTION: main\r\n12-31 10:00:03.001  1234  1234 E AndroidRuntime: Process: com.example.app, PID: 5678\r\n12-31 10:00:03.002  1234  1234 E AndroidRuntime: java.lang.IllegalStateException: boom\r\n12-31 10:00:03.003  1234  1234 E AndroidRuntime: \tat com.example.app.MainActivity.onCreate(MainActivity.java:42)\r\n12-31 10:00:04.000  1234  1234 I ActivityManager: Displayed com.example.app/.MainActivity\r\n";

    #[test]
    fn parses_threadtime_lines_and_continuations() {
        let raw = format!("{LOGCAT}    continuation line without header\r\n");
        let entries = parse_logcat_threadtime(&raw);
        assert_eq!(entries.len(), 8);
        let first = &entries[0];
        assert_eq!(first.pid, Some(1234));
        assert_eq!(first.tid, Some(1234));
        assert_eq!(first.level, LogLevel::Debug);
        assert_eq!(first.tag, "ActivityManager");
        let year = chrono::Utc::now().format("%Y").to_string();
        let expected = format!("{year}-12-31T10:00:00.123");
        assert_eq!(first.timestamp.as_deref(), Some(expected.as_str()));
        assert!(entries[7].message.contains("continuation line"));
        assert!(entries[7].message.contains("Displayed com.example.app"));
    }

    #[test]
    fn filters_by_level_package_tag_and_line_limit() {
        let entries = parse_logcat_threadtime(LOGCAT);
        let all_entries = parse_logcat_threadtime(LOGCAT);
        let q = LogQuery {
            package: Some("com.example.app".to_string()),
            min_level: Some(LogLevel::Warn),
            tags: vec!["AndroidRuntime".to_string()],
            lines: 10,
            since: None,
        };
        let result = filter_logs(entries, &q);
        assert!(!result.truncated);
        assert_eq!(result.entries.len(), 2);
        assert!(result.entries.iter().all(|e| e.tag == "AndroidRuntime"));
        assert!(
            result.entries[1]
                .message
                .contains("com.example.app.MainActivity")
        );
        let q = LogQuery {
            tags: vec!["AndroidRuntime".to_string()],
            lines: 2,
            ..Default::default()
        };
        let result = filter_logs(all_entries, &q);
        assert!(result.truncated);
        assert_eq!(result.entries.len(), 2);
        assert_eq!(
            result.entries[0].message,
            "java.lang.IllegalStateException: boom"
        );
        assert!(result.entries[1].message.contains("MainActivity.onCreate"));

        let entries = parse_logcat_threadtime(LOGCAT);
        let q = LogQuery {
            since: Some(format!(
                "{}-12-31T10:00:03.000",
                chrono::Utc::now().format("%Y")
            )),
            ..Default::default()
        };
        let result = filter_logs(entries, &q);
        assert_eq!(result.entries.len(), 5);
        assert!(!result.truncated);
    }

    #[test]
    fn detects_jvm_crash_with_package_and_exception() {
        let events = parse_failures(LOGCAT);
        assert_eq!(events.len(), 1);
        let crash = &events[0];
        assert_eq!(crash.kind, FailureKind::AppCrash);
        assert_eq!(crash.package.as_deref(), Some("com.example.app"));
        assert_eq!(crash.message, "java.lang.IllegalStateException: boom");
        assert!(crash.details.contains("MainActivity.onCreate"));
        assert_eq!(crash.timestamp.as_deref(), Some("12-31 10:00:03.000"));
    }

    #[test]
    fn detects_anr_native_crash_and_system_crash() {
        let text = "\
01-02 03:04:05.000  100  100 E ActivityManager: ANR in com.slow.app (com.slow.app/.Main)\n\
01-02 03:04:05.001  100  100 E ActivityManager: Reason: Input dispatching timed out\n\
01-02 03:04:06.000  200  200 F DEBUG   : Fatal signal 11 (SIGSEGV), code 1 (SEGV_MAPERR), fault addr 0x0 in tid 200 (RenderThread), pid 200\n\
01-02 03:04:06.001  200  200 F DEBUG   : >>> com.native.app <<<\n\
01-02 03:04:06.002  200  200 F DEBUG   : backtrace:\n\
01-02 03:04:07.000  100  100 E Watchdog: WATCHDOG KILLING SYSTEM PROCESS: Blocked in handler\n\
01-02 03:04:08.000  100  100 I am_crash: [1234,0,com.evt.app,0,java.lang.Error,msg,file,line]\n";
        let events = parse_failures(text);
        let kinds: Vec<FailureKind> = events.iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&FailureKind::Anr));
        assert!(kinds.contains(&FailureKind::NativeCrash));
        assert!(kinds.contains(&FailureKind::SystemCrash));
        assert!(kinds.contains(&FailureKind::AppCrash));
        let anr = events.iter().find(|e| e.kind == FailureKind::Anr).unwrap();
        assert_eq!(anr.package.as_deref(), Some("com.slow.app"));
        assert!(anr.details.contains("Reason:"));
        let native = events
            .iter()
            .find(|e| e.kind == FailureKind::NativeCrash)
            .unwrap();
        assert_eq!(native.package.as_deref(), Some("com.native.app"));
        assert!(native.message.contains("SIGSEGV"));
        let evt = events
            .iter()
            .find(|e| e.kind == FailureKind::AppCrash)
            .unwrap();
        assert_eq!(evt.package.as_deref(), Some("com.evt.app"));
    }

    #[test]
    fn clean_logcat_yields_no_failures() {
        let events = parse_failures("12-31 10:00:00.000 1 1 I Tag: all good\n");
        assert!(events.is_empty());
    }
}
