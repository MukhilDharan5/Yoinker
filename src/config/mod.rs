//! XDG-compliant configuration management with atomic writes, strict permissions,
//! MAC address validation, and backup recovery.

use crate::error::{Result, YoinkerError};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Current schema version for `config.toml`.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Canonicalize and validate an uppercase Bluetooth MAC address (`AA:BB:CC:DD:EE:FF`).
pub fn normalize_mac(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 6
        || parts
            .iter()
            .any(|p| p.len() != 2 || !p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(YoinkerError::InvalidInput(format!(
            "invalid Bluetooth MAC address '{trimmed}'; expected AA:BB:CC:DD:EE:FF"
        )));
    }
    Ok(parts
        .into_iter()
        .map(|p| p.to_ascii_uppercase())
        .collect::<Vec<_>>()
        .join(":"))
}

/// Validate that a hardware serial or mDNS instance identifier contains only safe characters.
pub fn validate_safe_identifier(value: &str, field: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(YoinkerError::InvalidInput(format!(
            "{field} must be between 1 and 128 characters"
        )));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(YoinkerError::InvalidInput(format!(
            "{field} contains unsupported characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Persistent identity of an authorized Android phone.
/// Never stores transient wireless ADB TCP ports as permanent identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhoneIdentity {
    /// Stable local identifier slug (e.g., "galaxy-m35-5g").
    pub id: String,
    /// Human-friendly device name (e.g., "Galaxy M35 5G").
    pub display_name: String,
    /// Hardware serial from `ro.serialno` / mDNS `serial=` TXT record.
    pub hardware_serial: String,
    /// Persistent mDNS service instance name from TLS pairing (e.g., "adb-RZCX61WGS1X-Ap2Idy").
    pub mdns_service_name: Option<String>,
    /// Android device model (`ro.product.model`, e.g. "SM-M356B").
    pub model: Option<String>,
    /// Phone's Bluetooth adapter MAC address if known.
    pub bluetooth_mac: Option<String>,
}

/// Audio device kind for presentation and profile hints.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioDeviceKind {
    #[default]
    Headphones,
    Earbuds,
    Speaker,
}

/// Configured Bluetooth audio device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfiguredAudioDevice {
    /// Stable local identifier slug (e.g., "airdopes-141").
    pub id: String,
    /// User-facing label (e.g., "Airdopes 141").
    pub name: String,
    /// Canonical uppercase Bluetooth MAC (`DC:AD:CC:AC:AF:7F`).
    pub mac: String,
    /// Device category.
    #[serde(default)]
    pub kind: AudioDeviceKind,
    /// Whether this device supports simultaneous Bluetooth multipoint connections.
    #[serde(default)]
    pub multipoint: bool,
    /// Preferred BlueZ adapter object path or MAC if multiple adapters exist.
    pub preferred_adapter: Option<String>,
}

/// Audio routing behavior during Yoink/Yeet operations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioRoutingConfig {
    /// Whether `yoink` sets the Bluetooth audio sink as the default PipeWire output.
    #[serde(default = "default_true")]
    pub set_default_sink_on_yoink: bool,
    /// Bounded timeout in milliseconds waiting for Bluetooth connection transitions.
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Bounded timeout in milliseconds waiting for PipeWire audio sink registration.
    #[serde(default = "default_audio_timeout_ms")]
    pub audio_wait_timeout_ms: u64,
    /// Attempt rollback to original state if handoff fails mid-flight.
    #[serde(default = "default_true")]
    pub rollback_on_failure: bool,
}

impl Default for AudioRoutingConfig {
    fn default() -> Self {
        Self {
            set_default_sink_on_yoink: true,
            connect_timeout_ms: default_connect_timeout_ms(),
            audio_wait_timeout_ms: default_audio_timeout_ms(),
            rollback_on_failure: true,
        }
    }
}

