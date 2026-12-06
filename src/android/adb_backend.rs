//! ADB-backed Android Bluetooth controller:
//! - Probes actual device permissions, shell commands, and `app_process` bridge support.
//! - Uses `YoinkerBtBridge` (under `uid=2000` shell permissions, no APK/root) for per-device
//!   `BluetoothDevice.connect()`, `BluetoothDevice.disconnect()`, `BluetoothAdapter.setActiveDevice()`,
//!   and unmasked bonded/active device status.
//! - Cross-checks `dumpsys bluetooth_manager` for A2DP/HFP/LE-Audio profile states.
//! - Never treats shell exit code 0 alone as proof of handoff; always verifies resulting state.

use super::bridge_dex::{
    BRIDGE_DEX_BYTES, describe_bt_status_code, parse_bridge_active_rc, parse_bridge_rc,
    parse_bridge_status, remote_dex_path,
};
use super::{
    ActiveDeviceTarget, AndroidBluetoothController, AndroidBluetoothSnapshot, AndroidCapabilities,
    AndroidControlOutcome, AndroidDeviceState, AndroidFuture,
};
use crate::adb::AdbClient;
use crate::config::normalize_mac;
use crate::error::{Result, YoinkerError};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct AdbAndroidBackend {
    adb: AdbClient,
}

impl AdbAndroidBackend {
    pub fn new(adb: AdbClient) -> Self {
        Self { adb }
    }

    async fn ensure_bridge_staged(&self, transport: &str) -> Result<String> {
        let remote = remote_dex_path();
        let expected_len = BRIDGE_DEX_BYTES.len();
        let check_cmd = format!(
            "[ -f '{remote}' ] && [ \"$(wc -c < '{remote}')\" = '{expected_len}' ] && echo OK || echo MISSING"
        );
        let out = self.adb.shell(transport, &check_cmd).await?;
        if out.trim() == "OK" {
            return Ok(remote);
        }

        let staging_dir =
            std::env::temp_dir().join(format!("yoinker-stage-{}", std::process::id()));
        let staging = staging_dir.join(format!("bridge-{expected_len}.dex"));
        crate::config::write_atomic_file(&staging, BRIDGE_DEX_BYTES)?;
        let push_res = self
            .adb
            .push(transport, &staging.to_string_lossy(), &remote)
            .await;
        let _ = std::fs::remove_dir_all(&staging_dir);
        push_res?;
        let _ = self
            .adb
            .shell(transport, &format!("chmod 0644 '{remote}'"))
            .await;
        Ok(remote)
    }

    async fn run_bridge(&self, transport: &str, args: &[&str]) -> Result<String> {
        let remote = self.ensure_bridge_staged(transport).await?;
        let mut escaped_args = Vec::with_capacity(args.len());
        for arg in args {
            if !arg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
            {
                return Err(YoinkerError::InvalidInput(format!(
                    "unsafe Android bridge argument '{arg}'"
                )));
            }
            escaped_args.push((*arg).to_string());
        }
        let cmd = format!(
            "CLASSPATH='{remote}' app_process /system/bin YoinkerBtBridge {}",
            escaped_args.join(" ")
        );
        self.adb.shell(transport, &cmd).await
    }

    async fn snapshot_via_bridge_and_dumpsys(
        &self,
        transport: &str,
    ) -> Result<AndroidBluetoothSnapshot> {
        let bridge_raw = self.run_bridge(transport, &["status"]).await?;
        let bridge = parse_bridge_status(&bridge_raw)?;
        let dumpsys_raw = self
            .adb
            .shell(transport, "dumpsys bluetooth_manager")
            .await
            .unwrap_or_default();
        let profile_map = parse_dumpsys_profile_states(&dumpsys_raw);
        let adapter_mac = parse_dumpsys_adapter_mac(&dumpsys_raw);

        let a2dp_active: HashSet<&str> = bridge.active_a2dp.iter().map(String::as_str).collect();
        let hfp_active: HashSet<&str> = bridge.active_hfp.iter().map(String::as_str).collect();
        let lea_active: HashSet<&str> = bridge.active_le_audio.iter().map(String::as_str).collect();

        let devices = bridge
            .devices
            .into_iter()
            .map(|row| {
                let suffix = mac_tail4(&row.mac);
                let prof = suffix.and_then(|s| profile_map.get(&s));
                let a2dp_conn = prof.is_some_and(|p| p.a2dp_connected)
                    || a2dp_active.contains(row.mac.as_str());
                let hfp_conn =
                    prof.is_some_and(|p| p.hfp_connected) || hfp_active.contains(row.mac.as_str());
                let lea_conn = prof.is_some_and(|p| p.le_audio_connected)
                    || lea_active.contains(row.mac.as_str());
                AndroidDeviceState {
                    active_audio: a2dp_active.contains(row.mac.as_str())
                        || lea_active.contains(row.mac.as_str()),
                    active_call: hfp_active.contains(row.mac.as_str()),
                    mac: row.mac,
                    name: row.name,
                    bonded: row.bond_state == 12,
                    connected: row.connected || a2dp_conn || hfp_conn || lea_conn,
                    a2dp_connected: a2dp_conn,
                    hfp_connected: hfp_conn,
                    le_audio_connected: lea_conn,
                }
            })
            .collect();

        Ok(AndroidBluetoothSnapshot {
            adapter_enabled: bridge.adapter_state == 12,
            adapter_name: bridge.adapter_name,
            adapter_mac,
            devices,
        })
    }
}

