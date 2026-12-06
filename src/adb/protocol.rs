//! Pure parsers and smart-socket (`127.0.0.1:5037`) wire protocol for ADB and mDNS.

use crate::error::{Result, YoinkerError};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// State of an ADB transport reported by the ADB daemon.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdbTransportState {
    Device,
    Offline,
    Unauthorized,
    Authorizing,
    Connecting,
    Unknown,
}

impl AdbTransportState {
    pub fn parse(token: &str) -> Self {
        match token.trim() {
            "device" => Self::Device,
            "offline" => Self::Offline,
            "unauthorized" => Self::Unauthorized,
            "authorizing" => Self::Authorizing,
            "connecting" => Self::Connecting,
            _ => Self::Unknown,
        }
    }
}

/// High-level connection state for the configured phone.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AdbConnectionState {
    Connected,
    Offline,
    Unauthorized,
    #[default]
    Disconnected,
    DisabledOrUnreachable,
    BlockedByNetworkPolicy,
}

/// Single entry from `adb devices -l` / `host:track-devices-l`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdbDeviceEntry {
    pub serial: String,
    pub state: AdbTransportState,
    pub product: Option<String>,
    pub model: Option<String>,
    pub device: Option<String>,
    pub transport_id: Option<String>,
}

impl AdbDeviceEntry {
    pub fn is_mdns_tls(&self) -> bool {
        self.serial.ends_with("._adb-tls-connect._tcp")
    }

    pub fn mdns_instance_name(&self) -> Option<&str> {
        self.serial.strip_suffix("._adb-tls-connect._tcp")
    }
}

/// Discovered wireless debugging service via mDNS (`_adb-tls-connect._tcp` or `_adb-tls-pairing._tcp`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MdnsAdbService {
    pub instance_name: String,
    pub service_type: String,
    pub hostname: Option<String>,
    pub address: String,
    pub port: u16,
    pub serial: Option<String>,
    pub model: Option<String>,
    pub given_name: Option<String>,
    pub api: Option<String>,
}

impl MdnsAdbService {
    pub fn endpoint(&self) -> String {
        if self.address.contains(':') && !self.address.starts_with('[') {
            format!("[{}]:{}", self.address, self.port)
        } else {
            format!("{}:{}", self.address, self.port)
        }
    }
}

/// Parse lines from `adb devices -l` or `host:track-devices-l`.
pub fn parse_adb_devices_list(raw: &str) -> Vec<AdbDeviceEntry> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            continue;
        }
        let mut tokens = trimmed.split_whitespace();
        let Some(serial) = tokens.next() else {
            continue;
        };
        let Some(state_tok) = tokens.next() else {
            continue;
        };
        let state = AdbTransportState::parse(state_tok);
        let mut product = None;
        let mut model = None;
        let mut device = None;
        let mut transport_id = None;
        for kv in tokens {
            if let Some((k, v)) = kv.split_once(':') {
                match k {
                    "product" => product = Some(v.to_string()),
                    "model" => model = Some(v.to_string()),
                    "device" => device = Some(v.to_string()),
                    "transport_id" => transport_id = Some(v.to_string()),
                    _ => {}
                }
            }
        }
        entries.push(AdbDeviceEntry {
            serial: serial.to_string(),
            state,
            product,
            model,
            device,
            transport_id,
        });
    }
    entries
}

/// Parse Avahi TXT byte arrays (`Vec<Vec<u8>>`) into a key-value map.
pub fn parse_avahi_txt(txt: &[Vec<u8>]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in txt {
        let s = String::from_utf8_lossy(entry);
        if let Some((k, v)) = s.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

/// Parse `avahi-browse -rtp` lines (`=` resolved rows) into `MdnsAdbService` records.
pub fn parse_avahi_browse_parsable(raw: &str) -> Vec<MdnsAdbService> {
    let mut services = Vec::new();
    for line in raw.lines() {
        if !line.starts_with("=;") {
            continue;
        }
        let cols: Vec<&str> = line.split(';').collect();
        if cols.len() < 9 {
            continue;
        }
        let instance_name = cols[3].to_string();
        let service_type = cols[4].to_string();
        let hostname = if cols[6].is_empty() {
            None
        } else {
            Some(cols[6].to_string())
        };
        let address = cols[7].to_string();
        let Ok(port) = cols[8].parse::<u16>() else {
            continue;
        };
        let txt_raw = cols.get(9).copied().unwrap_or("");
        let mut txt = HashMap::new();
        for segment in txt_raw.split("\" \"") {
            let clean = segment.trim().trim_matches('"');
            if let Some((k, v)) = clean.split_once('=') {
                txt.insert(k.to_string(), v.to_string());
            }
        }
        let serial = txt
            .get("serial")
            .cloned()
            .or_else(|| extract_serial_from_adb_instance(&instance_name));
        services.push(MdnsAdbService {
            instance_name,
            service_type,
            hostname,
            address,
            port,
            serial,
            model: txt.get("name").cloned(),
            given_name: txt.get("given_name").cloned(),
            api: txt.get("api").cloned(),
        });
    }
    services
}

/// Parse `adb mdns services` output as secondary fallback.
pub fn parse_adb_mdns_services(raw: &str) -> Vec<MdnsAdbService> {
    let mut services = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of discovered") {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let instance_name = cols[0].to_string();
        let service_type = cols[1].to_string();
        let endpoint = cols[2];
        if let Some((addr, port_str)) = endpoint.rsplit_once(':')
            && let Ok(port) = port_str.parse::<u16>()
        {
            let clean_addr = addr
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            services.push(MdnsAdbService {
                serial: extract_serial_from_adb_instance(&instance_name),
                instance_name,
                service_type,
                hostname: None,
                address: clean_addr,
                port,
                model: None,
                given_name: None,
                api: None,
            });
        }
    }
    services
}

/// Extract hardware serial from standard Android mDNS instance name `adb-<SERIAL>-<suffix>`.
pub fn extract_serial_from_adb_instance(instance: &str) -> Option<String> {
    let rest = instance.strip_prefix("adb-")?;
    let (serial, _) = rest.rsplit_once('-')?;
    if serial.is_empty() {
        None
    } else {
        Some(serial.to_string())
    }
}

/// Read one smart-socket length-prefixed payload from an open `host:track-devices-l` stream.
pub async fn read_adb_smart_packet(stream: &mut TcpStream) -> Result<String> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len_str = std::str::from_utf8(&len_buf)
        .map_err(|e| YoinkerError::Adb(format!("invalid ADB packet length header: {e}")))?;
    let len = usize::from_str_radix(len_str, 16)
        .map_err(|e| YoinkerError::Adb(format!("invalid hex ADB length '{len_str}': {e}")))?;
    if len > 1024 * 1024 {
        return Err(YoinkerError::Adb(format!(
            "oversized ADB track-devices payload: {len} bytes"
        )));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Connect to the shared ADB server (`127.0.0.1:5037`) and subscribe to `host:track-devices-l`.
pub async fn open_track_devices_stream(addr: &str) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(addr).await?;
    let cmd = b"host:track-devices-l";
    let header = format!("{:04x}", cmd.len());
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(cmd).await?;
    let mut status = [0u8; 4];
    stream.read_exact(&mut status).await?;
    if &status != b"OKAY" {
        return Err(YoinkerError::Adb(format!(
            "ADB host:track-devices-l rejected with status {:?}",
            String::from_utf8_lossy(&status)
        )));
    }
    Ok(stream)
}
