use aemu_core::{AemuError, DisplayConfig, GpuMode, InstanceSpec, Result};
use std::collections::BTreeMap;

/// Constraints on a generated AVD configuration.
pub const MIN_MEMORY_MB: u32 = 256;
pub const MAX_MEMORY_MB: u32 = 65_536;
pub const MAX_CPUS: u8 = 16;
/// The emulator's software renderer: CPU only, never probes a host GPU.
pub const SOFTWARE_GPU_MODE: &str = "swiftshader_indirect";

/// Map a requested [`GpuMode`] to the emulator `-gpu` argument.
///
/// Phase 1 enforces software rendering in the compatibility backend:
/// `Software` and `Auto` both select SwiftShader, and `Host` is rejected as
/// unsupported (there is no host-GPU path in AEMU Phase 1).
pub fn resolve_emulator_gpu_mode(mode: GpuMode) -> Result<&'static str> {
    match mode {
        GpuMode::Software | GpuMode::Auto => Ok(SOFTWARE_GPU_MODE),
        GpuMode::Host => Err(AemuError::Unsupported(
            "GpuMode::Host is not supported by the android_avd backend in Phase 1; \
             use GpuMode::Software (swiftshader_indirect)"
                .to_string(),
        )),
    }
}

/// Validate an AVD name. Names are used as file names and as arguments, so
/// only a conservative character set is allowed and leading '-' is forbidden.
pub fn validate_avd_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(AemuError::InvalidInput(format!(
            "invalid AVD name '{name}': use 1-64 characters from [A-Za-z0-9._-], not starting with '-' or '.'"
        )))
    }
}

/// Derive `(api_level, tag, abi)` from an SDK system-image package path such as
/// `system-images;android-34;google_apis;x86_64` (or the `/`-separated form).
pub fn parse_system_image(image: &str) -> Result<(u32, String, String)> {
    let parts: Vec<&str> = image.split([';', '/']).filter(|p| !p.is_empty()).collect();
    if parts.len() < 4 || parts[0] != "system-images" {
        return Err(AemuError::InvalidInput(format!(
            "system_image '{image}' must look like system-images;android-<api>;<tag>;<abi>"
        )));
    }
    let api = parts[1]
        .strip_prefix("android-")
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "system_image '{image}' has an invalid API segment '{}'",
                parts[1]
            ))
        })?;
    let tag = parts[2].to_string();
    let abi = parts[3].to_string();
    if !abi
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(AemuError::InvalidInput(format!(
            "system_image '{image}' has an invalid ABI segment '{abi}'"
        )));
    }
    Ok((api, tag, abi))
}

/// Validated, renderable AVD configuration derived from an [`InstanceSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvdConfig {
    pub name: String,
    pub api_level: u32,
    pub tag: String,
    pub abi: String,
    pub device_profile: String,
    pub memory_mb: u32,
    pub cpus: u8,
    pub display: DisplayConfig,
    pub gpu_arg: String,
}

