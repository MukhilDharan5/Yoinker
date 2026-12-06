//! Persistent wireless ADB manager using the system `adb` binary, `host:track-devices-l`
//! event stream, and Avahi D-Bus / `adb mdns` service discovery.

pub mod protocol;

use crate::config::{PhoneIdentity, slugify, validate_safe_identifier};
use crate::error::{Result, YoinkerError};
use futures_util::StreamExt;
use protocol::{
    AdbConnectionState, AdbDeviceEntry, AdbTransportState, MdnsAdbService,
    extract_serial_from_adb_instance, open_track_devices_stream, parse_adb_devices_list,
    parse_adb_mdns_services, parse_avahi_browse_parsable, parse_avahi_txt, read_adb_smart_packet,
};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::mpsc;
use zbus::MatchRule;
use zbus::message::Type as MessageType;

/// Events emitted by ADB transport and mDNS discovery monitors.
#[derive(Debug, Clone)]
pub enum AdbMonitorEvent {
    DevicesUpdated(Vec<AdbDeviceEntry>),
    TrackStreamEnded(String),
    MdnsServiceChanged {
        service_type: String,
        instance_name: String,
        added: bool,
    },
}

/// Validated `ip:port` or `[ipv6]:port` endpoint.
pub fn validate_endpoint(endpoint: &str) -> Result<String> {
    let trimmed = endpoint.trim();
    let (host, port_str) = trimmed.rsplit_once(':').ok_or_else(|| {
        YoinkerError::InvalidInput(format!("expected <ip>:<port>, got '{trimmed}'"))
    })?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| YoinkerError::InvalidInput(format!("invalid TCP port '{port_str}'")))?;
    if port == 0 {
        return Err(YoinkerError::InvalidInput("TCP port cannot be 0".into()));
    }
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if clean_host.is_empty()
        || !clean_host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '%'))
    {
        return Err(YoinkerError::InvalidInput(format!(
            "invalid host '{clean_host}' in endpoint"
        )));
    }
    Ok(trimmed.to_string())
}

