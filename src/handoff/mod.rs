//! Explicit, deterministic handoff state machine independent of CLI/TUI.
//! Supports Yoink (Phone -> PC), Yeet (PC -> Phone), Toggle, multipoint devices,
//! stage-by-stage latency tracking, concurrency locking, and failure rollback.

use crate::adb::protocol::AdbConnectionState;
use crate::android::{ActiveDeviceTarget, AndroidBluetoothController, AndroidBluetoothSnapshot};
use crate::audio::{HostAudioBackend, HostAudioSnapshot};
use crate::bluetooth::HostBluetoothBackend;
use crate::config::{AudioRoutingConfig, ConfiguredAudioDevice, PhoneIdentity};
use crate::error::{Result, YoinkerError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// Explicit handoff state machine phases.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HandoffPhase {
    #[default]
    Idle,
    CheckingPrerequisites,
    DisconnectingSource,
    ConnectingDestination,
    VerifyingConnection,
    ConfiguringAudio,
    Completed,
    RollingBack,
    Failed,
}

impl std::fmt::Display for HandoffPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Idle => "Idle",
            Self::CheckingPrerequisites => "Checking prerequisites",
            Self::DisconnectingSource => "Disconnecting source",
            Self::ConnectingDestination => "Connecting destination",
            Self::VerifyingConnection => "Verifying connection",
            Self::ConfiguringAudio => "Configuring audio",
            Self::Completed => "Completed",
            Self::RollingBack => "Rolling back",
            Self::Failed => "Failed",
        };
        f.write_str(s)
    }
}

/// Direction of a handoff request.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HandoffDirection {
    Yoink,
    Yeet,
}

/// Current derived location of the audio device.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioLocation {
    Phone,
    Computer,
    BothMultipoint,
    Disconnected,
    #[default]
    Unknown,
}

impl std::fmt::Display for AudioLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Phone => "Phone",
            Self::Computer => "Computer",
            Self::BothMultipoint => "Both (Multipoint)",
            Self::Disconnected => "Disconnected",
            Self::Unknown => "Unknown",
        };
        f.write_str(s)
    }
}

/// Stage latency measurement recorded during a handoff.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StageTiming {
    pub stage: HandoffPhase,
    pub duration_ms: u64,
}

/// Final report returned for a Yoink / Yeet / Toggle operation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HandoffReport {
    pub direction: HandoffDirection,
    pub device_name: String,
    pub device_mac: String,
    pub final_phase: HandoffPhase,
    pub location: AudioLocation,
    pub already_connected: bool,
    pub multipoint_preserved: bool,
    pub rolled_back: bool,
    pub default_sink_set: bool,
    pub elapsed_ms: u64,
    pub stages: Vec<StageTiming>,
    pub summary: String,
    pub completed_unix_ms: u64,
}

/// Derive unified location from Android + BlueZ + PipeWire state.
pub fn derive_audio_location(
    mac: &str,
    android: Option<&AndroidBluetoothSnapshot>,
    pc_bt_connected: bool,
    pc_sink_ready: bool,
) -> AudioLocation {
    let phone_conn = android
        .and_then(|snap| snap.find_device(mac))
        .is_some_and(|d| d.connected);
    let pc_conn = pc_bt_connected || pc_sink_ready;
    match (phone_conn, pc_conn) {
        (true, true) => AudioLocation::BothMultipoint,
        (true, false) => AudioLocation::Phone,
        (false, true) => AudioLocation::Computer,
        (false, false) => {
            if android.is_some() {
                AudioLocation::Disconnected
            } else {
                AudioLocation::Unknown
            }
        }
    }
}

/// Thread-safe handoff engine coordinating Android, BlueZ, and PipeWire backends.
pub struct HandoffEngine {
    in_flight: AtomicBool,
    phase_tx: watch::Sender<HandoffPhase>,
}

impl Default for HandoffEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoffEngine {
    pub fn new() -> Self {
        let (phase_tx, _) = watch::channel(HandoffPhase::Idle);
        Self {
            in_flight: AtomicBool::new(false),
            phase_tx,
        }
    }