/// Wireless ADB reconnection and trusted-network policy configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdbPolicyConfig {
    /// Initial backoff delay in milliseconds when reconnecting after failure.
    #[serde(default = "default_initial_backoff_ms")]
    pub initial_backoff_ms: u64,
    /// Maximum exponential backoff delay in milliseconds.
    #[serde(default = "default_max_backoff_ms")]
    pub max_backoff_ms: u64,
    /// Optional explicit allowlist of trusted Wi-Fi SSIDs / NetworkManager connection names.
    /// When non-empty, Yoinker disconnects its ADB transport when off these networks.
    #[serde(default)]
    pub trusted_networks: Vec<String>,
    /// Automatically trigger ADB reconnect on system resume and network changes.
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
}

impl Default for AdbPolicyConfig {
    fn default() -> Self {
        Self {
            initial_backoff_ms: default_initial_backoff_ms(),
            max_backoff_ms: default_max_backoff_ms(),
            trusted_networks: Vec::new(),
            auto_reconnect: true,
        }
    }
}

/// Logging configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoggingConfig {
    /// Log level filter (`error`, `warn`, `info`, `debug`, `trace`).
    #[serde(default = "default_log_level")]
    pub level: String,
    /// Maximum daemon log file size in bytes before rotation.
    #[serde(default = "default_max_log_bytes")]
    pub max_file_bytes: u64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            max_file_bytes: default_max_log_bytes(),
        }
    }
}

/// Autostart preference metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AutostartConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// Root persistent Yoinker configuration stored in `~/.config/yoinker/config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YoinkerConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub selected_phone_id: Option<String>,
    pub selected_device_id: Option<String>,
    pub preferred_adapter: Option<String>,
    #[serde(default)]
    pub phones: Vec<PhoneIdentity>,
    #[serde(default)]
    pub devices: Vec<ConfiguredAudioDevice>,
    #[serde(default)]
    pub audio: AudioRoutingConfig,
    #[serde(default)]
    pub adb: AdbPolicyConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub autostart: AutostartConfig,
}

impl Default for YoinkerConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            selected_phone_id: None,
            selected_device_id: None,
            preferred_adapter: None,
            phones: Vec::new(),
            devices: Vec::new(),
            audio: AudioRoutingConfig::default(),
            adb: AdbPolicyConfig::default(),
            logging: LoggingConfig::default(),
            autostart: AutostartConfig::default(),
        }
    }
}

impl YoinkerConfig {
    /// Find a configured phone by ID, hardware serial, mDNS instance, or display name.
    pub fn resolve_phone(&self, query: Option<&str>) -> Option<&PhoneIdentity> {
        if let Some(q) = query {
            let q_lower = q.trim().to_ascii_lowercase();
            return self.phones.iter().find(|p| {
                p.id.to_ascii_lowercase() == q_lower
                    || p.hardware_serial.to_ascii_lowercase() == q_lower
                    || p.display_name.to_ascii_lowercase() == q_lower
                    || p.mdns_service_name
                        .as_ref()
                        .is_some_and(|m| m.to_ascii_lowercase() == q_lower)
            });
        }
        if let Some(id) = &self.selected_phone_id
            && let Some(p) = self.phones.iter().find(|p| &p.id == id)
        {
            return Some(p);
        }
        self.phones.first()
    }

    /// Find a configured audio device by ID, name (case-insensitive), or MAC address.
    pub fn resolve_device(&self, query: Option<&str>) -> Option<&ConfiguredAudioDevice> {
        if let Some(q) = query {
            let trimmed = q.trim();
            let q_lower = trimmed.to_ascii_lowercase();
            let q_mac = normalize_mac(trimmed).ok();
            return self.devices.iter().find(|d| {
                d.id.to_ascii_lowercase() == q_lower
                    || d.name.to_ascii_lowercase() == q_lower
                    || q_mac.as_ref().is_some_and(|mac| &d.mac == mac)
            });
        }
        if let Some(id) = &self.selected_device_id
            && let Some(d) = self.devices.iter().find(|d| &d.id == id)
        {
            return Some(d);
        }
        self.devices.first()
    }

    /// Insert or update a phone identity while preserving user selection.
    pub fn upsert_phone(&mut self, phone: PhoneIdentity, select: bool) -> Result<()> {
        validate_safe_identifier(&phone.id, "phone.id")?;
        validate_safe_identifier(&phone.hardware_serial, "phone.hardware_serial")?;
        if let Some(existing) = self
            .phones
            .iter_mut()
            .find(|p| p.hardware_serial == phone.hardware_serial || p.id == phone.id)
        {
            *existing = phone.clone();
        } else {
            self.phones.push(phone.clone());
        }
        if select || self.selected_phone_id.is_none() {
            self.selected_phone_id = Some(phone.id);
        }
        Ok(())
    }

