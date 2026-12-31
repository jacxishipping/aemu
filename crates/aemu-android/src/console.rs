use aemu_core::{
    AemuError, BatteryState, ChargingState, Location, NetworkConditions, NetworkProfile, Result,
    SensorOverride,
};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Default location of the token the emulator writes for console auth.
pub fn default_auth_token_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".emulator").join("console_auth_token")
}

/// Read the emulator console auth token, if the file exists.
pub fn read_auth_token() -> Option<String> {
    let path = default_auth_token_path();
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Line-oriented transport to the emulator console. Tests substitute a fake.
pub trait ConsoleTransport {
    /// Send one command line and return the full response text.
    fn exchange(&mut self, command: &str) -> Result<String>;
}

/// Real TCP transport. Emulator console protocol is line-based ASCII:
/// commands end with `\n`, responses carry `OK`/`KO` status lines.
pub struct TcpConsoleTransport {
    stream: TcpStream,
    pending: String,
}

impl TcpConsoleTransport {
    pub fn connect(port: u16, timeout: Duration) -> Result<Self> {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|err| {
            AemuError::Unavailable(format!(
                "cannot connect to emulator console at 127.0.0.1:{port}: {err}"
            ))
        })?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut transport = Self {
            stream,
            pending: String::new(),
        };
        let banner = transport.read_until_ok(timeout)?;
        transport.pending = banner;
        Ok(transport)
    }

    pub fn take_banner(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }

    fn read_until_ok(&mut self, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        let mut collected = String::new();
        let mut buf = [0u8; 1024];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if collected.contains("OK") || collected.contains("KO:") {
                        break;
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if !collected.is_empty() {
                        break;
                    }
                }
                Err(err) => return Err(AemuError::Io(err)),
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(collected)
    }
}

impl ConsoleTransport for TcpConsoleTransport {
    fn exchange(&mut self, command: &str) -> Result<String> {
        let line = format!("{command}\n");
        self.stream.write_all(line.as_bytes())?;
        self.stream.flush()?;
        self.read_until_ok(Duration::from_secs(5))
    }
}

/// Client for the Android emulator's telnet console on `127.0.0.1:<port>`.
///
/// Only a curated subset of console commands is exposed; each helper validates
/// its inputs before sending anything, so malformed values never reach the
/// emulator.
pub struct EmulatorConsoleClient<T: ConsoleTransport> {
    transport: T,
    banner: String,
}

impl<T: ConsoleTransport> EmulatorConsoleClient<T> {
    /// Wrap a connected transport, consuming the greeting and authenticating
    /// when a token is supplied.
    pub fn new(mut transport: T, auth_token: Option<&str>) -> Result<Self> {
        let banner = transport.exchange("")?;
        let mut client = Self { transport, banner };
        let needs_auth = client.banner.contains("auth") || !client.banner.contains("OK");
        if let Some(token) = auth_token.filter(|t| !t.is_empty()) {
            client.authenticate(token)?;
        } else if needs_auth && client.banner.to_ascii_lowercase().contains("auth") {
            // Try the default token file as a convenience.
            if let Some(token) = read_auth_token() {
                client.authenticate(&token)?;
            }
        }
        Ok(client)
    }

    pub fn banner(&self) -> &str {
        &self.banner
    }

    fn authenticate(&mut self, token: &str) -> Result<()> {
        if token.contains('\n') || token.contains('\r') {
            return Err(AemuError::InvalidInput(
                "console auth token must not contain newlines".to_string(),
            ));
        }
        let response = self.transport.exchange(&format!("auth {token}"))?;
        if response.contains("OK") {
            Ok(())
        } else {
            Err(AemuError::Backend(format!(
                "emulator console authentication failed: {}",
                response.trim()
            )))
        }
    }

    /// Send a raw console command after checking it is a single line.
    fn command(&mut self, line: &str) -> Result<String> {
        if line.is_empty() || line.contains('\n') || line.contains('\r') {
            return Err(AemuError::InvalidInput(
                "console command must be a single non-empty line".to_string(),
            ));
        }
        let response = self.transport.exchange(line)?;
        let trimmed = response.trim();
        if trimmed.is_empty() || trimmed.starts_with("KO") {
            return Err(AemuError::Backend(format!(
                "emulator console rejected `{line}`: {}",
                if trimmed.is_empty() {
                    "<no response>"
                } else {
                    trimmed
                }
            )));
        }
        Ok(response)
    }

