//! PipeWire and WirePlumber audio output backend (`pw-dump` + `wpctl`).
//! Never restarts `pipewire` or `wireplumber` during handoff operations.

use super::{AudioFuture, AudioSinkInfo, HostAudioBackend, HostAudioSnapshot};
use crate::config::normalize_mac;
use crate::error::{Result, YoinkerError};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

#[derive(Debug, Clone, Default)]
pub struct PipeWireAudioBackend;

impl PipeWireAudioBackend {
    pub fn new() -> Self {
        Self
    }

    async fn read_snapshot() -> Result<HostAudioSnapshot> {
        let out = tokio::time::timeout(
            Duration::from_secs(4),
            Command::new("pw-dump").stdin(Stdio::null()).output(),
        )
        .await
        .map_err(|_| YoinkerError::Audio("pw-dump timed out".into()))?
        .map_err(|e| YoinkerError::Audio(format!("failed to invoke pw-dump: {e}")))?;

        if !out.status.success() {
            return Err(YoinkerError::Audio(format!(
                "pw-dump failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }

        parse_pw_dump(&String::from_utf8_lossy(&out.stdout))
    }
}

impl HostAudioBackend for PipeWireAudioBackend {
    fn snapshot(&self) -> AudioFuture<'_, Result<HostAudioSnapshot>> {
        Box::pin(Self::read_snapshot())
    }

    fn wait_for_bluetooth_sink(
        &self,
        mac: &str,
        timeout_ms: u64,
    ) -> AudioFuture<'_, Result<AudioSinkInfo>> {
        let mac = mac.to_string();
        Box::pin(async move {
            let mac = normalize_mac(&mac)?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(2000));
            while Instant::now() < deadline {
                if let Ok(snap) = Self::read_snapshot().await
                    && let Some(sink) = snap.find_bluetooth_sink(&mac)
                {
                    return Ok(sink.clone());
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            Err(YoinkerError::Audio(format!(
                "PipeWire did not expose an Audio/Sink for Bluetooth device {mac} within {timeout_ms}ms"
            )))
        })
    }

    fn set_default_sink(&self, node_id: u32) -> AudioFuture<'_, Result<()>> {
        Box::pin(async move {
            let id_str = node_id.to_string();
            let out = tokio::time::timeout(
                Duration::from_secs(4),
                Command::new("wpctl")
                    .args(["set-default", &id_str])
                    .stdin(Stdio::null())
                    .output(),
            )
            .await
            .map_err(|_| YoinkerError::Audio("wpctl set-default timed out".into()))??;

            if !out.status.success() {
                return Err(YoinkerError::Audio(format!(
                    "wpctl set-default {node_id} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            Ok(())
        })
    }

    fn set_default_sink_by_name(&self, node_name: &str) -> AudioFuture<'_, Result<()>> {
        let node_name = node_name.to_string();
        Box::pin(async move {
            let snap = Self::read_snapshot().await?;
            let sink = snap
                .sinks
                .iter()
                .find(|s| s.node_name == node_name)
                .ok_or_else(|| {
                    YoinkerError::Audio(format!(
                        "audio sink '{node_name}' is no longer present in PipeWire"
                    ))
                })?;
            self.set_default_sink(sink.node_id).await
        })
    }
}

/// Parse `pw-dump` JSON array into a structured `HostAudioSnapshot`.
pub fn parse_pw_dump(raw: &str) -> Result<HostAudioSnapshot> {
    let objs: Vec<Value> = serde_json::from_str(raw)
        .map_err(|e| YoinkerError::Audio(format!("failed to parse pw-dump JSON: {e}")))?;

    let mut default_sink_name: Option<String> = None;
    let mut configured_default_sink_name: Option<String> = None;
    let mut bluez_device_mac_by_id: HashMap<u64, String> = HashMap::new();

    for obj in &objs {
        let typ = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if typ == "PipeWire:Interface:Metadata" {
            if let Some(meta_arr) = obj.get("metadata").and_then(Value::as_array) {
                for entry in meta_arr {
                    let key = entry.get("key").and_then(Value::as_str).unwrap_or("");
                    let name = entry
                        .get("value")
                        .and_then(|v| v.get("name"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if key == "default.audio.sink" && name.is_some() {
                        default_sink_name = name;
                    } else if key == "default.configured.audio.sink" && name.is_some() {
                        configured_default_sink_name = name;
                    }
                }
            }
        } else if typ == "PipeWire:Interface:Device" {
            let id = obj.get("id").and_then(Value::as_u64);
            let props = obj.get("info").and_then(|i| i.get("props"));
            if let (Some(dev_id), Some(props)) = (id, props) {
                let api = props.get("device.api").and_then(Value::as_str);
                if api == Some("bluez5")
                    && let Some(mac) = props
                        .get("api.bluez5.address")
                        .and_then(Value::as_str)
                        .and_then(|m| normalize_mac(m).ok())
                        .or_else(|| {
                            props
                                .get("device.name")
                                .and_then(Value::as_str)
                                .and_then(extract_mac_from_bluez_name)
                        })
                {
                    bluez_device_mac_by_id.insert(dev_id, mac);
                }
            }
        }
    }

    let mut sinks = Vec::new();
    for obj in &objs {
        let typ = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if typ != "PipeWire:Interface:Node" {
            continue;
        }
        let Some(node_id) = obj
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            continue;
        };
        let info = obj.get("info");
        let props = info.and_then(|i| i.get("props"));
        let Some(props) = props else {
            continue;
        };
        let media_class = props
            .get("media.class")
            .and_then(Value::as_str)
            .unwrap_or("");
        if media_class != "Audio/Sink" {
            continue;
        }
        let node_name = props
            .get("node.name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if node_name.is_empty() {
            continue;
        }
        let description = props
            .get("node.description")
            .or_else(|| props.get("node.nick"))
            .and_then(Value::as_str)
            .unwrap_or(&node_name)
            .to_string();
        let dev_id = props.get("device.id").and_then(Value::as_u64);
        let bluetooth_mac = props
            .get("api.bluez5.address")
            .and_then(Value::as_str)
            .and_then(|m| normalize_mac(m).ok())
            .or_else(|| dev_id.and_then(|id| bluez_device_mac_by_id.get(&id).cloned()))
            .or_else(|| extract_mac_from_bluez_name(&node_name));
        let state = info
            .and_then(|i| i.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        sinks.push(AudioSinkInfo {
            node_id,
            is_default: default_sink_name.as_deref() == Some(node_name.as_str()),
            is_configured_default: configured_default_sink_name.as_deref()
                == Some(node_name.as_str()),
            node_name,
            description,
            bluetooth_mac,
            state,
        });
    }

    sinks.sort_by_key(|s| s.node_id);
    Ok(HostAudioSnapshot {
        available: true,
        default_sink_name,
        configured_default_sink_name,
        sinks,
    })
}

/// Extract `AA:BB:CC:DD:EE:FF` from `bluez_output.AA_BB_CC_DD_EE_FF.1` or `bluez_card.AA_BB_CC_DD_EE_FF`.
pub fn extract_mac_from_bluez_name(name: &str) -> Option<String> {
    let rest = name
        .strip_prefix("bluez_output.")
        .or_else(|| name.strip_prefix("bluez_input."))
        .or_else(|| name.strip_prefix("bluez_card."))?;
    let mac_part = rest.split('.').next()?;
    let candidate = mac_part.replace('_', ":");
    normalize_mac(&candidate).ok()
}
