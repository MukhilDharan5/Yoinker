# Yoinker Implementation Progress

Last updated: 2026-12-03

## Environment & Device Research Findings

- **Host OS**: Fedora Linux 45 (Workstation Edition), kernel `7.3.6-300.fc45.x86_64`, GNOME Wayland, PipeWire `1.6.12`, WirePlumber, BlueZ (`org.bluez`), Avahi (`org.freedesktop.Avahi`), NetworkManager (`org.freedesktop.NetworkManager`), `systemd-logind`.
- **Toolchain**: `rustc 1.100.0`, `cargo 1.100.0`, `cargo-clippy`, `rustfmt`, `adb` (`Version 37.0.0p1-android-tools`).
- **Local BlueZ Devices**:
  - Adapter `/org/bluez/hci0` (`38:D5:7A:39:1E:BA`, `fedora`)
  - Paired: `Airdopes 141` (`DC:AD:CC:AC:AF:7F`), `Buds 360` (`41:42:24:72:EB:99`)
- **Connected Android Test Device**:
  - Model: Samsung Galaxy M35 5G (`SM-M356B`), product `m35xins`, device `m35x`, serial `RZCX61WGS1X`
  - OS: Android 17 (API `37`), One UI 9 (`ro.build.version.oneui=90000`)
  - Wireless ADB mDNS: `_adb-tls-connect._tcp` (`adb-RZCX61WGS1X-Ap2Idy`, `192.168.1.122:33809`, TXT `name=SM-M356B`, `api=37.0`, `v=2.0`, `serial=RZCX61WGS1X`, `given_name=Galaxy M35 5G`)
  - Verified ADB shell (`uid=2000`, `u:r:shell:s0`) capabilities:
    - `cmd bluetooth_manager` only exposes `enable`, `disable`, `enableBle`, `disableBle`, `factoryReset`, `wait-for-state`. No per-device connect/disconnect shell command exists.
    - `com.android.shell` holds `BLUETOOTH_CONNECT`, `BLUETOOTH_PRIVILEGED`, `BLUETOOTH_STACK`, `BLUETOOTH_ADMIN`, `BLUETOOTH`, `MODIFY_AUDIO_ROUTING`.
    - SELinux places both `shell` and `bluetooth` in `appdomain` and allows `binder (call transfer)` between them.
    - `app_process` initialized with `Looper.prepareMainLooper()` + `ActivityThread.initializeMainlineModules()` + `ActivityThread.systemMain().getSystemContext().createPackageContext("com.android.shell", 0)` -> `BluetoothManager.getAdapter()` successfully returns unmasked bonded devices, state, and invokes `@SystemApi` `BluetoothDevice.connect()` / `disconnect()` / `BluetoothAdapter.setActiveDevice()` without installing a companion APK or requiring root.
    - `dumpsys bluetooth_manager` masks MAC addresses (`XX:XX:XX:XX:AF:7F`), whereas `app_process` bridge returns full MACs and `dumpsys bluetooth_manager` provides detailed per-profile state machines (`A2dpStateMachine`, `HeadsetStateMachine`, `BluetoothActiveDeviceManager`).

## Checklist

- [x] Research local environment, BlueZ, PipeWire, and Android 17 / One UI 9 Bluetooth capabilities
- [x] Cargo workspace setup (`Cargo.toml`, `error`, `config`, `platform`)
- [x] Reproducible `YoinkerBtBridge` DEX generator + `src/android/` capability-probing backend
- [x] Persistent wireless ADB manager (`src/adb/`) with mDNS + `host:track-devices-l`
- [x] Native BlueZ D-Bus backend (`src/bluetooth/`) and PipeWire/WirePlumber backend (`src/audio/`)
- [x] Deterministic handoff state machine (`src/handoff/`) with multipoint & rollback
- [x] Unix socket IPC (`src/ipc/`) + lightweight `yoinkerd` daemon (`src/daemon/`)
- [x] Full `yoinker` CLI (`src/cli/`) + event-driven Ratatui TUI (`src/tui/`)
- [x] Installation scripts, systemd user service, shell completions, and documentation
- [x] Comprehensive mock test suite, `clippy`, `rustfmt`, release build, live read-only device checks, and resource benchmarks
- [x] Live Airdopes 141 handoff from Galaxy M35 5G to computer and back, including checks with the earbuds already at the requested destination. [Live handoff verification](docs/performance.md#live-earbud-handoff-verification)