impl AndroidBluetoothController for AdbAndroidBackend {
    fn probe_capabilities(
        &self,
        transport: &str,
    ) -> AndroidFuture<'_, Result<AndroidCapabilities>> {
        let transport = transport.to_string();
        Box::pin(async move {
            let props = self
                .adb
                .shell(
                    &transport,
                    "getprop ro.build.version.release; echo '|'; getprop ro.build.version.sdk; echo '|'; getprop ro.build.version.oneui",
                )
                .await?;
            let mut p_iter = props.split('|').map(|s| s.trim().to_string());
            let android_release = p_iter
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into());
            let sdk_int = p_iter
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let oneui_version = p_iter.next().filter(|s| !s.is_empty());

            let cmd_help = self
                .adb
                .shell(&transport, "cmd bluetooth_manager help 2>&1 || true")
                .await
                .unwrap_or_default();
            let cmd_bluetooth_manager_commands = parse_cmd_bt_help(&cmd_help);

            let perms_raw = self
                .adb
                .shell(
                    &transport,
                    "dumpsys package com.android.shell | grep -E 'BLUETOOTH_CONNECT|BLUETOOTH_PRIVILEGED' || true",
                )
                .await
                .unwrap_or_default();
            let shell_has_bluetooth_connect =
                perms_raw.contains("android.permission.BLUETOOTH_CONNECT: granted=true");
            let shell_has_bluetooth_privileged =
                perms_raw.contains("android.permission.BLUETOOTH_PRIVILEGED: granted=true");

            let mut limitation_reason = None;
            let mut app_process_bridge_available = false;
            let mut can_query_devices = false;

            match self.run_bridge(&transport, &["probe"]).await {
                Ok(out) => match parse_bridge_status(&out) {
                    Ok(_) => {
                        app_process_bridge_available = true;
                        can_query_devices = true;
                    }
                    Err(e) => {
                        limitation_reason = Some(format!("app_process probe failed: {e}"));
                    }
                },
                Err(e) => {
                    limitation_reason = Some(format!("app_process unavailable: {e}"));
                }
            }

            if !shell_has_bluetooth_connect || !shell_has_bluetooth_privileged {
                let missing = match (shell_has_bluetooth_connect, shell_has_bluetooth_privileged) {
                    (false, false) => "BLUETOOTH_CONNECT and BLUETOOTH_PRIVILEGED",
                    (false, true) => "BLUETOOTH_CONNECT",
                    (true, false) => "BLUETOOTH_PRIVILEGED",
                    _ => "",
                };
                limitation_reason = Some(format!(
                    "ADB shell (uid 2000) lacks granted {missing} on this Android/OEM build"
                ));
            }

            if !can_query_devices
                && self
                    .adb
                    .shell(&transport, "dumpsys bluetooth_manager | head -n 5")
                    .await
                    .is_ok()
            {
                can_query_devices = true;
            }

            let can_per_device = app_process_bridge_available
                && shell_has_bluetooth_connect
                && shell_has_bluetooth_privileged
                && sdk_int >= 31;

            if !can_per_device && limitation_reason.is_none() {
                limitation_reason = Some(format!(
                    "per-device Bluetooth connect/disconnect requires Android 12+ (SDK 31+, detected SDK {sdk_int})"
                ));
            }

            Ok(AndroidCapabilities {
                android_release,
                sdk_int,
                oneui_version,
                shell_has_bluetooth_connect,
                shell_has_bluetooth_privileged,
                cmd_bluetooth_manager_commands,
                app_process_bridge_available,
                can_query_devices,
                can_connect_device: can_per_device,
                can_disconnect_device: can_per_device,
                can_set_active_device: can_per_device,
                limitation_reason,
            })
        })
    }

    fn query_bluetooth_state(
        &self,
        transport: &str,
    ) -> AndroidFuture<'_, Result<AndroidBluetoothSnapshot>> {
        let transport = transport.to_string();
        Box::pin(async move {
            match self.snapshot_via_bridge_and_dumpsys(&transport).await {
                Ok(snap) => Ok(snap),
                Err(bridge_err) => {
                    let dumpsys = self
                        .adb
                        .shell(&transport, "dumpsys bluetooth_manager")
                        .await
                        .map_err(|_| bridge_err)?;
                    Ok(parse_dumpsys_only_snapshot(&dumpsys))
                }
            }
        })
    }

    fn connect_device(
        &self,
        transport: &str,
        mac: &str,
        timeout_ms: u64,
    ) -> AndroidFuture<'_, Result<AndroidControlOutcome>> {
        let transport = transport.to_string();
        let mac = mac.to_string();
        Box::pin(async move {
            let mac = normalize_mac(&mac)?;
            let before = self.snapshot_via_bridge_and_dumpsys(&transport).await?;
            if !before.adapter_enabled {
                return Err(YoinkerError::Bluetooth(
                    "Android Bluetooth adapter is disabled".into(),
                ));
            }
            let target_dev = before.find_device(&mac).ok_or_else(|| {
                YoinkerError::InvalidInput(format!(
                    "device {mac} is not paired/bonded on Android phone"
                ))
            })?;
            if target_dev.connected && (target_dev.a2dp_connected || target_dev.le_audio_connected)
            {
                return Ok(AndroidControlOutcome {
                    status_code: 0,
                    status_label: "ALREADY_CONNECTED".into(),
                    verified: true,
                    unrelated_devices_preserved: true,
                });
            }

            let unrelated_before: HashMap<String, bool> = before
                .devices
                .iter()
                .filter(|d| d.mac != mac)
                .map(|d| (d.mac.clone(), d.connected))
                .collect();

            let raw = self.run_bridge(&transport, &["connect", &mac]).await?;
            let rc = parse_bridge_rc(&raw)?;
            let label = describe_bt_status_code(rc).to_string();

            if rc == 6 || rc == 2 || rc == 401 {
                return Err(YoinkerError::AndroidUnsupported(format!(
                    "Android rejected BluetoothDevice.connect() with {label} ({rc})"
                )));
            }
            if rc != 0 && rc != 26 && rc != 1116 {
                return Err(YoinkerError::HandoffFailed(format!(
                    "Android BluetoothDevice.connect({mac}) returned {label} ({rc})"
                )));
            }

            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(2000));
            let mut verified = false;
            let mut unrelated_ok = true;

            while Instant::now() < deadline {
                let after = self.snapshot_via_bridge_and_dumpsys(&transport).await?;
                if let Some(dev) = after.find_device(&mac)
                    && dev.connected
                {
                    verified = true;
                    unrelated_ok = after
                        .devices
                        .iter()
                        .filter(|d| d.mac != mac)
                        .all(|d| unrelated_before.get(&d.mac) == Some(&d.connected));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }

            if !verified {
                return Err(YoinkerError::HandoffFailed(format!(
                    "Android BluetoothDevice.connect({mac}) returned {label} ({rc}) but device did not transition to connected within {timeout_ms}ms"
                )));
            }

            Ok(AndroidControlOutcome {
                status_code: rc,
                status_label: label,
                verified,
                unrelated_devices_preserved: unrelated_ok,
            })
        })
    }

    fn disconnect_device(
        &self,
        transport: &str,
        mac: &str,
        timeout_ms: u64,
    ) -> AndroidFuture<'_, Result<AndroidControlOutcome>> {
        let transport = transport.to_string();
        let mac = mac.to_string();
        Box::pin(async move {
            let mac = normalize_mac(&mac)?;
            let before = self.snapshot_via_bridge_and_dumpsys(&transport).await?;
            if let Some(dev) = before.find_device(&mac)
                && !dev.connected
            {
                return Ok(AndroidControlOutcome {
                    status_code: 0,
                    status_label: "ALREADY_DISCONNECTED".into(),
                    verified: true,
                    unrelated_devices_preserved: true,
                });
            }

            let unrelated_before: HashMap<String, bool> = before
                .devices
                .iter()
                .filter(|d| d.mac != mac)
                .map(|d| (d.mac.clone(), d.connected))
                .collect();

            let raw = self.run_bridge(&transport, &["disconnect", &mac]).await?;
            let rc = parse_bridge_rc(&raw)?;
            let label = describe_bt_status_code(rc).to_string();

            if rc == 6 || rc == 2 || rc == 401 {
                return Err(YoinkerError::AndroidUnsupported(format!(
                    "Android rejected BluetoothDevice.disconnect() with {label} ({rc})"
                )));
            }
            if rc != 0 && rc != 26 && rc != 1117 {
                return Err(YoinkerError::HandoffFailed(format!(
                    "Android BluetoothDevice.disconnect({mac}) returned {label} ({rc})"
                )));
            }

            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(2000));
            let mut verified = false;
            let mut unrelated_ok = true;

            while Instant::now() < deadline {
                let after = self.snapshot_via_bridge_and_dumpsys(&transport).await?;
                if let Some(dev) = after.find_device(&mac)
                    && !dev.connected
                    && !dev.a2dp_connected
                    && !dev.hfp_connected
                    && !dev.le_audio_connected
                {
                    verified = true;
                    unrelated_ok = after
                        .devices
                        .iter()
                        .filter(|d| d.mac != mac)
                        .all(|d| unrelated_before.get(&d.mac) == Some(&d.connected));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }

            if !verified {
                return Err(YoinkerError::HandoffFailed(format!(
                    "Android BluetoothDevice.disconnect({mac}) returned {label} ({rc}) but device remained connected after {timeout_ms}ms"
                )));
            }

            Ok(AndroidControlOutcome {
                status_code: rc,
                status_label: label,
                verified,
                unrelated_devices_preserved: unrelated_ok,
            })
        })
    }

    fn set_active_device(
        &self,
        transport: &str,
        mac: &str,
        target: ActiveDeviceTarget,
    ) -> AndroidFuture<'_, Result<bool>> {
        let transport = transport.to_string();
        let mac = mac.to_string();
        Box::pin(async move {
            let mac = normalize_mac(&mac)?;
            let mask_str = (target as i32).to_string();
            let raw = self
                .run_bridge(&transport, &["set-active", &mac, &mask_str])
                .await?;
            let ok = parse_bridge_active_rc(&raw)?;
            if ok {
                let snap = self.snapshot_via_bridge_and_dumpsys(&transport).await?;
                if let Some(d) = snap.find_device(&mac) {
                    return Ok(d.active_audio || d.active_call);
                }
            }
            Ok(ok)
        })
    }
}