/// Validate a 6-digit wireless ADB pairing code (never logged or stored).
pub fn validate_pairing_code(code: &str) -> Result<String> {
    let trimmed = code.trim();
    if trimmed.len() != 6 || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err(YoinkerError::InvalidInput(
            "wireless ADB pairing code must be 6 digits".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Thin async wrapper around the existing system `adb` binary.
/// Never kills the shared ADB server and always targets specific transports via `-s`.
#[derive(Debug, Clone)]
pub struct AdbClient {
    adb_bin: String,
    server_addr: String,
}

impl Default for AdbClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AdbClient {
    pub fn new() -> Self {
        Self {
            adb_bin: std::env::var("YOINKER_ADB_BIN").unwrap_or_else(|_| "adb".to_string()),
            server_addr: std::env::var("YOINKER_ADB_ADDR")
                .unwrap_or_else(|_| "127.0.0.1:5037".to_string()),
        }
    }

    pub fn server_addr(&self) -> &str {
        &self.server_addr
    }

    pub async fn ensure_server(&self) -> Result<()> {
        let out = self
            .run_raw(&["start-server"], Duration::from_secs(8))
            .await?;
        if !out.status.success() {
            return Err(YoinkerError::Adb(format!(
                "adb start-server failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    pub async fn version(&self) -> Result<String> {
        let out = self.run_raw(&["version"], Duration::from_secs(5)).await?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub async fn list_devices(&self) -> Result<Vec<AdbDeviceEntry>> {
        let out = self
            .run_raw(&["devices", "-l"], Duration::from_secs(5))
            .await?;
        if !out.status.success() {
            return Err(YoinkerError::Adb(format!(
                "adb devices -l failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(parse_adb_devices_list(&String::from_utf8_lossy(
            &out.stdout,
        )))
    }

    /// Pair via TLS wireless debugging without persisting or logging the pairing code.
    /// Returns the discovered `guid` (mDNS instance name, e.g. `adb-RZCX61WGS1X-Ap2Idy`) if reported.
    pub async fn pair(&self, endpoint: &str, pairing_code: &str) -> Result<Option<String>> {
        let endpoint = validate_endpoint(endpoint)?;
        let code = validate_pairing_code(pairing_code)?;
        self.ensure_server().await?;
        let out = self
            .run_raw(&["pair", &endpoint, &code], Duration::from_secs(15))
            .await?;
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if !out.status.success()
            || !combined
                .to_ascii_lowercase()
                .contains("successfully paired")
        {
            return Err(YoinkerError::Adb(format!(
                "adb pair failed for {endpoint}: {}",
                combined.trim()
            )));
        }
        Ok(extract_guid_from_pair_output(&combined))
    }

    pub async fn connect(&self, endpoint: &str) -> Result<String> {
        let endpoint = validate_endpoint(endpoint)?;
        self.ensure_server().await?;
        let out = self
            .run_raw(&["connect", &endpoint], Duration::from_secs(10))
            .await?;
        let text = format!(
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .trim()
        .to_string();
        let lower = text.to_ascii_lowercase();
        if !out.status.success()
            || lower.contains("failed to connect")
            || lower.contains("cannot connect")
            || lower.contains("refused")
        {
            return Err(YoinkerError::PhoneDisconnected(format!(
                "adb connect {endpoint} failed: {text}"
            )));
        }
        Ok(text)
    }

    /// Disconnect a specific `ip:port` wireless transport (never disconnects unrelated phones).
    pub async fn disconnect_endpoint(&self, endpoint: &str) -> Result<()> {
        let endpoint = validate_endpoint(endpoint)?;
        let out = self
            .run_raw(&["disconnect", &endpoint], Duration::from_secs(5))
            .await?;
        if !out.status.success() {
            return Err(YoinkerError::Adb(format!(
                "adb disconnect {endpoint} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Execute a command on an explicitly targeted phone transport (`-s <transport>`).
    pub async fn shell(&self, transport: &str, shell_cmd: &str) -> Result<String> {
        validate_safe_identifier(transport, "adb transport")?;
        let out = self
            .run_raw(
                &["-s", transport, "shell", shell_cmd],
                Duration::from_secs(15),
            )
            .await?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let combined_lower = format!("{stdout}\n{stderr}").to_ascii_lowercase();

        if combined_lower.contains("device unauthorized") {
            return Err(YoinkerError::AdbUnauthorized(format!(
                "ADB authorization revoked or pending on transport '{transport}'"
            )));
        }
        if combined_lower.contains("device offline") || combined_lower.contains("not found") {
            return Err(YoinkerError::PhoneDisconnected(format!(
                "ADB transport '{transport}' is offline or disconnected"
            )));
        }
        if !out.status.success() {
            return Err(YoinkerError::Adb(format!(
                "adb shell failed on '{transport}' (exit {:?}): {}",
                out.status.code(),
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                }
            )));
        }
        Ok(stdout)
    }

    pub async fn push(&self, transport: &str, local: &str, remote: &str) -> Result<()> {
        validate_safe_identifier(transport, "adb transport")?;
        let out = self
            .run_raw(
                &["-s", transport, "push", local, remote],
                Duration::from_secs(15),
            )
            .await?;
        if !out.status.success() {
            return Err(YoinkerError::Adb(format!(
                "adb push failed on '{transport}': {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Query verified phone identity properties over an active `-s <transport>`.
    pub async fn read_phone_identity(&self, transport: &str) -> Result<PhoneIdentity> {
        let raw = self
            .shell(
                transport,
                "getprop ro.serialno; echo '|'; getprop ro.product.model; echo '|'; settings get secure bluetooth_name; echo '|'; settings get secure bluetooth_address",
            )
            .await?;
        let parts: Vec<String> = raw.split('|').map(|s| s.trim().to_string()).collect();
        let serial = parts
            .first()
            .filter(|s| !s.is_empty() && *s != "null")
            .cloned()
            .ok_or_else(|| {
                YoinkerError::Adb(format!(
                    "could not read ro.serialno from transport '{transport}'"
                ))
            })?;
        let model = parts
            .get(1)
            .filter(|s| !s.is_empty() && *s != "null")
            .cloned();
        let bt_name = parts
            .get(2)
            .filter(|s| !s.is_empty() && *s != "null")
            .cloned();
        let bt_mac = parts
            .get(3)
            .filter(|s| !s.is_empty() && *s != "null" && *s != "02:00:00:00:00:00")
            .cloned();
        let display_name = bt_name
            .or_else(|| model.clone())
            .unwrap_or_else(|| serial.clone());
        let mdns_service_name = transport
            .strip_suffix("._adb-tls-connect._tcp")
            .map(ToString::to_string);

        Ok(PhoneIdentity {
            id: slugify(&display_name),
            display_name,
            hardware_serial: serial,
            mdns_service_name,
            model,
            bluetooth_mac: bt_mac,
        })
    }

    async fn run_raw(&self, args: &[&str], timeout: Duration) -> Result<std::process::Output> {
        let mut cmd = Command::new(&self.adb_bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| YoinkerError::Adb(format!("failed to invoke '{}': {e}", self.adb_bin)))?;
        tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                YoinkerError::Adb(format!(
                    "adb {} timed out after {}ms",
                    args.first().copied().unwrap_or(""),
                    timeout.as_millis()
                ))
            })?
            .map_err(YoinkerError::from)
    }
}

fn extract_guid_from_pair_output(output: &str) -> Option<String> {
    let idx = output.find("[guid=")?;
    let rest = &output[idx + 6..];
    let end = rest.find(']')?;
    let guid = rest[..end].trim();
    if guid.is_empty() {
        None
    } else {
        Some(guid.to_string())
    }
}

/// Discover mDNS wireless ADB services via Avahi D-Bus, falling back to `avahi-browse` and `adb mdns`.
pub async fn discover_mdns_services(
    adb: &AdbClient,
    service_type: &str,
) -> Result<Vec<MdnsAdbService>> {
    if let Ok(svcs) = discover_via_avahi_cli(service_type).await
        && !svcs.is_empty()
    {
        return Ok(svcs);
    }
    let out = adb
        .run_raw(&["mdns", "services"], Duration::from_secs(5))
        .await;
    if let Ok(out) = out
        && out.status.success()
    {
        let parsed = parse_adb_mdns_services(&String::from_utf8_lossy(&out.stdout));
        let filtered: Vec<MdnsAdbService> = parsed
            .into_iter()
            .filter(|s| s.service_type == service_type)
            .collect();
        return Ok(filtered);
    }
    Ok(Vec::new())
}

async fn discover_via_avahi_cli(service_type: &str) -> Result<Vec<MdnsAdbService>> {
    let out = tokio::time::timeout(
        Duration::from_secs(4),
        Command::new("avahi-browse")
            .args(["-rtp", service_type])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| YoinkerError::Adb("avahi-browse timed out".into()))??;
    if !out.status.success() {
        return Err(YoinkerError::Adb("avahi-browse failed".into()));
    }
    let all = parse_avahi_browse_parsable(&String::from_utf8_lossy(&out.stdout));
    // Deduplicate by instance_name preferring IPv4 for reliable ADB TLS connection
    let mut best: HashMap<String, MdnsAdbService> = HashMap::new();
    for svc in all {
        let replace = match best.get(&svc.instance_name) {
            None => true,
            Some(existing) => existing.address.contains(':') && !svc.address.contains(':'),
        };
        if replace {
            best.insert(svc.instance_name.clone(), svc);
        }
    }
    Ok(best.into_values().collect())
}

/// Match an active ADB transport to a strictly verified `PhoneIdentity`.
/// Never binds an unknown phone.
pub fn match_transport_for_phone<'a>(
    phone: &PhoneIdentity,
    devices: &'a [AdbDeviceEntry],
    mdns_services: &[MdnsAdbService],
) -> Option<&'a AdbDeviceEntry> {
    // 1. Prefer native TLS mDNS transport matching configured instance or serial
    for d in devices {
        if d.is_mdns_tls()
            && let Some(inst) = d.mdns_instance_name()
            && (phone.mdns_service_name.as_deref() == Some(inst)
                || extract_serial_from_adb_instance(inst).as_deref()
                    == Some(phone.hardware_serial.as_str()))
            && d.state == AdbTransportState::Device
        {
            return Some(d);
        }
    }

    // 2. Match explicit ip:port transport only if its endpoint matches a verified mDNS record for this phone
    let verified_endpoints: Vec<String> = mdns_services
        .iter()
        .filter(|svc| service_matches_phone(svc, phone))
        .map(MdnsAdbService::endpoint)
        .collect();

    for d in devices {
        if verified_endpoints.iter().any(|ep| ep == &d.serial) {
            return Some(d);
        }
    }

    // 3. Fallback to non-connected mDNS TLS transport (offline/unauthorized) for accurate state reporting
    for d in devices {
        if d.is_mdns_tls()
            && let Some(inst) = d.mdns_instance_name()
            && (phone.mdns_service_name.as_deref() == Some(inst)
                || extract_serial_from_adb_instance(inst).as_deref()
                    == Some(phone.hardware_serial.as_str()))
        {
            return Some(d);
        }
    }

    None
}

/// Check whether a discovered mDNS service strictly matches a configured `PhoneIdentity`.
pub fn service_matches_phone(svc: &MdnsAdbService, phone: &PhoneIdentity) -> bool {
    if let Some(serial) = &svc.serial
        && serial == &phone.hardware_serial
    {
        return true;
    }
    if let Some(expected_inst) = &phone.mdns_service_name
        && &svc.instance_name == expected_inst
    {
        return true;
    }
    if let Some(inst_serial) = extract_serial_from_adb_instance(&svc.instance_name)
        && inst_serial == phone.hardware_serial
    {
        return true;
    }
    false
}

/// Derive connection state and optional endpoint for a configured phone.
pub fn evaluate_phone_connection(
    phone: &PhoneIdentity,
    devices: &[AdbDeviceEntry],
    mdns_services: &[MdnsAdbService],
    trusted_network_ok: bool,
) -> (AdbConnectionState, Option<String>, Option<String>) {
    if !trusted_network_ok {
        return (AdbConnectionState::BlockedByNetworkPolicy, None, None);
    }

    let mdns_ep = mdns_services
        .iter()
        .find(|s| service_matches_phone(s, phone))
        .map(MdnsAdbService::endpoint);

    if let Some(entry) = match_transport_for_phone(phone, devices, mdns_services) {
        let conn_state = match entry.state {
            AdbTransportState::Device => AdbConnectionState::Connected,
            AdbTransportState::Offline | AdbTransportState::Connecting => {
                AdbConnectionState::Offline
            }
            AdbTransportState::Unauthorized | AdbTransportState::Authorizing => {
                AdbConnectionState::Unauthorized
            }
            AdbTransportState::Unknown => AdbConnectionState::Disconnected,
        };
        let ep = mdns_ep.or_else(|| {
            if !entry.is_mdns_tls() {
                Some(entry.serial.clone())
            } else {
                None
            }
        });
        return (conn_state, Some(entry.serial.clone()), ep);
    }

    if mdns_ep.is_some() {
        (AdbConnectionState::Disconnected, None, mdns_ep)
    } else {
        (AdbConnectionState::DisabledOrUnreachable, None, None)
    }
}

/// Ensure the configured phone has a live, authorized transport using mDNS discovery + identity checks.
pub async fn ensure_phone_connected(
    adb: &AdbClient,
    phone: &PhoneIdentity,
    trusted_network_ok: bool,
) -> Result<(AdbConnectionState, String, Option<String>)> {
    if !trusted_network_ok {
        return Err(YoinkerError::UntrustedNetwork(
            "current network is not in configured trusted_networks".into(),
        ));
    }

    adb.ensure_server().await?;
    let devices = adb.list_devices().await?;
    let mdns = discover_mdns_services(adb, "_adb-tls-connect._tcp").await?;
    let (state, transport, ep) = evaluate_phone_connection(phone, &devices, &mdns, true);

    if state == AdbConnectionState::Unauthorized {
        return Err(YoinkerError::AdbUnauthorized(format!(
            "wireless ADB authorization for {} ({}) was revoked or requires approval on phone",
            phone.display_name, phone.hardware_serial
        )));
    }
    if state == AdbConnectionState::Connected
        && let Some(t) = transport
    {
        // Double-check hardware serial when transport is an ip:port socket
        if !t.ends_with("._adb-tls-connect._tcp") {
            let actual_serial = adb.shell(&t, "getprop ro.serialno").await?;
            if actual_serial.trim() != phone.hardware_serial {
                return Err(YoinkerError::Adb(format!(
                    "transport {t} serial '{}' did not match expected '{}'",
                    actual_serial.trim(),
                    phone.hardware_serial
                )));
            }
        }
        return Ok((AdbConnectionState::Connected, t, ep));
    }

    // Attempt targeted connect to mDNS-discovered endpoint matching configured phone identity
    let target_svc = mdns
        .iter()
        .find(|s| service_matches_phone(s, phone))
        .ok_or_else(|| {
            YoinkerError::PhoneDisconnected(format!(
                "{} ({}) is not advertising _adb-tls-connect._tcp on the local network; verify Wi-Fi and Wireless debugging",
                phone.display_name, phone.hardware_serial
            ))
        })?;

    let target_ep = target_svc.endpoint();
    adb.connect(&target_ep).await?;

    let updated = adb.list_devices().await?;
    let (new_state, new_transport, new_ep) =
        evaluate_phone_connection(phone, &updated, &mdns, true);
    match new_state {
        AdbConnectionState::Connected => Ok((
            AdbConnectionState::Connected,
            new_transport.unwrap_or_else(|| target_ep.clone()),
            new_ep.or(Some(target_ep)),
        )),
        AdbConnectionState::Unauthorized => Err(YoinkerError::AdbUnauthorized(format!(
            "authorization pending or revoked on {}",
            phone.display_name
        ))),
        _ => Err(YoinkerError::PhoneDisconnected(format!(
            "connected to {target_ep} but transport state is {:?}",
            new_state
        ))),
    }
}

type AvahiResolvedTuple = (
    i32,
    i32,
    String,
    String,
    String,
    String,
    i32,
    String,
    u16,
    Vec<Vec<u8>>,
    u32,
);

/// Resolve TXT from Avahi D-Bus `ResolveService` (unused when CLI suffices, kept for direct D-Bus callers).
#[allow(dead_code)]
pub async fn resolve_avahi_service_dbus(
    conn: &zbus::Connection,
    interface: i32,
    protocol: i32,
    name: &str,
    svc_type: &str,
    domain: &str,
) -> Result<MdnsAdbService> {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.Avahi",
        "/",
        "org.freedesktop.Avahi.Server",
    )
    .await
    .map_err(|e| YoinkerError::Adb(format!("Avahi D-Bus proxy error: {e}")))?;

    let reply: AvahiResolvedTuple = proxy
        .call(
            "ResolveService",
            &(interface, protocol, name, svc_type, domain, -1i32, 0u32),
        )
        .await
        .map_err(|e| YoinkerError::Adb(format!("Avahi ResolveService failed: {e}")))?;

    let txt = parse_avahi_txt(&reply.9);
    let serial = txt
        .get("serial")
        .cloned()
        .or_else(|| extract_serial_from_adb_instance(&reply.2));
    Ok(MdnsAdbService {
        instance_name: reply.2,
        service_type: reply.3,
        hostname: Some(reply.5),
        address: reply.7,
        port: reply.8,
        serial,
        model: txt.get("name").cloned(),
        given_name: txt.get("given_name").cloned(),
        api: txt.get("api").cloned(),
    })
}

/// Spawn zero-polling event monitors for `host:track-devices-l` and Avahi D-Bus `_adb-tls-connect._tcp`.
pub fn spawn_adb_monitors(adb: AdbClient, tx: mpsc::Sender<AdbMonitorEvent>) {
    // 1. ADB server push tracker (`host:track-devices-l`)
    let tx_track = tx.clone();
    let server_addr = adb.server_addr().to_string();
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            let _ = adb.ensure_server().await;
            match open_track_devices_stream(&server_addr).await {
                Ok(mut stream) => {
                    backoff = Duration::from_secs(1);
                    loop {
                        match read_adb_smart_packet(&mut stream).await {
                            Ok(payload) => {
                                let devices = parse_adb_devices_list(&payload);
                                if tx_track
                                    .send(AdbMonitorEvent::DevicesUpdated(devices))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(e) => {
                                let _ = tx_track
                                    .send(AdbMonitorEvent::TrackStreamEnded(e.to_string()))
                                    .await;
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx_track
                        .send(AdbMonitorEvent::TrackStreamEnded(e.to_string()))
                        .await;
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });

    // 2. Avahi D-Bus ServiceBrowser for `_adb-tls-connect._tcp`
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            tracing::warn!("system D-Bus unavailable; Avahi mDNS watcher disabled");
            return;
        };
        let Ok(server_proxy) = zbus::Proxy::new(
            &conn,
            "org.freedesktop.Avahi",
            "/",
            "org.freedesktop.Avahi.Server",
        )
        .await
        else {
            return;
        };
        let browser_path: std::result::Result<zbus::zvariant::OwnedObjectPath, _> = server_proxy
            .call(
                "ServiceBrowserNew",
                &(-1i32, -1i32, "_adb-tls-connect._tcp", "local", 0u32),
            )
            .await;
        let Ok(browser_path) = browser_path else {
            tracing::warn!("Avahi ServiceBrowserNew failed");
            return;
        };

        let Ok(rule) = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.Avahi")
            .and_then(|b| b.path(browser_path.as_str()))
            .and_then(|b| b.interface("org.freedesktop.Avahi.ServiceBrowser"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &conn, Some(32)).await
        else {
            return;
        };
        while let Some(msg) = stream.next().await {
            if let Ok(msg) = msg {
                let member = msg.header().member().map(|m| m.as_str().to_string());
                if let Some(member) = member
                    && (member == "ItemNew" || member == "ItemRemove")
                    && let Ok((_, _, name, svc_type, _, _)) =
                        msg.body()
                            .deserialize::<(i32, i32, String, String, String, u32)>()
                    && tx
                        .send(AdbMonitorEvent::MdnsServiceChanged {
                            service_type: svc_type,
                            instance_name: name,
                            added: member == "ItemNew",
                        })
                        .await
                        .is_err()
                {
                    break;
                }
            }
        }
    });
}