    pub fn subscribe_phase(&self) -> watch::Receiver<HandoffPhase> {
        self.phase_tx.subscribe()
    }

    pub fn current_phase(&self) -> HandoffPhase {
        *self.phase_tx.borrow()
    }

    fn set_phase(&self, phase: HandoffPhase) {
        let _ = self.phase_tx.send(phase);
    }

    /// Execute a Yoink operation (Phone -> Computer).
    #[allow(clippy::too_many_arguments)]
    pub async fn yoink(
        &self,
        phone: Option<&PhoneIdentity>,
        adb_state: AdbConnectionState,
        transport: Option<&str>,
        device: &ConfiguredAudioDevice,
        routing: &AudioRoutingConfig,
        android: &dyn AndroidBluetoothController,
        bluetooth: &dyn HostBluetoothBackend,
        audio: &dyn HostAudioBackend,
    ) -> Result<HandoffReport> {
        let _guard = self.acquire_guard()?;
        let overall_start = Instant::now();
        let mut stages = Vec::new();
        let mut rolled_back = false;

        let res = self
            .run_yoink_inner(
                phone,
                adb_state,
                transport,
                device,
                routing,
                android,
                bluetooth,
                audio,
                &mut stages,
                &mut rolled_back,
            )
            .await;

        match res {
            Ok(mut report) => {
                report.elapsed_ms = overall_start.elapsed().as_millis() as u64;
                report.stages = stages;
                self.set_phase(HandoffPhase::Completed);
                Ok(report)
            }
            Err(err) => {
                self.set_phase(HandoffPhase::Failed);
                if rolled_back {
                    Err(YoinkerError::HandoffFailed(format!(
                        "{err} (rolled back to original host)"
                    )))
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Execute a Yeet operation (Computer -> Phone).
    #[allow(clippy::too_many_arguments)]
    pub async fn yeet(
        &self,
        phone: Option<&PhoneIdentity>,
        adb_state: AdbConnectionState,
        transport: Option<&str>,
        device: &ConfiguredAudioDevice,
        routing: &AudioRoutingConfig,
        android: &dyn AndroidBluetoothController,
        bluetooth: &dyn HostBluetoothBackend,
        audio: &dyn HostAudioBackend,
    ) -> Result<HandoffReport> {
        let _guard = self.acquire_guard()?;
        let overall_start = Instant::now();
        let mut stages = Vec::new();
        let mut rolled_back = false;

        let res = self
            .run_yeet_inner(
                phone,
                adb_state,
                transport,
                device,
                routing,
                android,
                bluetooth,
                audio,
                &mut stages,
                &mut rolled_back,
            )
            .await;

        match res {
            Ok(mut report) => {
                report.elapsed_ms = overall_start.elapsed().as_millis() as u64;
                report.stages = stages;
                self.set_phase(HandoffPhase::Completed);
                Ok(report)
            }
            Err(err) => {
                self.set_phase(HandoffPhase::Failed);
                if rolled_back {
                    Err(YoinkerError::HandoffFailed(format!(
                        "{err} (rolled back to original host)"
                    )))
                } else {
                    Err(err)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_yoink_inner(
        &self,
        phone: Option<&PhoneIdentity>,
        adb_state: AdbConnectionState,
        transport: Option<&str>,
        device: &ConfiguredAudioDevice,
        routing: &AudioRoutingConfig,
        android: &dyn AndroidBluetoothController,
        bluetooth: &dyn HostBluetoothBackend,
        audio: &dyn HostAudioBackend,
        stages: &mut Vec<StageTiming>,
        rolled_back: &mut bool,
    ) -> Result<HandoffReport> {
        // 1. CheckingPrerequisites
        self.set_phase(HandoffPhase::CheckingPrerequisites);
        let t_pre = Instant::now();
        let transport = ensure_adb_ready(phone, adb_state, transport)?;

        let bt_snap = bluetooth.snapshot().await?;
        if !bt_snap.any_adapter_ready() {
            return Err(YoinkerError::Bluetooth(
                "no powered Bluetooth adapter available on this computer".into(),
            ));
        }
        let pc_dev = bt_snap
            .find_device(&device.mac, device.preferred_adapter.as_deref())
            .ok_or_else(|| {
                YoinkerError::Bluetooth(format!(
                    "{} ({}) is not paired with this computer",
                    device.name, device.mac
                ))
            })?
            .clone();

        let android_snap = android.query_bluetooth_state(transport).await?;
        let phone_dev = android_snap.find_device(&device.mac).cloned();
        let was_phone_connected = phone_dev.as_ref().is_some_and(|d| d.connected);
        let initial_audio: HostAudioSnapshot = audio.snapshot().await.unwrap_or_default();
        let initial_pc_sink = initial_audio.find_bluetooth_sink(&device.mac).cloned();
        let initial_default_sink = initial_audio.default_sink_name.clone();
        stages.push(StageTiming {
            stage: HandoffPhase::CheckingPrerequisites,
            duration_ms: t_pre.elapsed().as_millis() as u64,
        });

        // Idempotency: already connected on PC with PipeWire sink ready
        if pc_dev.connected
            && initial_pc_sink.is_some()
            && (!was_phone_connected || device.multipoint)
        {
            let mut default_set = initial_pc_sink.as_ref().is_some_and(|s| s.is_default);
            if routing.set_default_sink_on_yoink && !default_set {
                self.set_phase(HandoffPhase::ConfiguringAudio);
                let t_cfg = Instant::now();
                if let Some(sink) = &initial_pc_sink {
                    audio.set_default_sink(sink.node_id).await?;
                    default_set = true;
                }
                stages.push(StageTiming {
                    stage: HandoffPhase::ConfiguringAudio,
                    duration_ms: t_cfg.elapsed().as_millis() as u64,
                });
            }
            return Ok(HandoffReport {
                direction: HandoffDirection::Yoink,
                device_name: device.name.clone(),
                device_mac: device.mac.clone(),
                final_phase: HandoffPhase::Completed,
                location: if was_phone_connected {
                    AudioLocation::BothMultipoint
                } else {
                    AudioLocation::Computer
                },
                already_connected: true,
                multipoint_preserved: was_phone_connected && device.multipoint,
                rolled_back: false,
                default_sink_set: default_set,
                elapsed_ms: 0,
                stages: Vec::new(),
                summary: format!("{} is already active on computer", device.name),
                completed_unix_ms: now_unix_ms(),
            });
        }

        // 2. DisconnectingSource (unless multipoint tries concurrent connect first)
        let mut disconnected_phone = false;
        let mut multipoint_preserved = false;

        if was_phone_connected && device.multipoint {
            // Multipoint fast path: keep phone connected and try connecting PC directly
            self.set_phase(HandoffPhase::ConnectingDestination);
            let t_conn = Instant::now();
            match bluetooth
                .connect_device(
                    &device.mac,
                    device.preferred_adapter.as_deref(),
                    routing.connect_timeout_ms,
                )
                .await
            {
                Ok(_) => {
                    stages.push(StageTiming {
                        stage: HandoffPhase::ConnectingDestination,
                        duration_ms: t_conn.elapsed().as_millis() as u64,
                    });
                    multipoint_preserved = true;
                }
                Err(_) => {
                    // Multipoint connect rejected or slots full; disconnect phone then retry
                    disconnected_phone =
                        disconnect_phone_step(self, android, transport, device, routing, stages)
                            .await?;
                }
            }
        } else if was_phone_connected {
            disconnected_phone =
                disconnect_phone_step(self, android, transport, device, routing, stages).await?;
        }

        // 3. ConnectingDestination (if not already done in multipoint fast path)
        if !multipoint_preserved {
            self.set_phase(HandoffPhase::ConnectingDestination);
            let t_conn = Instant::now();
            if let Err(err) = bluetooth
                .connect_device(
                    &device.mac,
                    device.preferred_adapter.as_deref(),
                    routing.connect_timeout_ms,
                )
                .await
            {
                if disconnected_phone && routing.rollback_on_failure {
                    self.rollback_to_phone(
                        transport,
                        device,
                        routing,
                        android,
                        bluetooth,
                        audio,
                        initial_default_sink.as_deref(),
                        stages,
                    )
                    .await;
                    *rolled_back = true;
                }
                return Err(err);
            }
            stages.push(StageTiming {
                stage: HandoffPhase::ConnectingDestination,
                duration_ms: t_conn.elapsed().as_millis() as u64,
            });
        }

        // 4. VerifyingConnection (BlueZ connected + PipeWire sink present)
        self.set_phase(HandoffPhase::VerifyingConnection);
        let t_ver = Instant::now();
        let verify_res = async {
            let post_bt = bluetooth.snapshot().await?;
            let connected = post_bt
                .find_device(&device.mac, device.preferred_adapter.as_deref())
                .is_some_and(|d| d.connected);
            if !connected {
                return Err(YoinkerError::HandoffFailed(format!(
                    "{} did not remain connected in BlueZ",
                    device.name
                )));
            }
            audio
                .wait_for_bluetooth_sink(&device.mac, routing.audio_wait_timeout_ms)
                .await
        }
        .await;

        let sink = match verify_res {
            Ok(sink) => {
                stages.push(StageTiming {
                    stage: HandoffPhase::VerifyingConnection,
                    duration_ms: t_ver.elapsed().as_millis() as u64,
                });
                sink
            }
            Err(err) => {
                if disconnected_phone && routing.rollback_on_failure {
                    self.rollback_to_phone(
                        transport,
                        device,
                        routing,
                        android,
                        bluetooth,
                        audio,
                        initial_default_sink.as_deref(),
                        stages,
                    )
                    .await;
                    *rolled_back = true;
                }
                return Err(err);
            }
        };

        // 5. ConfiguringAudio (optional default output selection)
        let mut default_sink_set = sink.is_default;
        if routing.set_default_sink_on_yoink {
            self.set_phase(HandoffPhase::ConfiguringAudio);
            let t_cfg = Instant::now();
            if let Err(err) = audio.set_default_sink(sink.node_id).await {
                if disconnected_phone && routing.rollback_on_failure {
                    self.rollback_to_phone(
                        transport,
                        device,
                        routing,
                        android,
                        bluetooth,
                        audio,
                        initial_default_sink.as_deref(),
                        stages,
                    )
                    .await;
                    *rolled_back = true;
                }
                return Err(err);
            }
            default_sink_set = true;
            stages.push(StageTiming {
                stage: HandoffPhase::ConfiguringAudio,
                duration_ms: t_cfg.elapsed().as_millis() as u64,
            });
        }

        let location = if multipoint_preserved {
            AudioLocation::BothMultipoint
        } else {
            AudioLocation::Computer
        };

        Ok(HandoffReport {
            direction: HandoffDirection::Yoink,
            device_name: device.name.clone(),
            device_mac: device.mac.clone(),
            final_phase: HandoffPhase::Completed,
            location,
            already_connected: false,
            multipoint_preserved,
            rolled_back: false,
            default_sink_set,
            elapsed_ms: 0,
            stages: Vec::new(),
            summary: if multipoint_preserved {
                format!(
                    "Yoinked {} to computer (multipoint link kept on phone)",
                    device.name
                )
            } else {
                format!("Yoinked {} from phone to computer", device.name)
            },
            completed_unix_ms: now_unix_ms(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_yeet_inner(
        &self,
        phone: Option<&PhoneIdentity>,
        adb_state: AdbConnectionState,
        transport: Option<&str>,
        device: &ConfiguredAudioDevice,
        routing: &AudioRoutingConfig,
        android: &dyn AndroidBluetoothController,
        bluetooth: &dyn HostBluetoothBackend,
        audio: &dyn HostAudioBackend,
        stages: &mut Vec<StageTiming>,
        rolled_back: &mut bool,
    ) -> Result<HandoffReport> {
        // 1. CheckingPrerequisites (verify phone reachable BEFORE disconnecting PC!)
        self.set_phase(HandoffPhase::CheckingPrerequisites);
        let t_pre = Instant::now();
        let transport = ensure_adb_ready(phone, adb_state, transport)?;

        let caps = android.probe_capabilities(transport).await?;
        if !caps.can_connect_device {
            return Err(YoinkerError::AndroidUnsupported(
                caps.limitation_reason.unwrap_or_else(|| {
                    "connected Android device does not permit per-device Bluetooth connect via ADB".into()
                }),
            ));
        }

        // 2. Record current Bluetooth & audio state
        let bt_snap = bluetooth.snapshot().await?;
        let was_pc_connected = bt_snap
            .find_device(&device.mac, device.preferred_adapter.as_deref())
            .is_some_and(|d| d.connected);
        let audio_snap = audio.snapshot().await.unwrap_or_default();
        let initial_default_sink = audio_snap.default_sink_name.clone();

        let android_snap = android.query_bluetooth_state(transport).await?;
        if !android_snap.adapter_enabled {
            return Err(YoinkerError::Bluetooth(
                "Android Bluetooth adapter is turned off".into(),
            ));
        }
        let phone_dev = android_snap.find_device(&device.mac).ok_or_else(|| {
            YoinkerError::InvalidInput(format!(
                "{} ({}) is not paired with the phone",
                device.name, device.mac
            ))
        })?;
        let was_phone_connected = phone_dev.connected;
        stages.push(StageTiming {
            stage: HandoffPhase::CheckingPrerequisites,
            duration_ms: t_pre.elapsed().as_millis() as u64,
        });

        // Idempotency: already connected exclusively on phone
        if was_phone_connected && !was_pc_connected {
            return Ok(HandoffReport {
                direction: HandoffDirection::Yeet,
                device_name: device.name.clone(),
                device_mac: device.mac.clone(),
                final_phase: HandoffPhase::Completed,
                location: if was_pc_connected {
                    AudioLocation::BothMultipoint
                } else {
                    AudioLocation::Phone
                },
                already_connected: true,
                multipoint_preserved: was_pc_connected && device.multipoint,
                rolled_back: false,
                default_sink_set: false,
                elapsed_ms: 0,
                stages: Vec::new(),
                summary: format!("{} is already connected to phone", device.name),
                completed_unix_ms: now_unix_ms(),
            });
        }

        // Multipoint fast path: phone already connected -> switch active audio device without dropping PC
        if device.multipoint && was_phone_connected && was_pc_connected {
            self.set_phase(HandoffPhase::ConfiguringAudio);
            let t_cfg = Instant::now();
            let switched = android
                .set_active_device(transport, &device.mac, ActiveDeviceTarget::All)
                .await
                .unwrap_or(false);
            stages.push(StageTiming {
                stage: HandoffPhase::ConfiguringAudio,
                duration_ms: t_cfg.elapsed().as_millis() as u64,
            });
            if switched {
                return Ok(HandoffReport {
                    direction: HandoffDirection::Yeet,
                    device_name: device.name.clone(),
                    device_mac: device.mac.clone(),
                    final_phase: HandoffPhase::Completed,
                    location: AudioLocation::BothMultipoint,
                    already_connected: false,
                    multipoint_preserved: true,
                    rolled_back: false,
                    default_sink_set: false,
                    elapsed_ms: 0,
                    stages: Vec::new(),
                    summary: format!(
                        "Yeeted {} active audio back to phone (multipoint PC link preserved)",
                        device.name
                    ),
                    completed_unix_ms: now_unix_ms(),
                });
            }
        }

        // 3. DisconnectingSource (disconnect from computer if not preserving multipoint)
        let mut disconnected_pc = false;
        if was_pc_connected && !device.multipoint {
            self.set_phase(HandoffPhase::DisconnectingSource);
            let t_disc = Instant::now();
            bluetooth
                .disconnect_device(
                    &device.mac,
                    device.preferred_adapter.as_deref(),
                    routing.connect_timeout_ms,
                )
                .await?;
            disconnected_pc = true;
            stages.push(StageTiming {
                stage: HandoffPhase::DisconnectingSource,
                duration_ms: t_disc.elapsed().as_millis() as u64,
            });
        }

        // 4. ConnectingDestination (request Android connect)
        self.set_phase(HandoffPhase::ConnectingDestination);
        let t_conn = Instant::now();
        let connect_res = android
            .connect_device(transport, &device.mac, routing.connect_timeout_ms)
            .await;

        let outcome = match connect_res {
            Ok(outcome) => {
                stages.push(StageTiming {
                    stage: HandoffPhase::ConnectingDestination,
                    duration_ms: t_conn.elapsed().as_millis() as u64,
                });
                outcome
            }
            Err(err) => {
                if disconnected_pc && routing.rollback_on_failure {
                    self.rollback_to_pc(
                        device,
                        routing,
                        bluetooth,
                        audio,
                        initial_default_sink.as_deref(),
                        stages,
                    )
                    .await;
                    *rolled_back = true;
                }
                return Err(err);
            }
        };

        // 5. VerifyingConnection + active audio routing
        self.set_phase(HandoffPhase::VerifyingConnection);
        let t_ver = Instant::now();
        let verify_snap = android.query_bluetooth_state(transport).await?;
        let final_dev = verify_snap.find_device(&device.mac);
        if !outcome.verified || !final_dev.is_some_and(|d| d.connected) {
            if disconnected_pc && routing.rollback_on_failure {
                self.rollback_to_pc(
                    device,
                    routing,
                    bluetooth,
                    audio,
                    initial_default_sink.as_deref(),
                    stages,
                )
                .await;
                *rolled_back = true;
            }
            return Err(YoinkerError::HandoffFailed(format!(
                "{} did not reach verified connected state on phone",
                device.name
            )));
        }

        if !final_dev.is_some_and(|d| d.active_audio) {
            let _ = android
                .set_active_device(transport, &device.mac, ActiveDeviceTarget::All)
                .await;
        }
        stages.push(StageTiming {
            stage: HandoffPhase::VerifyingConnection,
            duration_ms: t_ver.elapsed().as_millis() as u64,
        });

        let multipoint_preserved = device.multipoint && was_pc_connected && !disconnected_pc;
        let location = if multipoint_preserved {
            AudioLocation::BothMultipoint
        } else {
            AudioLocation::Phone
        };

        Ok(HandoffReport {
            direction: HandoffDirection::Yeet,
            device_name: device.name.clone(),
            device_mac: device.mac.clone(),
            final_phase: HandoffPhase::Completed,
            location,
            already_connected: false,
            multipoint_preserved,
            rolled_back: false,
            default_sink_set: false,
            elapsed_ms: 0,
            stages: Vec::new(),
            summary: format!("Yeeted {} back to phone", device.name),
            completed_unix_ms: now_unix_ms(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn rollback_to_phone(
        &self,
        transport: &str,
        device: &ConfiguredAudioDevice,
        routing: &AudioRoutingConfig,
        android: &dyn AndroidBluetoothController,
        bluetooth: &dyn HostBluetoothBackend,
        audio: &dyn HostAudioBackend,
        initial_default_sink: Option<&str>,
        stages: &mut Vec<StageTiming>,
    ) {
        self.set_phase(HandoffPhase::RollingBack);
        let t_rb = Instant::now();
        let _ = bluetooth
            .disconnect_device(
                &device.mac,
                device.preferred_adapter.as_deref(),
                routing.connect_timeout_ms,
            )
            .await;
        let _ = android
            .connect_device(transport, &device.mac, routing.connect_timeout_ms)
            .await;
        if let Some(sink_name) = initial_default_sink {
            let _ = audio.set_default_sink_by_name(sink_name).await;
        }
        stages.push(StageTiming {
            stage: HandoffPhase::RollingBack,
            duration_ms: t_rb.elapsed().as_millis() as u64,
        });
    }

    async fn rollback_to_pc(
        &self,
        device: &ConfiguredAudioDevice,
        routing: &AudioRoutingConfig,
        bluetooth: &dyn HostBluetoothBackend,
        audio: &dyn HostAudioBackend,
        initial_default_sink: Option<&str>,
        stages: &mut Vec<StageTiming>,
    ) {
        self.set_phase(HandoffPhase::RollingBack);
        let t_rb = Instant::now();
        if bluetooth
            .connect_device(
                &device.mac,
                device.preferred_adapter.as_deref(),
                routing.connect_timeout_ms,
            )
            .await
            .is_ok()
        {
            let _ = audio
                .wait_for_bluetooth_sink(&device.mac, routing.audio_wait_timeout_ms)
                .await;
            if let Some(sink_name) = initial_default_sink {
                let _ = audio.set_default_sink_by_name(sink_name).await;
            }
        }
        stages.push(StageTiming {
            stage: HandoffPhase::RollingBack,
            duration_ms: t_rb.elapsed().as_millis() as u64,
        });
    }

    fn acquire_guard(&self) -> Result<HandoffGuard<'_>> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(YoinkerError::HandoffBusy(
                "another handoff operation is currently executing".into(),
            ));
        }
        Ok(HandoffGuard { engine: self })
    }
}

struct HandoffGuard<'a> {
    engine: &'a HandoffEngine,
}

impl Drop for HandoffGuard<'_> {
    fn drop(&mut self) {
        self.engine.in_flight.store(false, Ordering::Release);
    }
}

async fn disconnect_phone_step(
    engine: &HandoffEngine,
    android: &dyn AndroidBluetoothController,
    transport: &str,
    device: &ConfiguredAudioDevice,
    routing: &AudioRoutingConfig,
    stages: &mut Vec<StageTiming>,
) -> Result<bool> {
    let caps = android.probe_capabilities(transport).await?;
    if !caps.can_disconnect_device {
        return Err(YoinkerError::AndroidUnsupported(
            caps.limitation_reason.unwrap_or_else(|| {
                "Android shell lacks permission for per-device Bluetooth disconnect".into()
            }),
        ));
    }
    engine.set_phase(HandoffPhase::DisconnectingSource);
    let t_disc = Instant::now();
    let outcome = android
        .disconnect_device(transport, &device.mac, routing.connect_timeout_ms)
        .await?;
    if !outcome.verified {
        return Err(YoinkerError::HandoffFailed(format!(
            "failed to verify disconnect of {} on phone",
            device.name
        )));
    }
    stages.push(StageTiming {
        stage: HandoffPhase::DisconnectingSource,
        duration_ms: t_disc.elapsed().as_millis() as u64,
    });
    Ok(true)
}

fn ensure_adb_ready<'a>(
    phone: Option<&PhoneIdentity>,
    adb_state: AdbConnectionState,
    transport: Option<&'a str>,
) -> Result<&'a str> {
    let phone = phone.ok_or_else(|| {
        YoinkerError::InvalidInput(
            "no phone configured; run 'yoinker setup' or 'yoinker pair'".into(),
        )
    })?;
    match adb_state {
        AdbConnectionState::Connected => transport.ok_or_else(|| {
            YoinkerError::PhoneDisconnected(format!(
                "no active ADB transport for {}",
                phone.display_name
            ))
        }),
        AdbConnectionState::Unauthorized => Err(YoinkerError::AdbUnauthorized(format!(
            "wireless ADB authorization revoked or pending on {}",
            phone.display_name
        ))),
        AdbConnectionState::BlockedByNetworkPolicy => Err(YoinkerError::UntrustedNetwork(
            "ADB connection blocked because current network is untrusted".into(),
        )),
        _ => Err(YoinkerError::PhoneDisconnected(format!(
            "{} is not connected over wireless ADB (state: {:?})",
            phone.display_name, adb_state
        ))),
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

/// Shared convenience handle for concurrent handoff checks.
pub type SharedHandoffEngine = Arc<HandoffEngine>;