    /// Insert or update an audio device by canonical MAC address.
    pub fn upsert_device(&mut self, mut device: ConfiguredAudioDevice, select: bool) -> Result<()> {
        validate_safe_identifier(&device.id, "device.id")?;
        device.mac = normalize_mac(&device.mac)?;
        if let Some(existing) = self
            .devices
            .iter_mut()
            .find(|d| d.mac == device.mac || d.id == device.id)
        {
            *existing = device.clone();
        } else {
            self.devices.push(device.clone());
        }
        if select || self.selected_device_id.is_none() {
            self.selected_device_id = Some(device.id);
        }
        Ok(())
    }
}

/// Resolved filesystem paths for config, persistent state, and runtime IPC socket.
#[derive(Debug, Clone)]
pub struct YoinkerPaths {
    pub config_dir: PathBuf,
    pub config_file: PathBuf,
    pub config_backup_file: PathBuf,
    pub state_dir: PathBuf,
    pub log_file: PathBuf,
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub pid_file: PathBuf,
}

impl YoinkerPaths {
    /// Resolve XDG directories on Linux (or platform-standard equivalents on Windows).
    pub fn from_env() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let non_empty_env = |key: &str| {
                std::env::var_os(key)
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            };
            let home_dir = || {
                non_empty_env("HOME").ok_or_else(|| {
                    YoinkerError::Config("HOME environment variable is unset".into())
                })
            };

            let config_dir = if let Some(dir) = non_empty_env("YOINKER_CONFIG_DIR") {
                dir
            } else {
                let base = match non_empty_env("XDG_CONFIG_HOME") {
                    Some(dir) => dir,
                    None => home_dir()?.join(".config"),
                };
                base.join("yoinker")
            };

            let state_dir = if let Some(dir) = non_empty_env("YOINKER_STATE_DIR") {
                dir
            } else {
                let base = match non_empty_env("XDG_STATE_HOME") {
                    Some(dir) => dir,
                    None => home_dir()?.join(".local/state"),
                };
                base.join("yoinker")
            };

            let runtime_dir = if let Some(dir) = non_empty_env("YOINKER_RUNTIME_DIR") {
                dir
            } else {
                let base = non_empty_env("XDG_RUNTIME_DIR").unwrap_or_else(|| {
                    PathBuf::from(format!("/tmp/yoinker-runtime-{}", current_uid()))
                });
                base.join("yoinker")
            };

            Ok(Self::from_roots(config_dir, state_dir, runtime_dir))
        }
        #[cfg(target_os = "windows")]
        {
            let appdata = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .ok_or_else(|| YoinkerError::Config("APPDATA is unset".into()))?;
            let local_appdata = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| appdata.clone());
            Ok(Self::from_roots(
                appdata.join("yoinker"),
                local_appdata.join("yoinker").join("state"),
                local_appdata.join("yoinker").join("run"),
            ))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"));
            Ok(Self::from_roots(
                home.join(".config/yoinker"),
                home.join(".local/state/yoinker"),
                PathBuf::from("/tmp/yoinker-run"),
            ))
        }
    }

    /// Construct paths from explicit root directories (useful for isolated tests).
    pub fn from_roots(config_dir: PathBuf, state_dir: PathBuf, runtime_dir: PathBuf) -> Self {
        Self {
            config_file: config_dir.join("config.toml"),
            config_backup_file: config_dir.join("config.toml.bak"),
            config_dir,
            log_file: state_dir.join("yoinkerd.log"),
            state_dir,
            socket_path: runtime_dir.join("yoinkerd.sock"),
            pid_file: runtime_dir.join("yoinkerd.pid"),
            runtime_dir,
        }
    }

    /// Ensure directories exist with owner-only `0700` permissions on Unix.
    pub fn ensure_dirs(&self) -> Result<()> {
        ensure_private_dir(&self.config_dir)?;
        ensure_private_dir(&self.state_dir)?;
        ensure_private_dir(&self.runtime_dir)?;
        Ok(())
    }
}

