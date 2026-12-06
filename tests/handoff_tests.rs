//! Deterministic automated tests for `HandoffEngine` covering all Section 15 scenarios
//! using mock Android, BlueZ, and PipeWire backends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use yoinker::adb::protocol::AdbConnectionState;
use yoinker::android::{
    ActiveDeviceTarget, AndroidBluetoothController, AndroidBluetoothSnapshot, AndroidCapabilities,
    AndroidControlOutcome, AndroidDeviceState, AndroidFuture,
};
use yoinker::audio::{AudioSinkInfo, HostAudioBackend, HostAudioSnapshot};
use yoinker::bluetooth::{
    BluetoothAdapterInfo, BluetoothDeviceInfo, BtFuture, HostBluetoothBackend,
    HostBluetoothSnapshot,
};
use yoinker::config::{AudioDeviceKind, AudioRoutingConfig, ConfiguredAudioDevice, PhoneIdentity};
use yoinker::error::{Result, YoinkerError};
use yoinker::handoff::{AudioLocation, HandoffDirection, HandoffEngine, HandoffPhase};

#[derive(Default)]
struct MockState {
    android_enabled: bool,
    android_caps: AndroidCapabilities,
    android_devices: HashMap<String, AndroidDeviceState>,
    android_connect_fail: bool,
    android_verify_fail: bool,
    android_calls: Vec<String>,

    pc_adapters: Vec<BluetoothAdapterInfo>,
    pc_devices: HashMap<String, BluetoothDeviceInfo>,
    pc_connect_fail: bool,
    pc_connect_delay_ms: u64,
    pc_verify_drop: bool,
    pc_calls: Vec<String>,

    audio_available: bool,
    audio_sink_fails_to_appear: bool,
    audio_sinks: Vec<AudioSinkInfo>,
    default_sink: Option<String>,
    audio_calls: Vec<String>,
}

impl MockState {
    fn baseline(multipoint: bool) -> Arc<Mutex<Self>> {
        let mac = "DC:AD:CC:AC:AF:7F".to_string();
        let other_mac = "41:42:24:72:EB:99".to_string();

        let mut android_devices = HashMap::new();
        android_devices.insert(
            mac.clone(),
            AndroidDeviceState {
                mac: mac.clone(),
                name: "Airdopes 141".into(),
                bonded: true,
                connected: true,
                a2dp_connected: true,
                hfp_connected: true,
                le_audio_connected: false,
                active_audio: true,
                active_call: true,
            },
        );
        // Unrelated bonded & connected device on phone (must stay untouched!)
        android_devices.insert(
            other_mac.clone(),
            AndroidDeviceState {
                mac: other_mac.clone(),
                name: "Buds 360".into(),
                bonded: true,
                connected: true,
                a2dp_connected: true,
                hfp_connected: false,
                le_audio_connected: false,
                active_audio: false,
                active_call: false,
            },
        );

        let mut pc_devices = HashMap::new();
        pc_devices.insert(
            mac.clone(),
            BluetoothDeviceInfo {
                path: "/org/bluez/hci0/dev_DC_AD_CC_AC_AF_7F".into(),
                adapter_path: "/org/bluez/hci0".into(),
                address: mac.clone(),
                name: "Airdopes 141".into(),
                alias: "Airdopes 141".into(),
                paired: true,
                trusted: true,
                connected: false,
                services_resolved: false,
                is_audio_device: true,
                uuids: vec!["0000110b-0000-1000-8000-00805f9b34fb".into()],
                icon: Some("audio-headphones".into()),
                transport_state: None,
            },
        );

        let _ = multipoint;
        Arc::new(Mutex::new(Self {
            android_enabled: true,
            android_caps: AndroidCapabilities {
                android_release: "17".into(),
                sdk_int: 37,
                oneui_version: Some("90000".into()),
                shell_has_bluetooth_connect: true,
                shell_has_bluetooth_privileged: true,
                cmd_bluetooth_manager_commands: vec!["enable".into(), "disable".into()],
                app_process_bridge_available: true,
                can_query_devices: true,
                can_connect_device: true,
                can_disconnect_device: true,
                can_set_active_device: true,
                limitation_reason: None,
            },
            android_devices,
            android_connect_fail: false,
            android_verify_fail: false,
            android_calls: Vec::new(),
            pc_adapters: vec![BluetoothAdapterInfo {
                path: "/org/bluez/hci0".into(),
                address: "38:D5:7A:39:1E:BA".into(),
                name: "fedora".into(),
                alias: "fedora".into(),
                powered: true,
            }],
            pc_devices,
            pc_connect_fail: false,
            pc_connect_delay_ms: 0,
            pc_verify_drop: false,
            pc_calls: Vec::new(),
            audio_available: true,
            audio_sink_fails_to_appear: false,
            audio_sinks: vec![AudioSinkInfo {
                node_id: 52,
                node_name: "alsa_output.pci-0000_05_00.6.analog-stereo".into(),
                description: "Built-in Audio".into(),
                bluetooth_mac: None,
                is_default: true,
                is_configured_default: true,
                state: "running".into(),
            }],
            default_sink: Some("alsa_output.pci-0000_05_00.6.analog-stereo".into()),
            audio_calls: Vec::new(),
        }))
    }
}