impl AvdConfig {
    pub fn from_spec(spec: &InstanceSpec) -> Result<Self> {
        validate_avd_name(&spec.name)?;
        let (api_level, tag, abi) = parse_system_image(&spec.system_image)?;
        if !(MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&spec.memory_mb) {
            return Err(AemuError::InvalidInput(format!(
                "memory_mb {} is outside {}..={MAX_MEMORY_MB}",
                spec.memory_mb, MIN_MEMORY_MB
            )));
        }
        if spec.cpus == 0 || spec.cpus > MAX_CPUS {
            return Err(AemuError::InvalidInput(format!(
                "cpus {} is outside 1..={MAX_CPUS}",
                spec.cpus
            )));
        }
        if spec.display.width == 0
            || spec.display.height == 0
            || spec.display.width > 16_384
            || spec.display.height > 16_384
        {
            return Err(AemuError::InvalidInput(format!(
                "display {}x{} is outside 1..=16384",
                spec.display.width, spec.display.height
            )));
        }
        if spec.display.density_dpi < 72 || spec.display.density_dpi > 1000 {
            return Err(AemuError::InvalidInput(format!(
                "density_dpi {} is outside 72..=1000",
                spec.display.density_dpi
            )));
        }
        let gpu_arg = resolve_emulator_gpu_mode(spec.gpu)?.to_string();
        if spec.device_profile.is_empty()
            || spec.device_profile.len() > 128
            || spec
                .device_profile
                .bytes()
                .any(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'))
        {
            return Err(AemuError::InvalidInput(format!(
                "invalid device_profile '{}'",
                spec.device_profile
            )));
        }
        for extra in &spec.extra_args {
            if extra.contains('\0') {
                return Err(AemuError::InvalidInput(
                    "extra_args must not contain NUL bytes".to_string(),
                ));
            }
        }
        Ok(Self {
            name: spec.name.clone(),
            api_level,
            tag,
            abi,
            device_profile: spec.device_profile.clone(),
            memory_mb: spec.memory_mb,
            cpus: spec.cpus,
            display: spec.display.clone(),
            gpu_arg,
        })
    }

    /// Keys this backend always controls in `config.ini`, independent of what
    /// `avdmanager` or a previous run may have written.
    pub fn enforced_entries(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("avd.ini.encoding".to_string(), "UTF-8".to_string());
        map.insert("abi.type".to_string(), self.abi.clone());
        map.insert(
            "hw.cpu.arch".to_string(),
            cpu_arch_for_abi(&self.abi).to_string(),
        );
        map.insert("hw.cpu.ncore".to_string(), self.cpus.to_string());
        map.insert("hw.ramSize".to_string(), self.memory_mb.to_string());
        map.insert("hw.lcd.width".to_string(), self.display.width.to_string());
        map.insert("hw.lcd.height".to_string(), self.display.height.to_string());
        map.insert(
            "hw.lcd.density".to_string(),
            self.display.density_dpi.to_string(),
        );
        // Enforce software rendering in the persistent AVD config too, so an
        // emulator started without the CLI flag cannot pick a host GPU.
        map.insert("hw.gpu.enabled".to_string(), "yes".to_string());
        map.insert("hw.gpu.mode".to_string(), SOFTWARE_GPU_MODE.to_string());
        // Headless, quiet device: no audio, no host camera, no SD card.
        map.insert("hw.audioInput".to_string(), "no".to_string());
        map.insert("hw.audioOutput".to_string(), "no".to_string());
        map.insert("hw.camera.back".to_string(), "none".to_string());
        map.insert("hw.camera.front".to_string(), "none".to_string());
        map.insert("hw.sdCard".to_string(), "no".to_string());
        map.insert("disk.dataPartition.size".to_string(), "6G".to_string());
        map.insert("hw.keyboard".to_string(), "yes".to_string());
        map.insert("hw.mainKeys".to_string(), "no".to_string());
        map.insert("showDeviceFrame".to_string(), "no".to_string());
        map.insert("fastboot.forceColdBoot".to_string(), "no".to_string());
        map.insert("fastboot.forceFastBoot".to_string(), "yes".to_string());
        map
    }

    /// Render `config.ini`, preserving unrelated entries from an existing
    /// `avdmanager`-generated file (for example `image.sysdir.1`, `tag.*`,
    /// `hw.device.name`) while forcing the backend-controlled keys.
    pub fn render_config_ini(&self, existing: Option<&str>) -> String {
        let mut entries = BTreeMap::new();
        if let Some(text) = existing {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    let key = key.trim();
                    if !key.is_empty() {
                        entries.insert(key.to_string(), value.trim().to_string());
                    }
                }
            }
        }
        entries.extend(self.enforced_entries());
        let mut out = String::new();
        for (key, value) in entries {
            out.push_str(&key);
            out.push('=');
            out.push_str(&value);
            out.push('\n');
        }
        out
    }

    /// Render the `<name>.ini` pointer file that lives in the AVD home.
    pub fn render_avd_ini(&self, avd_dir: &str) -> String {
        format!(
            "avd.ini.encoding=UTF-8\npath={avd_dir}\npath.rel=avd/{}.avd\ntarget=android-{}\n",
            self.name, self.api_level
        )
    }
}

fn cpu_arch_for_abi(abi: &str) -> &'static str {
    match abi {
        "arm64-v8a" => "arm64",
        "armeabi-v7a" | "armeabi" => "arm",
        "riscv64" => "riscv64",
        _ => "x86_64",
    }
}