    /// Set the emulated GPS fix (`geo fix <lon> <lat> [alt]`).
    pub fn geo_fix(&mut self, location: &Location) -> Result<()> {
        if !location.latitude.is_finite()
            || !location.longitude.is_finite()
            || !(-90.0..=90.0).contains(&location.latitude)
            || !(-180.0..=180.0).contains(&location.longitude)
        {
            return Err(AemuError::InvalidInput(format!(
                "latitude must be in [-90, 90] and longitude in [-180, 180] (got {}, {})",
                location.latitude, location.longitude
            )));
        }
        let altitude = location.altitude_m.unwrap_or(0.0);
        if !altitude.is_finite() || !(-100_000.0..=100_000.0).contains(&altitude) {
            return Err(AemuError::InvalidInput(
                "altitude must be a finite value within [-100000, 100000]".to_string(),
            ));
        }
        let command = format!(
            "geo fix {:.6} {:.6} {:.2}",
            location.longitude, location.latitude, altitude
        );
        self.command(&command)?;
        Ok(())
    }

    /// Set the emulated battery (`power capacity` + `power status`).
    pub fn power(&mut self, state: &BatteryState) -> Result<()> {
        if state.level > 100 {
            return Err(AemuError::InvalidInput(format!(
                "battery level {} is outside 0..=100",
                state.level
            )));
        }
        if state.temperature_c.is_some() || state.health.is_some() {
            return Err(AemuError::Unsupported(
                "the emulator console cannot set battery temperature or health".to_string(),
            ));
        }
        let mut command = format!("power capacity {}", state.level);
        self.command(&command)?;
        let status = match state.status {
            ChargingState::Charging => "charging",
            ChargingState::Discharging => "discharging",
            ChargingState::Full => "full",
            ChargingState::NotCharging => "not-charging",
        };
        command = format!("power status {status}");
        self.command(&command)?;
        Ok(())
    }

    /// Apply a sensor override (`sensor set <name> <values...>`).
    pub fn sensor(&mut self, sensor: &SensorOverride) -> Result<()> {
        let arity = match sensor.sensor {
            aemu_core::SensorKind::Accelerometer
            | aemu_core::SensorKind::Gyroscope
            | aemu_core::SensorKind::Magnetometer => 3,
            aemu_core::SensorKind::Proximity
            | aemu_core::SensorKind::Light
            | aemu_core::SensorKind::Pressure
            | aemu_core::SensorKind::Humidity
            | aemu_core::SensorKind::Temperature
            | aemu_core::SensorKind::StepCounter => 1,
        };
        if sensor.values.len() != arity && !(sensor.values.is_empty() && !sensor.enabled) {
            return Err(AemuError::InvalidInput(format!(
                "sensor {} expects {arity} value(s), got {}",
                sensor.sensor.console_name(),
                sensor.values.len()
            )));
        }
        if sensor.values.iter().any(|v| !v.is_finite()) {
            return Err(AemuError::InvalidInput(
                "sensor values must be finite".to_string(),
            ));
        }
        let values: Vec<String> = if sensor.enabled {
            sensor.values.iter().map(|v| format!("{v:.4}")).collect()
        } else {
            // The console has no dedicated disable; an override of zeros is
            // the documented way to neutralize most synthetic sensors.
            vec!["0".to_string(); arity]
        };
        let command = format!(
            "sensor set {} {}",
            sensor.sensor.console_name(),
            values.join(" ")
        );
        self.command(&command)?;
        Ok(())
    }

    /// Apply network speed/delay conditions.
    pub fn network(&mut self, conditions: &NetworkConditions) -> Result<()> {
        if conditions.packet_loss_pct.is_some()
            || conditions.wifi_enabled.is_some()
            || conditions.cellular_enabled.is_some()
        {
            return Err(AemuError::Unsupported(
                "the emulator console cannot set packet loss, Wi-Fi or cellular radio state"
                    .to_string(),
            ));
        }
        if conditions.latency_ms.is_none()
            && conditions.profile.is_none()
            && conditions.throughput_kbps.is_none()
        {
            return Err(AemuError::InvalidInput(
                "network conditions request has no fields to apply".to_string(),
            ));
        }
        if let Some(latency) = conditions.latency_ms {
            if latency > 60_000 {
                return Err(AemuError::InvalidInput(format!(
                    "latency_ms {latency} exceeds 60000"
                )));
            }
            self.command(&format!("network delay {latency}"))?;
        }
        let speed = match (conditions.profile, conditions.throughput_kbps) {
            (Some(_), Some(kbps)) => Some(throughput_to_profile(kbps)?),
            (Some(profile), None) => Some(profile),
            (None, Some(kbps)) => Some(throughput_to_profile(kbps)?),
            (None, None) => None,
        };
        if let Some(profile) = speed {
            self.command(&format!("network speed {}", profile.as_str()))?;
        }
        Ok(())
    }

