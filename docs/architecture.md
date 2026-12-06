# Architecture

Yoinker is a Rust crate with two Linux executables. The `yoinker` CLI and terminal UI send requests to `yoinkerd`, a per-user daemon that owns device state and executes handoffs. Initial setup and pairing can run before the daemon starts.

## Components

| Component | Responsibility |
|---|---|
| [Daemon](../src/daemon/mod.rs) | Tracks the selected phone and audio device, manages reconnects, and publishes status and log events |
| [IPC](../src/ipc/mod.rs) | Exchanges newline-delimited JSON over a local Unix socket and checks the peer UID |
| [Wireless ADB](../src/adb/mod.rs) | Discovers wireless debugging services, tracks ADB transports, and sends phone-specific commands through the system ADB server |
| [Android Bluetooth](../src/android/adb_backend.rs) | Probes shell capabilities, queries Bluetooth state, and runs the embedded per-device control bridge |
| [BlueZ](../src/bluetooth/bluez.rs) | Observes adapters and paired devices and connects or disconnects the selected device over D-Bus |
| [PipeWire](../src/audio/pipewire.rs) | Reads audio state from `pw-dump` and sets the default output with `wpctl` |
| [Platform integration](../src/platform/linux.rs) | Listens for sleep and network events through logind and NetworkManager and manages the systemd user service |
| [Configuration](../src/config/mod.rs) | Resolves XDG paths, validates configuration, and saves it atomically with backup recovery |

The daemon runs on a single-threaded Tokio runtime. ADB transport updates, Avahi discovery events, BlueZ device changes, and OS events drive state refreshes. Failed auto-connect attempts use a backoff timer.

## Handoff lifecycle

1. **Check prerequisites.** The engine checks ADB and current Bluetooth state before changing a connection. If the device is already usable on the destination, the engine can finish without reconnecting it.
2. **Connect the destination.** A single-point handoff releases the source connection when needed. For a device marked as multipoint, Yoinker tries to keep the phone connected when connecting Linux. If that connection fails, it can disconnect the phone and retry. When both hosts are connected and the destination is Android, Yoinker first tries to make the device active on the phone.
3. **Verify the connection and configure audio.** The Linux path checks the Bluetooth connection, waits for a PipeWire output, and can make it the default. Android connection changes are verified by querying device state again.
4. **Complete or recover.** The engine reports elapsed time and stage timings for completed operations. If a supported failure occurs after the source was disconnected and rollback is enabled, Yoinker attempts to restore the original connection.

The [handoff engine](../src/handoff/mod.rs) serializes handoffs so concurrent CLI or TUI requests cannot change the same routing state at the same time. The [handoff tests](../tests/handoff_tests.rs) use mock backends to exercise the state machine and recovery.

## Platform boundary

Linux provides the current Bluetooth, audio, service, and IPC implementations. The shared engine depends on backend traits. Windows has a [platform stub](../src/platform/windows.rs) and would require host Bluetooth, audio, service, and IPC implementations.