struct MockAndroid(Arc<Mutex<MockState>>);
struct MockBluetooth(Arc<Mutex<MockState>>);
struct MockAudio(Arc<Mutex<MockState>>);

impl AndroidBluetoothController for MockAndroid {
    fn probe_capabilities(
        &self,
        _transport: &str,
    ) -> AndroidFuture<'_, Result<AndroidCapabilities>> {
        let st = self.0.clone();
        Box::pin(async move { Ok(st.lock().unwrap().android_caps.clone()) })
    }

    fn query_bluetooth_state(
        &self,
        _transport: &str,
    ) -> AndroidFuture<'_, Result<AndroidBluetoothSnapshot>> {
        let st = self.0.clone();
        Box::pin(async move {
            let g = st.lock().unwrap();
            Ok(AndroidBluetoothSnapshot {
                adapter_enabled: g.android_enabled,
                adapter_name: Some("Galaxy M35 5G".into()),
                adapter_mac: Some("CC:F9:F0:8D:43:C1".into()),
                devices: g.android_devices.values().cloned().collect(),
            })
        })
    }

    fn connect_device(
        &self,
        _transport: &str,
        mac: &str,
        _timeout_ms: u64,
    ) -> AndroidFuture<'_, Result<AndroidControlOutcome>> {
        let st = self.0.clone();
        let mac = mac.to_string();
        Box::pin(async move {
            let mut g = st.lock().unwrap();
            g.android_calls.push(format!("connect:{mac}"));
            if !g.android_caps.can_connect_device {
                return Err(YoinkerError::AndroidUnsupported("permission denied".into()));
            }
            if g.android_connect_fail {
                return Err(YoinkerError::HandoffFailed("Android connect error".into()));
            }
            let verified = !g.android_verify_fail;
            if verified && let Some(d) = g.android_devices.get_mut(&mac) {
                d.connected = true;
                d.a2dp_connected = true;
                d.active_audio = true;
            }
            Ok(AndroidControlOutcome {
                status_code: 0,
                status_label: "SUCCESS".into(),
                verified,
                unrelated_devices_preserved: true,
            })
        })
    }

    fn disconnect_device(
        &self,
        _transport: &str,
        mac: &str,
        _timeout_ms: u64,
    ) -> AndroidFuture<'_, Result<AndroidControlOutcome>> {
        let st = self.0.clone();
        let mac = mac.to_string();
        Box::pin(async move {
            let mut g = st.lock().unwrap();
            g.android_calls.push(format!("disconnect:{mac}"));
            if !g.android_caps.can_disconnect_device {
                return Err(YoinkerError::AndroidUnsupported("permission denied".into()));
            }
            if let Some(d) = g.android_devices.get_mut(&mac) {
                d.connected = false;
                d.a2dp_connected = false;
                d.hfp_connected = false;
                d.active_audio = false;
            }
            Ok(AndroidControlOutcome {
                status_code: 0,
                status_label: "SUCCESS".into(),
                verified: true,
                unrelated_devices_preserved: true,
            })
        })
    }

    fn set_active_device(
        &self,
        _transport: &str,
        mac: &str,
        _target: ActiveDeviceTarget,
    ) -> AndroidFuture<'_, Result<bool>> {
        let st = self.0.clone();
        let mac = mac.to_string();
        Box::pin(async move {
            let mut g = st.lock().unwrap();
            g.android_calls.push(format!("set_active:{mac}"));
            if let Some(d) = g.android_devices.get_mut(&mac) {
                d.active_audio = true;
                return Ok(true);
            }
            Ok(false)
        })
    }
}

