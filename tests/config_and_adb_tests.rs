//! Tests for ADB mDNS discovery, dynamic port shifts, phone identity verification,
//! trusted-network policy, config backup recovery, and real-device output parsers.

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};
use yoinker::adb::evaluate_phone_connection;
use yoinker::adb::protocol::{
    AdbConnectionState, MdnsAdbService, parse_adb_devices_list, parse_avahi_browse_parsable,
};
use yoinker::android::adb_backend::parse_dumpsys_only_snapshot;
use yoinker::android::bridge_dex::parse_bridge_status;
use yoinker::audio::pipewire::parse_pw_dump;
use yoinker::config::{
    AudioDeviceKind, ConfiguredAudioDevice, PhoneIdentity, YoinkerConfig, YoinkerPaths,
    load_config, normalize_mac, save_config,
};
use yoinker::platform::NetworkState;

fn temp_paths(tag: &str) -> YoinkerPaths {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("yoinker-test-{tag}-{nanos}"));
    YoinkerPaths::from_roots(
        root.join("config"),
        root.join("state"),
        root.join("runtime"),
    )
}

fn galaxy_m35() -> PhoneIdentity {
    PhoneIdentity {
        id: "galaxy-m35-5g".into(),
        display_name: "Galaxy M35 5G".into(),
        hardware_serial: "RZCX61WGS1X".into(),
        mdns_service_name: Some("adb-RZCX61WGS1X-Ap2Idy".into()),
        model: Some("SM-M356B".into()),
        bluetooth_mac: Some("CC:F9:F0:8D:43:C1".into()),
    }
}

#[test]
fn test_dynamic_adb_port_reboot_and_unknown_phone_rejection() {
    let phone = galaxy_m35();

    // Unknown phone broadcasting mDNS must NOT match our configured phone
    let unknown_mdns = vec![MdnsAdbService {
        instance_name: "adb-OTHER999-Xyz".into(),
        service_type: "_adb-tls-connect._tcp".into(),
        hostname: Some("other.local".into()),
        address: "192.168.1.200".into(),
        port: 41234,
        serial: Some("OTHER999".into()),
        model: Some("Pixel".into()),
        given_name: Some("Stranger".into()),
        api: Some("36".into()),
    }];
    let unknown_devs = parse_adb_devices_list(
        "192.168.1.200:41234 device product:panther model:Pixel device:panther transport_id:9\n",
    );
    let (state, transport, _) =
        evaluate_phone_connection(&phone, &unknown_devs, &unknown_mdns, true);
    assert_eq!(state, AdbConnectionState::DisabledOrUnreachable);
    assert!(transport.is_none());

    // Configured phone reboots and gets new dynamic port 45678
    let mdns_reboot = vec![MdnsAdbService {
        instance_name: "adb-RZCX61WGS1X-Ap2Idy".into(),
        service_type: "_adb-tls-connect._tcp".into(),
        hostname: Some("Android_8KSITCEQ.local".into()),
        address: "192.168.1.122".into(),
        port: 45678,
        serial: Some("RZCX61WGS1X".into()),
        model: Some("SM-M356B".into()),
        given_name: Some("Galaxy M35 5G".into()),
        api: Some("37.0".into()),
    }];
    let (st_disc, tr_disc, ep_disc) = evaluate_phone_connection(&phone, &[], &mdns_reboot, true);
    assert_eq!(st_disc, AdbConnectionState::Disconnected);
    assert!(tr_disc.is_none());
    assert_eq!(ep_disc.as_deref(), Some("192.168.1.122:45678"));

    // Transport arrives online via mDNS TLS transport while duplicate ip:port also exists
    let devs = parse_adb_devices_list(
        "192.168.1.122:45678 device product:m35xins model:SM_M356B device:m35x transport_id:4\n\
         adb-RZCX61WGS1X-Ap2Idy._adb-tls-connect._tcp device product:m35xins model:SM_M356B device:m35x transport_id:2\n",
    );
    let (st_conn, tr_conn, _) = evaluate_phone_connection(&phone, &devs, &mdns_reboot, true);
    assert_eq!(st_conn, AdbConnectionState::Connected);
    assert_eq!(
        tr_conn.as_deref(),
        Some("adb-RZCX61WGS1X-Ap2Idy._adb-tls-connect._tcp")
    );

    // Revoked authorization -> Unauthorized
    let unauth = parse_adb_devices_list(
        "adb-RZCX61WGS1X-Ap2Idy._adb-tls-connect._tcp unauthorized transport_id:2\n",
    );
    let (st_unauth, _, _) = evaluate_phone_connection(&phone, &unauth, &mdns_reboot, true);
    assert_eq!(st_unauth, AdbConnectionState::Unauthorized);

    // Offline after suspend/reboot -> Offline
    let offline = parse_adb_devices_list(
        "adb-RZCX61WGS1X-Ap2Idy._adb-tls-connect._tcp offline transport_id:2\n",
    );
    let (st_off, _, _) = evaluate_phone_connection(&phone, &offline, &mdns_reboot, true);
    assert_eq!(st_off, AdbConnectionState::Offline);

    // Leaving trusted Wi-Fi blocks ADB transport
    let (st_blocked, tr_blocked, _) = evaluate_phone_connection(&phone, &devs, &mdns_reboot, false);
    assert_eq!(st_blocked, AdbConnectionState::BlockedByNetworkPolicy);
    assert!(tr_blocked.is_none());
}

