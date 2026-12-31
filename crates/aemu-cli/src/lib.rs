//! AEMU command-line interface library: argument parsing, subcommands,
//! dashboard HTTP server and the `aemu` binary entry point.

pub mod commands;
pub mod http;
pub mod mcp;

use aemu_core::AemuError;
use std::path::PathBuf;

/// CLI usage text.
pub const USAGE: &str = "\
aemu — headless Android emulator control plane

USAGE:
  aemu <command> [options]

COMMANDS:
  mcp-stdio                 MCP JSON-RPC server on stdin/stdout
  serve [--listen ADDR]     Dashboard + JSON status API + MCP HTTP (default 127.0.0.1:8765)
  doctor [--json]           Check host capabilities and SDK/KVM availability
  instances [--json]        List instances
  up <name> [options]       Create (if needed) and start an instance
      --backend android_avd|native   Backend (default android_avd)
      --image <package>              Android SDK system image
      --kernel <path>                Native bzImage path
      --initrd <path>                Native initrd path (optional)
      --memory <MiB>                 Guest RAM (default 2048, native default 512)
      --cpus <n>                     vCPUs (default 4)
      --avd-home <path>              AVD home directory
      --data-dir <path>              AEMU data directory (default ~/.aemu)
      --no-quick-boot                Disable snapshot quick boot
      --wait-ms <ms>                 Max wait for boot (default 180000)
  down <name> [--force]     Stop a running instance
  delete <name>             Delete an instance (stops it first)
  bench [--json]            Run local CPU/codec/gesture benchmarks
  --help, --version

ENVIRONMENT:
  AEMU_DATA_DIR       Default data directory
  ANDROID_SDK_ROOT    Android SDK root for adb/emulator/avdmanager
  ANDROID_AVD_HOME    AVD home directory
  AEMU_MCP_TOKEN      Bearer token required for MCP HTTP when set
";

/// Parsed top-level command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    McpStdio,
    Serve { listen: String },
    Doctor { json: bool },
    Instances { json: bool },
    Up(UpArgs),
    Down { name: String, force: bool },
    Delete { name: String },
    Bench { json: bool },
    Help,
    Version,
}

/// Arguments for `aemu up`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpArgs {
    pub name: String,
    pub backend: String,
    pub image: Option<String>,
    pub kernel: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
    pub memory_mb: Option<u32>,
    pub cpus: Option<u8>,
    pub avd_home: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub quick_boot: bool,
    pub wait_ms: Option<u64>,
}

/// Parse argv (excluding program name) into a [`Command`].
pub fn parse_args(args: &[String]) -> Result<Command, AemuError> {
    let Some(first) = args.first() else {
        return Ok(Command::Help);
    };
    match first.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "mcp-stdio" => {
            if args.len() > 1 {
                return Err(AemuError::InvalidInput(format!(
                    "mcp-stdio takes no arguments (got '{}')",
                    args[1]
                )));
            }
            Ok(Command::McpStdio)
        }
        "serve" => {
            let mut listen = "127.0.0.1:8765".to_string();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--listen" => {
                        let value = args.get(i + 1).ok_or_else(|| {
                            AemuError::InvalidInput("--listen requires an address".to_string())
                        })?;
                        listen = value.clone();
                        i += 2;
                    }
                    other => {
                        return Err(AemuError::InvalidInput(format!(
                            "unknown serve option '{other}'"
                        )));
                    }
                }
            }
            Ok(Command::Serve { listen })
        }
        "doctor" => Ok(Command::Doctor {
            json: args[1..].iter().any(|a| a == "--json"),
        }),
        "instances" | "list" => Ok(Command::Instances {
            json: args[1..].iter().any(|a| a == "--json"),
        }),
        "bench" => Ok(Command::Bench {
            json: args[1..].iter().any(|a| a == "--json"),
        }),
        "up" => parse_up(&args[1..]).map(Command::Up),
        "down" | "stop" => {
            let force = args[1..].iter().any(|a| a == "--force");
            let names: Vec<&String> = args[1..].iter().filter(|a| !a.starts_with('-')).collect();
            match names.as_slice() {
                [name] => Ok(Command::Down {
                    name: (*name).clone(),
                    force,
                }),
                _ => Err(AemuError::InvalidInput(
                    "`aemu down` requires exactly one instance name (optionally --force)"
                        .to_string(),
                )),
            }
        }
        "delete" | "undefine" => match &args[1..] {
            [name] if !name.starts_with('-') => Ok(Command::Delete { name: name.clone() }),
            _ => Err(AemuError::InvalidInput(
                "`aemu delete` requires exactly one instance name".to_string(),
            )),
        },
        other => Err(AemuError::InvalidInput(format!(
            "unknown command '{other}' (run `aemu --help`)"
        ))),
    }
}