impl HostBluetoothBackend for MockBluetooth {
    fn snapshot(&self) -> BtFuture<'_, Result<HostBluetoothSnapshot>> {
        let st = self.0.clone();
        Box::pin(async move {
            let g = st.lock().unwrap();
            Ok(HostBluetoothSnapshot {
                adapters: g.pc_adapters.clone(),
                devices: g.pc_devices.values().cloned().collect(),
            })
        })
    }

    fn connect_device(
        &self,
        mac: &str,
        _preferred_adapter: Option<&str>,
        _timeout_ms: u64,
    ) -> BtFuture<'_, Result<BluetoothDeviceInfo>> {
        let st = self.0.clone();
        let mac = mac.to_string();
        Box::pin(async move {
            let delay = st.lock().unwrap().pc_connect_delay_ms;
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let mut g = st.lock().unwrap();
            g.pc_calls.push(format!("connect:{mac}"));
            if g.pc_connect_fail {
                return Err(YoinkerError::Bluetooth("br-connection-page-timeout".into()));
            }
            let drop_after = g.pc_verify_drop;
            let dev = g.pc_devices.get_mut(&mac).unwrap();
            dev.connected = !drop_after;
            dev.services_resolved = !drop_after;
            let ret = dev.clone();
            if !drop_after && !g.audio_sink_fails_to_appear {
                let sink_name = format!("bluez_output.{}.1", mac.replace(':', "_"));
                g.audio_sinks.push(AudioSinkInfo {
                    node_id: 99,
                    node_name: sink_name,
                    description: ret.alias.clone(),
                    bluetooth_mac: Some(mac),
                    is_default: false,
                    is_configured_default: false,
                    state: "suspended".into(),
                });
            }
            Ok(ret)
        })
    }

    fn disconnect_device(
        &self,
        mac: &str,
        _preferred_adapter: Option<&str>,
        _timeout_ms: u64,
    ) -> BtFuture<'_, Result<()>> {
        let st = self.0.clone();
        let mac = mac.to_string();
        Box::pin(async move {
            let mut g = st.lock().unwrap();
            g.pc_calls.push(format!("disconnect:{mac}"));
            if let Some(dev) = g.pc_devices.get_mut(&mac) {
                dev.connected = false;
                dev.services_resolved = false;
            }
            g.audio_sinks
                .retain(|s| s.bluetooth_mac.as_deref() != Some(mac.as_str()));
            Ok(())
        })
    }
}

impl HostAudioBackend for MockAudio {
    fn snapshot(&self) -> yoinker::audio::AudioFuture<'_, Result<HostAudioSnapshot>> {
        let st = self.0.clone();
        Box::pin(async move {
            let g = st.lock().unwrap();
            Ok(HostAudioSnapshot {
                available: g.audio_available,
                default_sink_name: g.default_sink.clone(),
                configured_default_sink_name: g.default_sink.clone(),
                sinks: g.audio_sinks.clone(),
            })
        })
    }

    fn wait_for_bluetooth_sink(
        &self,
        mac: &str,
        _timeout_ms: u64,
    ) -> yoinker::audio::AudioFuture<'_, Result<AudioSinkInfo>> {
        let st = self.0.clone();
        let mac = mac.to_string();
        Box::pin(async move {
            let g = st.lock().unwrap();
            if g.audio_sink_fails_to_appear {
                return Err(YoinkerError::Audio("sink did not appear".into()));
            }
            g.audio_sinks
                .iter()
                .find(|s| s.bluetooth_mac.as_deref() == Some(mac.as_str()))
                .cloned()
                .ok_or_else(|| YoinkerError::Audio("missing sink".into()))
        })
    }

    fn set_default_sink(&self, node_id: u32) -> yoinker::audio::AudioFuture<'_, Result<()>> {
        let st = self.0.clone();
        Box::pin(async move {
            let mut g = st.lock().unwrap();
            g.audio_calls.push(format!("set_default:{node_id}"));
            let mut chosen = None;
            for s in &mut g.audio_sinks {
                s.is_default = s.node_id == node_id;
                s.is_configured_default = s.is_default;
                if s.is_default {
                    chosen = Some(s.node_name.clone());
                }
            }
            g.default_sink = chosen;
            Ok(())
        })
    }

    fn set_default_sink_by_name(
        &self,
        node_name: &str,
    ) -> yoinker::audio::AudioFuture<'_, Result<()>> {
        let st = self.0.clone();
        let node_name = node_name.to_string();
        Box::pin(async move {
            let mut g = st.lock().unwrap();
            g.audio_calls.push(format!("set_default_name:{node_name}"));
            for s in &mut g.audio_sinks {
                s.is_default = s.node_name == node_name;
            }
            g.default_sink = Some(node_name);
            Ok(())
        })
    }
}