#[test]
fn test_trusted_network_policy_and_mac_validation() {
    let net = NetworkState {
        online: true,
        active_connections: vec!["SWEET 5G".into()],
    };
    assert!(net.is_trusted(&[]));
    assert!(net.is_trusted(&["sweet 5g".into()]));
    assert!(!net.is_trusted(&["Office-WiFi".into()]));

    assert_eq!(
        normalize_mac("dc:ad:cc:ac:af:7f").unwrap(),
        "DC:AD:CC:AC:AF:7F"
    );
    assert!(normalize_mac("not-a-mac").is_err());
}

#[test]
fn test_atomic_config_write_permissions_and_backup_recovery() {
    let paths = temp_paths("cfg");
    let mut cfg = YoinkerConfig::default();
    cfg.upsert_phone(galaxy_m35(), true).unwrap();
    cfg.upsert_device(
        ConfiguredAudioDevice {
            id: "airdopes-141".into(),
            name: "Airdopes 141".into(),
            mac: "dc:ad:cc:ac:af:7f".into(),
            kind: AudioDeviceKind::Earbuds,
            multipoint: false,
            preferred_adapter: Some("/org/bluez/hci0".into()),
        },
        true,
    )
    .unwrap();

    save_config(&paths, &cfg).unwrap();
    // Write a second time so .bak exists
    cfg.audio.set_default_sink_on_yoink = false;
    save_config(&paths, &cfg).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&paths.config_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&paths.config_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    // Corrupt primary config.toml and verify automatic recovery from backup
    fs::write(&paths.config_file, "{{broken toml==").unwrap();
    let (recovered, note) = load_config(&paths).unwrap();
    assert!(note.is_some());
    assert_eq!(recovered.phones[0].hardware_serial, "RZCX61WGS1X");
    assert_eq!(recovered.devices[0].mac, "DC:AD:CC:AC:AF:7F");
    let _ = fs::remove_dir_all(paths.config_dir.parent().unwrap());
}