    /// Reset network shaping (`network delay none`, `network speed full`).
    pub fn reset_network(&mut self) -> Result<()> {
        self.command("network delay none")?;
        self.command("network speed full")?;
        Ok(())
    }

    /// Save the AVD snapshot via the console.
    pub fn snapshot_save(&mut self, name: &str) -> Result<String> {
        validate_snapshot_name(name)?;
        self.command(&format!("avd snapshot save {name}"))
    }

    /// List AVD snapshots known to the emulator.
    pub fn snapshot_list(&mut self) -> Result<String> {
        self.command("avd snapshot list")
    }

    /// Load an AVD snapshot.
    pub fn snapshot_load(&mut self, name: &str) -> Result<String> {
        validate_snapshot_name(name)?;
        self.command(&format!("avd snapshot load {name}"))
    }

    /// Delete an AVD snapshot.
    pub fn snapshot_delete(&mut self, name: &str) -> Result<String> {
        validate_snapshot_name(name)?;
        self.command(&format!("avd snapshot del {name}"))
    }

    /// Ask the emulator to shut down (`kill`).
    pub fn kill(&mut self) -> Result<String> {
        self.command("kill")
    }
}

impl EmulatorConsoleClient<TcpConsoleTransport> {
    /// Connect to the console running on `port`, authenticating with the
    /// provided token or the user's default token file.
    pub fn connect(port: u16, auth_token: Option<&str>) -> Result<Self> {
        let transport = TcpConsoleTransport::connect(port, Duration::from_secs(3))?;
        Self::new(transport, auth_token)
    }
}

fn throughput_to_profile(kbps: u32) -> Result<NetworkProfile> {
    if kbps == 0 {
        return Ok(NetworkProfile::None);
    }
    let profile = match kbps {
        0..=64 => NetworkProfile::Gsm,
        65..=256 => NetworkProfile::Edge,
        257..=2_000 => NetworkProfile::Hspa,
        _ => NetworkProfile::Lte,
    };
    Ok(profile)
}

