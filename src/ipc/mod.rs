//! Local Unix domain socket IPC protocol with strict permissions (`0600`)
//! and `SO_PEERCRED` peer UID verification.

use crate::adb::protocol::{AdbConnectionState, MdnsAdbService};
use crate::android::{AndroidBluetoothSnapshot, AndroidCapabilities};
use crate::audio::HostAudioSnapshot;
use crate::bluetooth::HostBluetoothSnapshot;
use crate::config::{AudioDeviceKind, ConfiguredAudioDevice, PhoneIdentity, YoinkerPaths};
use crate::error::{Result, YoinkerError};
use crate::handoff::{AudioLocation, HandoffPhase, HandoffReport};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// Maximum size of one JSON-line IPC message (64 KiB) to prevent memory exhaustion.
pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;

/// Strictly scoped IPC requests exposed by `yoinkerd`.
/// Does NOT expose arbitrary ADB command execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    GetStatus {
        #[serde(default)]
        refresh: bool,
    },
    SubscribeEvents,
    Yoink {
        device: Option<String>,
    },
    Yeet {
        device: Option<String>,
    },
    Toggle {
        device: Option<String>,
    },
    ConnectPhone {
        phone: Option<String>,
    },
    DisconnectPhone,
    ReconnectPhone,
    PairPhone {
        endpoint: Option<String>,
        pairing_code: String,
    },
    ListPhones,
    SelectPhone {
        query: String,
    },
    ListDevices,
    SelectDevice {
        query: String,
    },
    RegisterDevice {
        name: String,
        mac: String,
        #[serde(default)]
        kind: AudioDeviceKind,
        #[serde(default)]
        multipoint: bool,
        #[serde(default)]
        select: bool,
    },
    ReloadConfig,
    GetLogs {
        #[serde(default = "default_log_limit")]
        limit: usize,
    },
    Doctor,
    Shutdown,
}

fn default_log_limit() -> usize {
    50
}

/// Complete daemon status snapshot returned by `status`, `watch`, and `tui`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonStatusSnapshot {
    pub daemon_running: bool,
    pub daemon_pid: u32,
    pub uptime_secs: u64,
    pub selected_phone: Option<PhoneIdentity>,
    pub adb_state: AdbConnectionState,
    pub adb_transport: Option<String>,
    pub phone_endpoint: Option<String>,
    pub network_trusted: bool,
    pub active_networks: Vec<String>,
    pub android_capabilities: Option<AndroidCapabilities>,
    pub android_bluetooth: Option<AndroidBluetoothSnapshot>,
    pub host_bluetooth: HostBluetoothSnapshot,
    pub host_audio: HostAudioSnapshot,
    pub selected_device: Option<ConfiguredAudioDevice>,
    pub selected_device_location: AudioLocation,
    pub handoff_phase: HandoffPhase,
    pub last_handoff: Option<HandoffReport>,
    pub recent_errors: Vec<String>,
}

/// Diagnostic check row returned by `yoinker doctor`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
    pub mdns_services: Vec<MdnsAdbService>,
    pub overall_ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Typed IPC response payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        version: String,
        pid: u32,
    },
    Status(Box<DaemonStatusSnapshot>),
    Handoff(Box<HandoffReport>),
    Phones {
        selected_id: Option<String>,
        phones: Vec<PhoneIdentity>,
    },
    Devices {
        selected_id: Option<String>,
        devices: Vec<ConfiguredAudioDevice>,
        android: Option<AndroidBluetoothSnapshot>,
        host: HostBluetoothSnapshot,
    },
    Paired(PhoneIdentity),
    Logs {
        lines: Vec<String>,
    },
    Doctor(Box<DoctorReport>),
    Ack {
        message: String,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Event emitted to subscribed `watch` and `tui` clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    StatusUpdated(Box<DaemonStatusSnapshot>),
    HandoffPhaseChanged { phase: HandoffPhase },
    LogLine { line: String },
    DaemonStopping,
}