fn parse_up(args: &[String]) -> Result<UpArgs, AemuError> {
    let mut name: Option<String> = None;
    let mut backend = "android_avd".to_string();
    let mut image = None;
    let mut kernel = None;
    let mut initrd = None;
    let mut memory_mb = None;
    let mut cpus = None;
    let mut avd_home = None;
    let mut data_dir = None;
    let mut quick_boot = true;
    let mut wait_ms = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let mut take_value = |what: &str| -> Result<String, AemuError> {
            let value = args
                .get(i + 1)
                .cloned()
                .ok_or_else(|| AemuError::InvalidInput(format!("{what} requires a value")))?;
            i += 2;
            Ok(value)
        };
        match arg {
            "--backend" => backend = take_value("--backend")?,
            "--image" => image = Some(take_value("--image")?),
            "--kernel" => kernel = Some(PathBuf::from(take_value("--kernel")?)),
            "--initrd" => initrd = Some(PathBuf::from(take_value("--initrd")?)),
            "--memory" => {
                let raw = take_value("--memory")?;
                memory_mb = Some(raw.parse::<u32>().map_err(|_| {
                    AemuError::InvalidInput(format!("invalid --memory value '{raw}'"))
                })?);
            }
            "--cpus" => {
                let raw = take_value("--cpus")?;
                cpus = Some(raw.parse::<u8>().map_err(|_| {
                    AemuError::InvalidInput(format!("invalid --cpus value '{raw}'"))
                })?);
            }
            "--avd-home" => avd_home = Some(PathBuf::from(take_value("--avd-home")?)),
            "--data-dir" => data_dir = Some(PathBuf::from(take_value("--data-dir")?)),
            "--wait-ms" => {
                let raw = take_value("--wait-ms")?;
                wait_ms = Some(raw.parse::<u64>().map_err(|_| {
                    AemuError::InvalidInput(format!("invalid --wait-ms value '{raw}'"))
                })?);
            }
            "--no-quick-boot" => {
                quick_boot = false;
                i += 1;
            }
            flag if flag.starts_with('-') => {
                return Err(AemuError::InvalidInput(format!(
                    "unknown up option '{flag}'"
                )));
            }
            positional => {
                if name.is_some() {
                    return Err(AemuError::InvalidInput(format!(
                        "unexpected positional argument '{positional}'"
                    )));
                }
                name = Some(positional.to_string());
                i += 1;
            }
        }
    }
    let name = name.ok_or_else(|| {
        AemuError::InvalidInput("`aemu up` requires an instance name".to_string())
    })?;
    Ok(UpArgs {
        name,
        backend,
        image,
        kernel,
        initrd,
        memory_mb,
        cpus,
        avd_home,
        data_dir,
        quick_boot,
        wait_ms,
    })
}