fn validate_snapshot_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(AemuError::InvalidInput(format!(
            "invalid snapshot name '{name}'"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aemu_core::SensorKind;

    pub struct FakeTransport {
        pub sent: Vec<String>,
        pub responses: std::collections::VecDeque<String>,
    }

    impl FakeTransport {
        fn new(responses: &[&str]) -> Self {
            Self {
                sent: Vec::new(),
                responses: responses.iter().map(|s| s.to_string()).collect(),
            }
        }
    }

    impl ConsoleTransport for FakeTransport {
        fn exchange(&mut self, command: &str) -> Result<String> {
            self.sent.push(command.to_string());
            Ok(self
                .responses
                .pop_front()
                .unwrap_or_else(|| "OK\r\n".to_string()))
        }
    }

    fn console() -> EmulatorConsoleClient<FakeTransport> {
        EmulatorConsoleClient::new(FakeTransport::new(&["OK\r\n"]), None).unwrap()
    }

    #[test]
    fn greeting_and_auth_are_sent_first() {
        let transport = FakeTransport::new(&[
            "Android Console: authentication required\r\nOK\r\n",
            "OK\r\n",
        ]);
        let client = EmulatorConsoleClient::new(transport, Some("secret-token")).unwrap();
        assert_eq!(
            client.banner(),
            "Android Console: authentication required\r\nOK\r\n"
        );
        let t = client.transport;
        assert_eq!(t.sent, vec!["", "auth secret-token"]);
        // Auth token with newline is rejected before sending.
        let transport = FakeTransport::new(&["OK\r\n"]);
        assert!(EmulatorConsoleClient::new(transport, Some("bad\nkill")).is_err());
    }

    #[test]
    fn rejected_commands_surface_as_backend_errors() {
        let client = EmulatorConsoleClient::new(
            FakeTransport::new(&["OK\r\n", "KO: bad command\r\n"]),
            None,
        )
        .unwrap();
        let mut client = client; // assertion target below needs `mut`
        let err = client.kill().unwrap_err();
        assert_eq!(err.code(), "backend_error");
        assert!(err.to_string().contains("KO"));
    }

    #[test]
    fn geo_fix_formats_lon_lat_alt_and_validates_range() {
        let mut client = console();
        client
            .geo_fix(&Location {
                latitude: 37.4219983,
                longitude: -122.084,
                altitude_m: Some(10.0),
                accuracy_m: None,
                speed_mps: None,
                bearing_deg: None,
            })
            .unwrap();
        assert_eq!(
            client.transport.sent.last().unwrap(),
            "geo fix -122.084000 37.421998 10.00"
        );
        let err = client
            .geo_fix(&Location {
                latitude: 91.0,
                longitude: 0.0,
                altitude_m: None,
                accuracy_m: None,
                speed_mps: None,
                bearing_deg: None,
            })
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        // Only the empty greeting line and the first valid geo fix were sent.
        assert_eq!(client.transport.sent.len(), 2);
    }

    #[test]
    fn power_sets_capacity_and_status_and_rejects_bad_levels() {
        let mut client = console();
        client
            .power(&BatteryState {
                level: 42,
                status: ChargingState::Discharging,
                temperature_c: None,
                health: None,
            })
            .unwrap();
        assert_eq!(
            client.transport.sent[1..],
            ["power capacity 42", "power status discharging"]
        );
        let err = client
            .power(&BatteryState {
                level: 101,
                status: ChargingState::Full,
                temperature_c: None,
                health: None,
            })
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        let err = client
            .power(&BatteryState {
                level: 50,
                status: ChargingState::Full,
                temperature_c: Some(30.0),
                health: None,
            })
            .unwrap_err();
        assert_eq!(err.code(), "unsupported");
    }

    #[test]
    fn sensor_overrides_validate_arity_and_emit_values() {
        let mut client = console();
        client
            .sensor(&SensorOverride {
                sensor: SensorKind::Accelerometer,
                values: vec![0.0, 9.81, 0.0],
                enabled: true,
            })
            .unwrap();
        assert_eq!(
            client.transport.sent.last().unwrap(),
            "sensor set acceleration 0.0000 9.8100 0.0000"
        );
        client
            .sensor(&SensorOverride {
                sensor: SensorKind::Light,
                values: vec![],
                enabled: false,
            })
            .unwrap();
        assert_eq!(client.transport.sent.last().unwrap(), "sensor set light 0");
        let err = client
            .sensor(&SensorOverride {
                sensor: SensorKind::Gyroscope,
                values: vec![1.0],
                enabled: true,
            })
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        let err = client
            .sensor(&SensorOverride {
                sensor: SensorKind::Light,
                values: vec![f32::NAN],
                enabled: true,
            })
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn network_sets_delay_and_speed_and_resets() {
        let mut client = console();
        client
            .network(&NetworkConditions {
                profile: Some(NetworkProfile::Edge),
                latency_ms: Some(300),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            client.transport.sent[1..],
            ["network delay 300", "network speed edge"]
        );
        client.reset_network().unwrap();
        assert_eq!(client.transport.sent.last().unwrap(), "network speed full");
        let err = client
            .network(&NetworkConditions {
                packet_loss_pct: Some(5),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code(), "unsupported");
        let err = client.network(&NetworkConditions::default()).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn snapshot_commands_validate_names_and_kill_works() {
        let mut client = console();
        client.snapshot_save("quick-boot_1").unwrap();
        assert_eq!(
            client.transport.sent.last().unwrap(),
            "avd snapshot save quick-boot_1"
        );
        client.snapshot_list().unwrap();
        assert_eq!(client.transport.sent.last().unwrap(), "avd snapshot list");
        client.snapshot_delete("old").unwrap();
        assert_eq!(
            client.transport.sent.last().unwrap(),
            "avd snapshot del old"
        );
        client.kill().unwrap();
        assert_eq!(client.transport.sent.last().unwrap(), "kill");
        assert!(client.snapshot_load("bad name").is_err());
    }
}