/// Bind the Unix domain socket safely with `0700` parent directory and `0600` socket perms.
pub fn bind_private_unix_socket(socket_path: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket_path.parent() {
        if parent.exists() {
            let meta = fs::symlink_metadata(parent)?;
            if meta.file_type().is_symlink() {
                return Err(YoinkerError::Ipc(format!(
                    "refusing to bind inside symlink directory {}",
                    parent.display()
                )));
            }
        } else {
            fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
    }

    if let Ok(meta) = fs::symlink_metadata(socket_path) {
        if meta.file_type().is_symlink() {
            return Err(YoinkerError::Ipc(format!(
                "refusing to unlink symlink socket {}",
                socket_path.display()
            )));
        }
        let _ = fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path).map_err(|e| {
        YoinkerError::Ipc(format!(
            "failed to bind Unix socket {}: {e}",
            socket_path.display()
        ))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(listener)
}

/// Verify that a connected Unix socket peer belongs to the same UID as `yoinkerd`.
pub fn verify_peer_uid(stream: &UnixStream) -> Result<u32> {
    #[cfg(unix)]
    {
        let cred = stream
            .peer_cred()
            .map_err(|e| YoinkerError::Ipc(format!("failed to read peer credentials: {e}")))?;
        let my_uid = current_uid();
        if cred.uid() != my_uid {
            return Err(YoinkerError::Ipc(format!(
                "rejected IPC client with unauthorized UID {} (expected {my_uid})",
                cred.uid()
            )));
        }
        Ok(cred.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = stream;
        Ok(0)
    }
}

/// Read one bounded JSON-line from an IPC socket reader.
pub async fn read_ipc_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<String>> {
    let mut buf = Vec::with_capacity(512);
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_IPC_LINE_BYTES {
                return Err(YoinkerError::Ipc("IPC frame exceeded 64 KiB limit".into()));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if buf.len() + len > MAX_IPC_LINE_BYTES {
            return Err(YoinkerError::Ipc("IPC frame exceeded 64 KiB limit".into()));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    let text = String::from_utf8(buf)
        .map_err(|e| YoinkerError::Ipc(format!("invalid UTF-8 in IPC frame: {e}")))?;
    Ok(Some(text))
}

/// Send one JSON request to `yoinkerd` and await one JSON response.
pub async fn send_ipc_request(paths: &YoinkerPaths, req: &IpcRequest) -> Result<IpcResponse> {
    let mut stream = UnixStream::connect(&paths.socket_path).await.map_err(|e| {
        YoinkerError::DaemonUnavailable(format!(
            "could not connect to yoinkerd at {} ({e}); start it with 'yoinker daemon start'",
            paths.socket_path.display()
        ))
    })?;
    let payload = serde_json::to_string(req)
        .map_err(|e| YoinkerError::Ipc(format!("failed to serialize request: {e}")))?;
    stream.write_all(payload.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let line = read_ipc_line(&mut reader)
        .await?
        .ok_or_else(|| YoinkerError::Ipc("daemon closed IPC socket without responding".into()))?;
    serde_json::from_str::<IpcResponse>(&line)
        .map_err(|e| YoinkerError::Ipc(format!("invalid IPC response JSON: {e}")))
}

/// Open a streaming IPC event subscription (`SubscribeEvents`).
pub async fn subscribe_ipc_events(paths: &YoinkerPaths) -> Result<BufReader<UnixStream>> {
    let mut stream = UnixStream::connect(&paths.socket_path).await.map_err(|e| {
        YoinkerError::DaemonUnavailable(format!(
            "could not connect to yoinkerd at {} ({e}); start it with 'yoinker daemon start'",
            paths.socket_path.display()
        ))
    })?;
    let payload = serde_json::to_string(&IpcRequest::SubscribeEvents)
        .map_err(|e| YoinkerError::Ipc(format!("failed to serialize subscribe request: {e}")))?;
    stream.write_all(payload.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;
    Ok(BufReader::new(stream))
}

#[cfg(unix)]
fn current_uid() -> u32 {
    fs::metadata("/proc/self")
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid()
        })
        .unwrap_or(0)
}