/// Default data directory: `AEMU_DATA_DIR` or `~/.aemu`.
pub fn default_data_dir() -> PathBuf {
    if let Some(value) = std::env::var_os("AEMU_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(value);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".aemu")
}

/// Entry point used by `main` and tests. Returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match parse_args(args) {
        Ok(Command::Help) => {
            print!("{USAGE}");
            0
        }
        Ok(Command::Version) => {
            println!("aemu {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(command) => match commands::execute(command) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("aemu: {err}");
                match err.code() {
                    "invalid_input" => 2,
                    "not_found" => 3,
                    "conflict" => 4,
                    "unavailable" => 5,
                    "timeout" => 6,
                    "unsupported" => 7,
                    _ => 1,
                }
            }
        },
        Err(err) => {
            eprintln!("aemu: {err}\n\n{USAGE}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn parses_top_level_commands() {
        assert_eq!(parse_args(&s(&[])).unwrap(), Command::Help);
        assert_eq!(parse_args(&s(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse_args(&s(&["--version"])).unwrap(), Command::Version);
        assert_eq!(parse_args(&s(&["mcp-stdio"])).unwrap(), Command::McpStdio);
        assert_eq!(
            parse_args(&s(&["serve"])).unwrap(),
            Command::Serve {
                listen: "127.0.0.1:8765".to_string()
            }
        );
        assert_eq!(
            parse_args(&s(&["serve", "--listen", "0.0.0.0:9000"])).unwrap(),
            Command::Serve {
                listen: "0.0.0.0:9000".to_string()
            }
        );
        assert_eq!(
            parse_args(&s(&["doctor", "--json"])).unwrap(),
            Command::Doctor { json: true }
        );
        assert_eq!(
            parse_args(&s(&["instances"])).unwrap(),
            Command::Instances { json: false }
        );
        assert!(parse_args(&s(&["mcp-stdio", "extra"])).is_err());
        assert!(
            parse_args(&s(&["bogus"]))
                .unwrap_err()
                .to_string()
                .contains("unknown command")
        );
        assert!(parse_args(&s(&["serve", "--listen"])).is_err());
    }

    #[test]
    fn parses_up_options() {
        let cmd = parse_args(&s(&[
            "up",
            "pixel",
            "--backend",
            "android_avd",
            "--image",
            "system-images;android-34;google_apis;x86_64",
            "--memory",
            "3072",
            "--cpus",
            "6",
            "--no-quick-boot",
            "--avd-home",
            "/tmp/avd",
            "--wait-ms",
            "5000",
        ]))
        .unwrap();
        assert_eq!(
            cmd,
            Command::Up(UpArgs {
                name: "pixel".to_string(),
                backend: "android_avd".to_string(),
                image: Some("system-images;android-34;google_apis;x86_64".to_string()),
                kernel: None,
                initrd: None,
                memory_mb: Some(3072),
                cpus: Some(6),
                avd_home: Some(PathBuf::from("/tmp/avd")),
                data_dir: None,
                quick_boot: false,
                wait_ms: Some(5000),
            })
        );
        let native = parse_args(&s(&[
            "up",
            "linux",
            "--backend",
            "native",
            "--kernel",
            "/k",
            "--initrd",
            "/i",
        ]))
        .unwrap();
        match native {
            Command::Up(args) => {
                assert_eq!(args.kernel, Some(PathBuf::from("/k")));
                assert_eq!(args.initrd, Some(PathBuf::from("/i")));
                assert!(args.memory_mb.is_none());
            }
            _ => panic!("expected up"),
        }
        assert!(parse_args(&s(&["up"])).is_err());
        assert!(parse_args(&s(&["up", "x", "--memory"])).is_err());
        assert!(parse_args(&s(&["up", "x", "--memory", "abc"])).is_err());
        assert!(parse_args(&s(&["up", "x", "y"])).is_err());
        assert!(parse_args(&s(&["up", "x", "--weird"])).is_err());
        assert_eq!(
            parse_args(&s(&["down", "pixel", "--force"])).unwrap(),
            Command::Down {
                name: "pixel".to_string(),
                force: true
            }
        );
        assert_eq!(
            parse_args(&s(&["delete", "pixel"])).unwrap(),
            Command::Delete {
                name: "pixel".to_string()
            }
        );
        assert!(parse_args(&s(&["down"])).is_err());
        assert!(parse_args(&s(&["delete", "a", "b"])).is_err());
    }
}