#[test]
fn test_real_device_output_parsers() {
    let bridge_out = "\
PKG=com.android.shell
ADAPTER_STATE=12
ADAPTER_NAME=Galaxy M35 5G
ACTIVE_A2DP=DC:AD:CC:AC:AF:7F
DEVICE=DC:AD:CC:AC:AF:7F|true|12|Airdopes 141
DEVICE=41:42:24:72:EB:99|false|12|Buds 360
";
    let parsed = parse_bridge_status(bridge_out).unwrap();
    assert_eq!(parsed.adapter_state, 12);
    assert_eq!(parsed.active_a2dp, vec!["DC:AD:CC:AC:AF:7F"]);
    assert_eq!(parsed.devices.len(), 2);
    assert!(parsed.devices[0].connected);

    let avahi_out = "=;wlo1;IPv4;adb-RZCX61WGS1X-Ap2Idy;_adb-tls-connect._tcp;local;Android_8KSITCEQ.local;192.168.1.122;33809;\"name=SM-M356B\" \"api=37.0\" \"serial=RZCX61WGS1X\" \"given_name=Galaxy M35 5G\"\n";
    let svcs = parse_avahi_browse_parsable(avahi_out);
    assert_eq!(svcs.len(), 1);
    assert_eq!(svcs[0].endpoint(), "192.168.1.122:33809");
    assert_eq!(svcs[0].serial.as_deref(), Some("RZCX61WGS1X"));

    let dumpsys_out = "\
Bluetooth Status:
  State:         ON
  Address:       XX:XX:XX:XX:43:C1
  Name:          Galaxy M35 5G

BluetoothRemoteDevices
  Bonded devices: 2
    XX:XX:XX:XX:AF:7F(Public ) => XX:XX:XX:XX:AF:7F(Public ) [BR/EDR] [0x240404] Airdopes 141
    XX:XX:XX:XX:EB:99(Public ) => XX:XX:XX:XX:EB:99(Public ) [BR/EDR] [0x240404] Buds 360

Profile: A2dpService
  === A2dpStateMachine for XX:XX:XX:XX:AF:7F ===
    mConnectionState: STATE_CONNECTED
  === A2dpStateMachine for XX:XX:XX:XX:EB:99 ===
    mConnectionState: STATE_DISCONNECTED
";
    let dump_snap = parse_dumpsys_only_snapshot(dumpsys_out);
    assert!(dump_snap.adapter_enabled);
    assert_eq!(dump_snap.devices.len(), 2);
    assert!(dump_snap.devices[0].a2dp_connected);
    assert!(!dump_snap.devices[1].a2dp_connected);

    let pw_json = r#"[
      {"id": 40, "type": "PipeWire:Interface:Metadata", "metadata": [
        {"subject": 0, "key": "default.audio.sink", "value": {"name": "bluez_output.DC_AD_CC_AC_AF_7F.1"}},
        {"subject": 0, "key": "default.configured.audio.sink", "value": {"name": "bluez_output.DC_AD_CC_AC_AF_7F.1"}}
      ]},
      {"id": 60, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
        "media.class": "Audio/Sink",
        "node.name": "bluez_output.DC_AD_CC_AC_AF_7F.1",
        "node.description": "Airdopes 141"
      }}}
    ]"#;
    let audio_snap = parse_pw_dump(pw_json).unwrap();
    let bt_sink = audio_snap.find_bluetooth_sink("DC:AD:CC:AC:AF:7F").unwrap();
    assert!(bt_sink.is_default);
    assert_eq!(bt_sink.node_id, 60);
}

#[test]
fn test_input_validation_guards_against_injection_and_bad_endpoints() {
    use yoinker::adb::{validate_endpoint, validate_pairing_code};
    use yoinker::android::bridge_dex::{parse_bridge_active_rc, parse_bridge_rc};
    use yoinker::config::validate_safe_identifier;

    assert!(validate_endpoint("192.168.1.122:33809").is_ok());
    assert!(validate_endpoint("[fe80::1]:33809").is_ok());
    assert!(validate_endpoint("192.168.1.122:0").is_err());
    assert!(validate_endpoint("192.168.1.122;rm -rf /:33809").is_err());

    assert!(validate_pairing_code("474421").is_ok());
    assert!(validate_pairing_code("12345").is_err());
    assert!(validate_pairing_code("12345a").is_err());

    assert!(validate_safe_identifier("adb-RZCX61WGS1X-Ap2Idy._adb-tls-connect._tcp", "t").is_ok());
    assert!(validate_safe_identifier("bad;id", "t").is_err());

    assert_eq!(parse_bridge_rc("RC=0\n").unwrap(), 0);
    assert!(parse_bridge_rc("ERR=SecurityException").is_err());
    assert!(parse_bridge_active_rc("ACTIVE_RC=true\n").unwrap());
}