/// Load configuration from disk, recovering from backup if primary file is corrupted.
pub fn load_config(paths: &YoinkerPaths) -> Result<(YoinkerConfig, Option<String>)> {
    if !paths.config_file.exists() {
        if paths.config_backup_file.exists() {
            let cfg = read_and_parse_config(&paths.config_backup_file)?;
            save_config(paths, &cfg)?;
            return Ok((
                cfg,
                Some("primary config missing; restored from backup".to_string()),
            ));
        }
        return Ok((YoinkerConfig::default(), None));
    }

    match read_and_parse_config(&paths.config_file) {
        Ok(cfg) => Ok((cfg, None)),
        Err(primary_err) => {
            if paths.config_backup_file.exists()
                && let Ok(backup_cfg) = read_and_parse_config(&paths.config_backup_file)
            {
                let corrupt_copy = paths.config_dir.join("config.toml.corrupt");
                let _ = fs::copy(&paths.config_file, &corrupt_copy);
                save_config(paths, &backup_cfg)?;
                return Ok((
                    backup_cfg,
                    Some(format!(
                        "primary config corrupted ({primary_err}); recovered from backup"
                    )),
                ));
            }
            Err(primary_err)
        }
    }
}

fn read_and_parse_config(path: &Path) -> Result<YoinkerConfig> {
    ensure_not_symlink(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| YoinkerError::Config(format!("failed to read {}: {e}", path.display())))?;
    let mut cfg: YoinkerConfig = toml::from_str(&raw)
        .map_err(|e| YoinkerError::Config(format!("failed to parse {}: {e}", path.display())))?;
    for dev in &mut cfg.devices {
        dev.mac = normalize_mac(&dev.mac)?;
    }
    Ok(cfg)
}

/// Atomically persist `config.toml` via temp file + `sync_all` + backup + `rename`,
/// enforcing `0600` permissions on Unix.
pub fn save_config(paths: &YoinkerPaths, cfg: &YoinkerConfig) -> Result<()> {
    paths.ensure_dirs()?;
    if paths.config_file.exists() {
        ensure_not_symlink(&paths.config_file)?;
        if let Ok(existing) = fs::read_to_string(&paths.config_file)
            && toml::from_str::<YoinkerConfig>(&existing).is_ok()
        {
            let _ = write_atomic_file(&paths.config_backup_file, existing.as_bytes());
        }
    }
    let serialized = toml::to_string_pretty(cfg)
        .map_err(|e| YoinkerError::Config(format!("failed to serialize config: {e}")))?;
    write_atomic_file(&paths.config_file, serialized.as_bytes())
}

/// Write a file atomically in its parent directory with `0600` mode on Unix.
pub fn write_atomic_file(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| YoinkerError::Config("target path has no parent".into()))?;
    if !parent.exists() {
        ensure_private_dir(parent)?;
    } else {
        ensure_not_symlink(parent)?;
    }
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    let mut file = open_private_new_file(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp_path, target)?;
    set_private_file_perms(target)?;
    Ok(())
}

/// Create a deterministic URL-safe slug ID from a human device name.
pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "device".to_string()
    } else {
        out
    }
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    if path.exists() {
        ensure_not_symlink(path)?;
    } else {
        fs::create_dir_all(path)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_not_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(YoinkerError::Config(format!(
            "refusing to operate on symlink path {}",
            path.display()
        )));
    }
    Ok(())
}

fn open_private_new_file(path: &Path) -> Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}

fn set_private_file_perms(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(unix)]
fn current_uid() -> u32 {
    fs::metadata("/proc/self")
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid()
        })
        .unwrap_or(1000)
}

fn default_true() -> bool {
    true
}
fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}
fn default_connect_timeout_ms() -> u64 {
    12_000
}
fn default_audio_timeout_ms() -> u64 {
    6_000
}
fn default_initial_backoff_ms() -> u64 {
    2_000
}
fn default_max_backoff_ms() -> u64 {
    60_000
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_max_log_bytes() -> u64 {
    2 * 1024 * 1024
}