#[derive(Debug, Default)]
struct DumpsysProfileState {
    a2dp_connected: bool,
    hfp_connected: bool,
    le_audio_connected: bool,
}

fn mac_tail4(mac: &str) -> Option<String> {
    let parts: Vec<&str> = mac.split(':').collect();
    if parts.len() == 6 {
        Some(format!("{}:{}", parts[4], parts[5]).to_ascii_uppercase())
    } else {
        None
    }
}

fn extract_tail4_from_masked(token: &str) -> Option<String> {
    let b = token.as_bytes();
    if b.len() < 17 {
        return None;
    }
    if b[2] == b':' && b[5] == b':' && b[8] == b':' && b[11] == b':' && b[14] == b':' {
        let p4 = &token[12..14];
        let p5 = &token[15..17];
        if p4.chars().all(|c| c.is_ascii_hexdigit()) && p5.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(format!("{p4}:{p5}").to_ascii_uppercase());
        }
    }
    None
}

/// Parse A2dpService / HeadsetService / LeAudioService state machines from `dumpsys bluetooth_manager`.
fn parse_dumpsys_profile_states(dumpsys: &str) -> HashMap<String, DumpsysProfileState> {
    let mut map: HashMap<String, DumpsysProfileState> = HashMap::new();
    let mut current_profile: Option<&str> = None;
    let mut current_tail: Option<String> = None;

    for line in dumpsys.lines() {
        let trimmed = line.trim();
        if let Some(prof) = trimmed.strip_prefix("Profile: ") {
            current_profile = Some(prof.trim());
            current_tail = None;
            continue;
        }

        if trimmed.starts_with("=== A2dpStateMachine for ")
            || trimmed.starts_with("==== StateMachine for ")
            || trimmed.starts_with("=== LeAudioStateMachine for ")
        {
            current_tail = trimmed
                .split_whitespace()
                .find_map(extract_tail4_from_masked);
            continue;
        }

        if let (Some(prof), Some(tail)) = (current_profile, current_tail.as_ref()) {
            let is_connected = trimmed.contains("mConnectionState: STATE_CONNECTED")
                || trimmed.contains("mConnectionState: 2")
                || trimmed.contains("curState=Connected")
                || trimmed.contains("state=Connected");
            if is_connected {
                let entry = map.entry(tail.clone()).or_default();
                if prof.contains("A2dp") {
                    entry.a2dp_connected = true;
                } else if prof.contains("Headset") {
                    entry.hfp_connected = true;
                } else if prof.contains("LeAudio") {
                    entry.le_audio_connected = true;
                }
            }
        }
    }

    map
}

