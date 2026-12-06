//! Host Bluetooth backend abstraction and BlueZ D-Bus implementation.

pub mod bluez;

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

pub type BtFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Known Bluetooth audio profile UUID prefixes (lowercased).
pub const AUDIO_PROFILE_UUIDS: &[&str] = &[
    "0000110b", // A2DP Audio Sink
    "00001108", // Headset (HSP)
    "0000111e", // Handsfree (HFP)
    "0000110d", // Advanced Audio Distribution
    "0000184e", // Audio Stream Control (LE Audio)
    "00001850", // Broadcast Audio Scan (LE Audio)
    "00001853", // Telephony and Media Audio (TMAP)
    "00001854", // Hearing Access (HAP)
];

/// Host Bluetooth adapter metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BluetoothAdapterInfo {
    pub path: String,
    pub address: String,
    pub name: String,
    pub alias: String,
    pub powered: bool,
}

/// Host Bluetooth device state from BlueZ.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BluetoothDeviceInfo {
    pub path: String,
    pub adapter_path: String,
    pub address: String,
    pub name: String,
    pub alias: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub services_resolved: bool,
    pub is_audio_device: bool,
    pub uuids: Vec<String>,
    pub icon: Option<String>,
    /// Active media transport state (`idle`, `pending`, `active`) if a MediaTransport1 exists.
    pub transport_state: Option<String>,
}

/// Combined BlueZ adapter & device state snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct HostBluetoothSnapshot {
    pub adapters: Vec<BluetoothAdapterInfo>,
    pub devices: Vec<BluetoothDeviceInfo>,
}

impl HostBluetoothSnapshot {
    pub fn any_adapter_ready(&self) -> bool {
        self.adapters.iter().any(|a| a.powered)
    }

    pub fn select_adapter(&self, preferred: Option<&str>) -> Option<&BluetoothAdapterInfo> {
        if let Some(pref) = preferred {
            let p_upper = pref.to_ascii_uppercase();
            if let Some(found) = self
                .adapters
                .iter()
                .find(|a| a.path == pref || a.address == p_upper)
            {
                return Some(found);
            }
        }
        self.adapters
            .iter()
            .find(|a| a.powered)
            .or_else(|| self.adapters.first())
    }

    pub fn find_device(
        &self,
        mac: &str,
        preferred_adapter: Option<&str>,
    ) -> Option<&BluetoothDeviceInfo> {
        let target = mac.to_ascii_uppercase();
        if let Some(pref) = preferred_adapter {
            let pref_upper = pref.to_ascii_uppercase();
            if let Some(dev) = self.devices.iter().find(|d| {
                d.address == target
                    && (d.adapter_path == pref
                        || self
                            .adapters
                            .iter()
                            .any(|a| a.path == d.adapter_path && a.address == pref_upper))
            }) {
                return Some(dev);
            }
        }
        self.devices.iter().find(|d| d.address == target)
    }
}

/// Events emitted by native BlueZ D-Bus monitoring.
#[derive(Debug, Clone)]
pub enum BluetoothMonitorEvent {
    StateChanged,
}

/// Returns `true` when UUIDs or BlueZ icon indicate an audio sink/headset/speaker device.
pub fn is_audio_uuids_or_icon(uuids: &[String], icon: Option<&str>) -> bool {
    if let Some(ic) = icon
        && (ic.contains("audio")
            || ic.contains("headphone")
            || ic.contains("headset")
            || ic.contains("speaker"))
    {
        return true;
    }
    uuids.iter().any(|u| {
        let lower = u.to_ascii_lowercase();
        AUDIO_PROFILE_UUIDS
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    })
}

/// Trait abstracting host Bluetooth adapter and per-device operations.
pub trait HostBluetoothBackend: Send + Sync {
    fn snapshot(&self) -> BtFuture<'_, Result<HostBluetoothSnapshot>>;

    fn connect_device(
        &self,
        mac: &str,
        preferred_adapter: Option<&str>,
        timeout_ms: u64,
    ) -> BtFuture<'_, Result<BluetoothDeviceInfo>>;

    fn disconnect_device(
        &self,
        mac: &str,
        preferred_adapter: Option<&str>,
        timeout_ms: u64,
    ) -> BtFuture<'_, Result<()>>;
}