/// Split a `key=value` config.ini into a map (useful for tests and diagnostics).
pub fn parse_config_ini(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> InstanceSpec {
        InstanceSpec {
            name: "aemu_test".to_string(),
            system_image: "system-images;android-34;google_apis;x86_64".to_string(),
            memory_mb: 2048,
            cpus: 4,
            ..InstanceSpec::default()
        }
    }

    #[test]
    fn parses_system_image_paths() {
        assert_eq!(
            parse_system_image("system-images;android-34;google_apis;x86_64").unwrap(),
            (34, "google_apis".to_string(), "x86_64".to_string())
        );
        assert_eq!(
            parse_system_image("system-images/android-33/aosp_atd/arm64-v8a").unwrap(),
            (33, "aosp_atd".to_string(), "arm64-v8a".to_string())
        );
        assert!(parse_system_image("android-34").is_err());
        assert!(parse_system_image("system-images;android-xx;tag;x86_64").is_err());
        assert!(parse_system_image("system-images;android-34;tag;bad abi!").is_err());
    }

    #[test]
    fn gpu_mode_is_forced_to_software() {
        assert_eq!(
            resolve_emulator_gpu_mode(GpuMode::Software).unwrap(),
            "swiftshader_indirect"
        );
        assert_eq!(
            resolve_emulator_gpu_mode(GpuMode::Auto).unwrap(),
            "swiftshader_indirect"
        );
        let err = resolve_emulator_gpu_mode(GpuMode::Host).unwrap_err();
        assert_eq!(err.code(), "unsupported");
    }

    #[test]
    fn validates_names_and_limits() {
        for bad in ["", "-x", ".hidden", "a b", "a/b", "a;b"] {
            assert!(validate_avd_name(bad).is_err(), "{bad}");
        }
        assert!(validate_avd_name("ok-1_2.3").is_ok());

        let mut s = spec();
        s.memory_mb = 10;
        assert!(AvdConfig::from_spec(&s).is_err());
        let mut s = spec();
        s.cpus = 0;
        assert!(AvdConfig::from_spec(&s).is_err());
        let mut s = spec();
        s.device_profile = "bad profile".to_string();
        assert!(AvdConfig::from_spec(&s).is_err());
        let mut s = spec();
        s.gpu = GpuMode::Host;
        assert_eq!(AvdConfig::from_spec(&s).unwrap_err().code(), "unsupported");
    }

    #[test]
    fn config_ini_preserves_avdmanager_keys_and_overrides_media() {
        let cfg = AvdConfig::from_spec(&spec()).unwrap();
        let existing = "# comment\nimage.sysdir.1=system-images/android-34/google_apis/x86_64/\nhw.gpu.mode=host\nhw.ramSize=512\n";
        let rendered = cfg.render_config_ini(Some(existing));
        let map = parse_config_ini(&rendered);
        assert_eq!(
            map.get("image.sysdir.1").unwrap(),
            "system-images/android-34/google_apis/x86_64/"
        );
        assert_eq!(map.get("hw.ramSize").unwrap(), "2048");
        assert_eq!(map.get("hw.gpu.mode").unwrap(), "swiftshader_indirect");
        assert_eq!(map.get("hw.gpu.enabled").unwrap(), "yes");
        assert_eq!(map.get("hw.lcd.width").unwrap(), "1080");
        assert_eq!(map.get("hw.lcd.height").unwrap(), "2400");
        assert_eq!(map.get("hw.lcd.density").unwrap(), "420");
        assert_eq!(map.get("hw.cpu.ncore").unwrap(), "4");
        assert_eq!(map.get("hw.cpu.arch").unwrap(), "x86_64");
        assert_eq!(map.get("hw.audioOutput").unwrap(), "no");
        assert!(!rendered.contains("# comment"));
    }

    #[test]
    fn avd_ini_points_at_avd_directory() {
        let cfg = AvdConfig::from_spec(&spec()).unwrap();
        let ini = cfg.render_avd_ini("/home/u/.android/avd/aemu_test.avd");
        assert!(ini.contains("path=/home/u/.android/avd/aemu_test.avd\n"));
        assert!(ini.contains("path.rel=avd/aemu_test.avd\n"));
        assert!(ini.contains("target=android-34\n"));
    }
}