fn parse_dumpsys_adapter_mac(dumpsys: &str) -> Option<String> {
    for line in dumpsys.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Address:") {
            let addr = rest.trim();
            if !addr.is_empty() {
                return Some(addr.to_string());
            }
        }
    }
    None
}

/// Fallback read-only parser when `app_process` bridge is blocked on an older/locked ROM.
pub fn parse_dumpsys_only_snapshot(dumpsys: &str) -> AndroidBluetoothSnapshot {
    let mut adapter_enabled = false;
    let mut adapter_name = None;
    let mut in_status = false;
    let mut in_bonded = false;
    let mut devices = Vec::new();
    let profiles = parse_dumpsys_profile_states(dumpsys);

    for line in dumpsys.lines() {
        let trimmed = line.trim();
        if trimmed == "Bluetooth Status:" {
            in_status = true;
            continue;
        }
        if in_status {
            if trimmed.is_empty() {
                in_status = false;
            } else if let Some(v) = trimmed.strip_prefix("State:") {
                adapter_enabled = v.trim().eq_ignore_ascii_case("ON");
            } else if let Some(v) = trimmed.strip_prefix("Name:") {
                adapter_name = Some(v.trim().to_string());
            }
        }

        if trimmed.starts_with("Bonded devices:") {
            in_bonded = true;
            continue;
        }
        if in_bonded {
            if trimmed.is_empty()
                || trimmed.starts_with("Devices in DB:")
                || trimmed.starts_with("Other devices:")
            {
                in_bonded = false;
                continue;
            }
            if !trimmed.starts_with('[')
                && let Some(tail) = trimmed
                    .split_whitespace()
                    .next()
                    .and_then(extract_tail4_from_masked)
            {
                let name = trimmed
                    .rsplit(']')
                    .next()
                    .map(str::trim)
                    .unwrap_or("Unknown")
                    .to_string();
                let prof = profiles.get(&tail);
                let a2dp = prof.is_some_and(|p| p.a2dp_connected);
                let hfp = prof.is_some_and(|p| p.hfp_connected);
                let lea = prof.is_some_and(|p| p.le_audio_connected);
                devices.push(AndroidDeviceState {
                    mac: format!("XX:XX:XX:XX:{tail}"),
                    name,
                    bonded: true,
                    connected: a2dp || hfp || lea,
                    a2dp_connected: a2dp,
                    hfp_connected: hfp,
                    le_audio_connected: lea,
                    active_audio: false,
                    active_call: false,
                });
            }
        }
    }

    AndroidBluetoothSnapshot {
        adapter_enabled,
        adapter_name,
        adapter_mac: parse_dumpsys_adapter_mac(dumpsys),
        devices,
    }
}

pub fn parse_cmd_bt_help(help: &str) -> Vec<String> {
    let mut cmds = Vec::new();
    for line in help.lines() {
        let trimmed = line.trim();
        if line.starts_with("  ")
            && !line.starts_with("    ")
            && !trimmed.is_empty()
            && let Some(tok) = trimmed.split_whitespace().next()
        {
            let clean = tok.split(':').next().unwrap_or(tok);
            if clean != "help" && clean != "or" {
                cmds.push(clean.to_string());
            }
        }
    }
    cmds
}