fn sample_phone() -> PhoneIdentity {
    PhoneIdentity {
        id: "galaxy-m35-5g".into(),
        display_name: "Galaxy M35 5G".into(),
        hardware_serial: "RZCX61WGS1X".into(),
        mdns_service_name: Some("adb-RZCX61WGS1X-Ap2Idy".into()),
        model: Some("SM-M356B".into()),
        bluetooth_mac: Some("CC:F9:F0:8D:43:C1".into()),
    }
}

fn sample_device(multipoint: bool) -> ConfiguredAudioDevice {
    ConfiguredAudioDevice {
        id: "airdopes-141".into(),
        name: "Airdopes 141".into(),
        mac: "DC:AD:CC:AC:AF:7F".into(),
        kind: AudioDeviceKind::Earbuds,
        multipoint,
        preferred_adapter: Some("/org/bluez/hci0".into()),
    }
}

#[tokio::test]
async fn test_successful_yoink_and_unrelated_preserved() {
    let st = MockState::baseline(false);
    let engine = HandoffEngine::new();
    let phone = sample_phone();
    let dev = sample_device(false);
    let routing = AudioRoutingConfig::default();

    let report = engine
        .yoink(
            Some(&phone),
            AdbConnectionState::Connected,
            Some("adb-RZCX61WGS1X-Ap2Idy._adb-tls-connect._tcp"),
            &dev,
            &routing,
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .expect("yoink succeeds");

    assert_eq!(report.direction, HandoffDirection::Yoink);
    assert_eq!(report.final_phase, HandoffPhase::Completed);
    assert_eq!(report.location, AudioLocation::Computer);
    assert!(!report.already_connected);
    assert!(report.default_sink_set);
    assert!(!report.rolled_back);
    assert!(report.stages.len() >= 4);

    let g = st.lock().unwrap();
    // Unrelated Buds 360 on phone stays connected!
    assert!(g.android_devices["41:42:24:72:EB:99"].connected);
    assert!(!g.android_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert!(g.pc_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert_eq!(
        g.default_sink.as_deref(),
        Some("bluez_output.DC_AD_CC_AC_AF_7F.1")
    );
}

#[tokio::test]
async fn test_successful_yeet_pc_to_phone() {
    let st = MockState::baseline(false);
    {
        let mut g = st.lock().unwrap();
        g.android_devices
            .get_mut("DC:AD:CC:AC:AF:7F")
            .unwrap()
            .connected = false;
        g.pc_devices.get_mut("DC:AD:CC:AC:AF:7F").unwrap().connected = true;
        g.audio_sinks.push(AudioSinkInfo {
            node_id: 99,
            node_name: "bluez_output.DC_AD_CC_AC_AF_7F.1".into(),
            description: "Airdopes 141".into(),
            bluetooth_mac: Some("DC:AD:CC:AC:AF:7F".into()),
            is_default: true,
            is_configured_default: true,
            state: "running".into(),
        });
    }

    let engine = HandoffEngine::new();
    let report = engine
        .yeet(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .expect("yeet succeeds");

    assert_eq!(report.direction, HandoffDirection::Yeet);
    assert_eq!(report.location, AudioLocation::Phone);
    let g = st.lock().unwrap();
    assert!(!g.pc_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert!(g.android_devices["DC:AD:CC:AC:AF:7F"].connected);
}

#[tokio::test]
async fn test_idempotent_already_connected_skips_disconnect_reconnect() {
    let st = MockState::baseline(false);
    {
        let mut g = st.lock().unwrap();
        g.android_devices
            .get_mut("DC:AD:CC:AC:AF:7F")
            .unwrap()
            .connected = false;
        g.pc_devices.get_mut("DC:AD:CC:AC:AF:7F").unwrap().connected = true;
        g.audio_sinks.push(AudioSinkInfo {
            node_id: 99,
            node_name: "bluez_output.DC_AD_CC_AC_AF_7F.1".into(),
            description: "Airdopes 141".into(),
            bluetooth_mac: Some("DC:AD:CC:AC:AF:7F".into()),
            is_default: true,
            is_configured_default: true,
            state: "running".into(),
        });
    }
    let engine = HandoffEngine::new();
    let report = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap();

    assert!(report.already_connected);
    let g = st.lock().unwrap();
    assert!(g.android_calls.is_empty());
    assert!(g.pc_calls.is_empty());
}

#[tokio::test]
async fn test_multipoint_preserves_both_links_and_switches_active() {
    let st = MockState::baseline(true);
    let engine = HandoffEngine::new();
    let dev = sample_device(true);

    let y_rep = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &dev,
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap();

    assert!(y_rep.multipoint_preserved);
    assert_eq!(y_rep.location, AudioLocation::BothMultipoint);
    assert!(st.lock().unwrap().android_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert!(st.lock().unwrap().pc_devices["DC:AD:CC:AC:AF:7F"].connected);

    let r_rep = engine
        .yeet(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &dev,
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap();

    assert!(r_rep.multipoint_preserved);
    assert_eq!(r_rep.location, AudioLocation::BothMultipoint);
    assert!(st.lock().unwrap().pc_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert!(
        st.lock()
            .unwrap()
            .android_calls
            .iter()
            .any(|c| c == "set_active:DC:AD:CC:AC:AF:7F")
    );
}

#[tokio::test]
async fn test_headphone_connect_failure_triggers_rollback_to_phone() {
    let st = MockState::baseline(false);
    st.lock().unwrap().pc_connect_fail = true;
    let engine = HandoffEngine::new();

    let err = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap_err();

    assert!(err.to_string().contains("rolled back"));
    let g = st.lock().unwrap();
    // Phone connection restored and built-in default sink intact
    assert!(g.android_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert!(!g.pc_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert_eq!(
        g.default_sink.as_deref(),
        Some("alsa_output.pci-0000_05_00.6.analog-stereo")
    );
}

#[tokio::test]
async fn test_failed_destination_verification_triggers_rollback() {
    // Case A: Yoink where BlueZ connects but PipeWire sink never appears -> rollback to phone
    let st = MockState::baseline(false);
    st.lock().unwrap().audio_sink_fails_to_appear = true;
    let engine = HandoffEngine::new();

    let err = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("rolled back"));
    assert!(st.lock().unwrap().android_devices["DC:AD:CC:AC:AF:7F"].connected);

    // Case B: Yeet where Android verify fails -> rollback back to PC
    let st2 = MockState::baseline(false);
    {
        let mut g = st2.lock().unwrap();
        g.android_devices
            .get_mut("DC:AD:CC:AC:AF:7F")
            .unwrap()
            .connected = false;
        g.pc_devices.get_mut("DC:AD:CC:AC:AF:7F").unwrap().connected = true;
        g.audio_sinks.push(AudioSinkInfo {
            node_id: 99,
            node_name: "bluez_output.DC_AD_CC_AC_AF_7F.1".into(),
            description: "Airdopes 141".into(),
            bluetooth_mac: Some("DC:AD:CC:AC:AF:7F".into()),
            is_default: true,
            is_configured_default: true,
            state: "running".into(),
        });
        g.default_sink = Some("bluez_output.DC_AD_CC_AC_AF_7F.1".into());
        g.android_verify_fail = true;
    }
    let err2 = engine
        .yeet(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st2.clone()),
            &MockBluetooth(st2.clone()),
            &MockAudio(st2.clone()),
        )
        .await
        .unwrap_err();
    assert!(err2.to_string().contains("rolled back"));
    assert!(st2.lock().unwrap().pc_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert_eq!(
        st2.lock().unwrap().default_sink.as_deref(),
        Some("bluez_output.DC_AD_CC_AC_AF_7F.1")
    );
}

#[tokio::test]
async fn test_android_permission_denial_and_bluetooth_adapter_unavailable() {
    // 1. Permission denied on Android -> stops before touching PC
    let st = MockState::baseline(false);
    {
        let mut g = st.lock().unwrap();
        g.android_caps.can_disconnect_device = false;
        g.android_caps.limitation_reason = Some("BLUETOOTH_PRIVILEGED denied".into());
    }
    let engine = HandoffEngine::new();
    let err = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, YoinkerError::AndroidUnsupported(_)));
    assert!(st.lock().unwrap().pc_calls.is_empty());

    // 2. Adapter unavailable on PC -> stops before disconnecting phone
    let st2 = MockState::baseline(false);
    st2.lock().unwrap().pc_adapters[0].powered = false;
    let err2 = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(false),
            &AudioRoutingConfig::default(),
            &MockAndroid(st2.clone()),
            &MockBluetooth(st2.clone()),
            &MockAudio(st2.clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err2, YoinkerError::Bluetooth(_)));
    assert!(st2.lock().unwrap().android_devices["DC:AD:CC:AC:AF:7F"].connected);
}

#[tokio::test]
async fn test_concurrent_handoff_requests_rejected_and_adb_states() {
    let st = MockState::baseline(false);
    st.lock().unwrap().pc_connect_delay_ms = 120;
    let engine = Arc::new(HandoffEngine::new());
    let phone = sample_phone();
    let dev = sample_device(false);
    let routing = AudioRoutingConfig::default();

    let android = MockAndroid(st.clone());
    let bt = MockBluetooth(st.clone());
    let audio = MockAudio(st.clone());

    let (r1, r2) = tokio::join!(
        engine.yoink(
            Some(&phone),
            AdbConnectionState::Connected,
            Some("t1"),
            &dev,
            &routing,
            &android,
            &bt,
            &audio,
        ),
        engine.yeet(
            Some(&phone),
            AdbConnectionState::Connected,
            Some("t1"),
            &dev,
            &routing,
            &android,
            &bt,
            &audio,
        )
    );

    assert!(r1.is_ok());
    assert!(matches!(r2.unwrap_err(), YoinkerError::HandoffBusy(_)));

    // Unauthorized and disconnected ADB states fail cleanly
    let err_unauth = engine
        .yoink(
            Some(&phone),
            AdbConnectionState::Unauthorized,
            None,
            &dev,
            &routing,
            &MockAndroid(st.clone()),
            &MockBluetooth(st.clone()),
            &MockAudio(st.clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err_unauth, YoinkerError::AdbUnauthorized(_)));

    let err_disc = engine
        .yeet(
            Some(&phone),
            AdbConnectionState::Disconnected,
            None,
            &dev,
            &routing,
            &android,
            &bt,
            &audio,
        )
        .await
        .unwrap_err();
    assert!(matches!(err_disc, YoinkerError::PhoneDisconnected(_)));
}

#[tokio::test]
async fn test_multipoint_fallback_when_concurrent_pc_connect_fails_once() {
    struct FlakyMultipointBt(MockBluetooth, Arc<std::sync::atomic::AtomicUsize>);
    impl HostBluetoothBackend for FlakyMultipointBt {
        fn snapshot(&self) -> BtFuture<'_, Result<HostBluetoothSnapshot>> {
            self.0.snapshot()
        }
        fn connect_device(
            &self,
            mac: &str,
            preferred_adapter: Option<&str>,
            timeout_ms: u64,
        ) -> BtFuture<'_, Result<BluetoothDeviceInfo>> {
            let count = self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if count == 0 {
                return Box::pin(async {
                    Err(YoinkerError::Bluetooth(
                        "multipoint slots full while phone active".into(),
                    ))
                });
            }
            self.0.connect_device(mac, preferred_adapter, timeout_ms)
        }
        fn disconnect_device(
            &self,
            mac: &str,
            preferred_adapter: Option<&str>,
            timeout_ms: u64,
        ) -> BtFuture<'_, Result<()>> {
            self.0.disconnect_device(mac, preferred_adapter, timeout_ms)
        }
    }

    let st = MockState::baseline(true);
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let engine = HandoffEngine::new();
    let android = MockAndroid(st.clone());
    let flaky_bt = FlakyMultipointBt(MockBluetooth(st.clone()), attempts.clone());
    let audio = MockAudio(st.clone());
    let rep = engine
        .yoink(
            Some(&sample_phone()),
            AdbConnectionState::Connected,
            Some("t1"),
            &sample_device(true),
            &AudioRoutingConfig::default(),
            &android,
            &flaky_bt,
            &audio,
        )
        .await
        .expect("fallback disconnect-then-connect succeeds");

    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(!rep.multipoint_preserved);
    assert_eq!(rep.location, AudioLocation::Computer);
    assert!(!st.lock().unwrap().android_devices["DC:AD:CC:AC:AF:7F"].connected);
    assert!(st.lock().unwrap().pc_devices["DC:AD:CC:AC:AF:7F"].connected);
}
