//! Android Bluetooth control abstraction with explicit capability probing
//! and verified state transitions across Android versions and OEMs.

pub mod adb_backend;
pub mod bridge_dex;

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

pub type AndroidFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Active-device profile targets matching `android.bluetooth.BluetoothAdapter.ACTIVE_DEVICE_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum ActiveDeviceTarget {
    Audio = 0,
    PhoneCall = 1,
    All = 2,
}

/// Detected Android Bluetooth control capabilities for a specific connected phone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AndroidCapabilities {
    pub android_release: String,
    pub sdk_int: u32,
    pub oneui_version: Option<String>,
    pub shell_has_bluetooth_connect: bool,
    pub shell_has_bluetooth_privileged: bool,
    pub cmd_bluetooth_manager_commands: Vec<String>,
    pub app_process_bridge_available: bool,
    pub can_query_devices: bool,
    pub can_connect_device: bool,
    pub can_disconnect_device: bool,
    pub can_set_active_device: bool,
    pub limitation_reason: Option<String>,
}

/// Bonded/known Bluetooth audio device state reported by Android.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AndroidDeviceState {
    pub mac: String,
    pub name: String,
    pub bonded: bool,
    pub connected: bool,
    pub a2dp_connected: bool,
    pub hfp_connected: bool,
    pub le_audio_connected: bool,
    pub active_audio: bool,
    pub active_call: bool,
}

/// Full Android Bluetooth adapter + bonded devices snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AndroidBluetoothSnapshot {
    pub adapter_enabled: bool,
    pub adapter_name: Option<String>,
    pub adapter_mac: Option<String>,
    pub devices: Vec<AndroidDeviceState>,
}

impl AndroidBluetoothSnapshot {
    pub fn find_device(&self, mac: &str) -> Option<&AndroidDeviceState> {
        let target = mac.to_ascii_uppercase();
        self.devices.iter().find(|d| d.mac == target)
    }
}

/// Result of a verified Android Bluetooth control operation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AndroidControlOutcome {
    pub status_code: i32,
    pub status_label: String,
    pub verified: bool,
    pub unrelated_devices_preserved: bool,
}

/// Trait abstracting Android Bluetooth inspection and per-device control.
pub trait AndroidBluetoothController: Send + Sync {
    fn probe_capabilities(&self, transport: &str)
    -> AndroidFuture<'_, Result<AndroidCapabilities>>;

    fn query_bluetooth_state(
        &self,
        transport: &str,
    ) -> AndroidFuture<'_, Result<AndroidBluetoothSnapshot>>;

    fn connect_device(
        &self,
        transport: &str,
        mac: &str,
        timeout_ms: u64,
    ) -> AndroidFuture<'_, Result<AndroidControlOutcome>>;

    fn disconnect_device(
        &self,
        transport: &str,
        mac: &str,
        timeout_ms: u64,
    ) -> AndroidFuture<'_, Result<AndroidControlOutcome>>;

    fn set_active_device(
        &self,
        transport: &str,
        mac: &str,
        target: ActiveDeviceTarget,
    ) -> AndroidFuture<'_, Result<bool>>;
}
