//! Lightweight user-space daemon (`yoinkerd`).
//! - Runs independently of CLI and TUI on a single-threaded Tokio current_thread runtime.
//! - Event-driven: BlueZ D-Bus signals, ADB `host:track-devices-l`, Avahi mDNS D-Bus,
//!   systemd-logind PrepareForSleep, NetworkManager StateChanged, and Unix IPC.
//! - Zero continuous polling; exponential backoff for failed ADB reconnects.

use crate::adb::protocol::{AdbConnectionState, AdbDeviceEntry, MdnsAdbService};
use crate::adb::{
    AdbClient, AdbMonitorEvent, discover_mdns_services, ensure_phone_connected,
    evaluate_phone_connection, spawn_adb_monitors,
};
use crate::android::adb_backend::AdbAndroidBackend;
use crate::android::{AndroidBluetoothController, AndroidBluetoothSnapshot, AndroidCapabilities};
use crate::audio::pipewire::PipeWireAudioBackend;
use crate::audio::{HostAudioBackend, HostAudioSnapshot};
use crate::bluetooth::bluez::{BluezBackend, spawn_bluez_monitor};
use crate::bluetooth::{BluetoothMonitorEvent, HostBluetoothBackend, HostBluetoothSnapshot};
use crate::config::{
    ConfiguredAudioDevice, PhoneIdentity, YoinkerConfig, YoinkerPaths, load_config, normalize_mac,
    save_config, slugify, write_atomic_file,
};
use crate::error::{Result, YoinkerError};
use crate::handoff::{
    AudioLocation, HandoffEngine, HandoffPhase, HandoffReport, derive_audio_location, now_unix_ms,
};
use crate::ipc::{
    DaemonEvent, DaemonStatusSnapshot, DoctorCheck, DoctorReport, IpcRequest, IpcResponse,
    bind_private_unix_socket, read_ipc_line, verify_peer_uid,
};
use crate::platform::PlatformEvent;
use std::collections::VecDeque;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast, mpsc, watch};

const MAX_RECENT_LOGS: usize = 200;
const MAX_RECENT_ERRORS: usize = 20;

/// Mutable daemon runtime state guarded by async mutex.
struct DaemonRuntimeState {
    started_at: Instant,
    config: YoinkerConfig,
    adb_devices: Vec<AdbDeviceEntry>,
    mdns_services: Vec<MdnsAdbService>,
    adb_state: AdbConnectionState,
    adb_transport: Option<String>,
    phone_endpoint: Option<String>,
    network_trusted: bool,
    active_networks: Vec<String>,
    android_caps: Option<AndroidCapabilities>,
    android_bt: Option<AndroidBluetoothSnapshot>,
    host_bt: HostBluetoothSnapshot,
    host_audio: HostAudioSnapshot,
    last_handoff: Option<HandoffReport>,
    recent_errors: VecDeque<String>,
    recent_logs: VecDeque<String>,
    reconnect_backoff_ms: u64,
    next_reconnect_at: Option<Instant>,
}

impl DaemonRuntimeState {
    fn new(config: YoinkerConfig) -> Self {
        let init_backoff = config.adb.initial_backoff_ms.max(1000);
        Self {
            started_at: Instant::now(),
            config,
            adb_devices: Vec::new(),
            mdns_services: Vec::new(),
            adb_state: AdbConnectionState::Disconnected,
            adb_transport: None,
            phone_endpoint: None,
            network_trusted: true,
            active_networks: Vec::new(),
            android_caps: None,
            android_bt: None,
            host_bt: HostBluetoothSnapshot::default(),
            host_audio: HostAudioSnapshot::default(),
            last_handoff: None,
            recent_errors: VecDeque::with_capacity(MAX_RECENT_ERRORS),
            recent_logs: VecDeque::with_capacity(MAX_RECENT_LOGS),
            reconnect_backoff_ms: init_backoff,
            next_reconnect_at: None,
        }
    }

    fn push_log(&mut self, msg: impl Into<String>, is_error: bool) -> String {
        let entry = format!("[{}] {}", now_unix_ms() / 1000, msg.into());
        if self.recent_logs.len() >= MAX_RECENT_LOGS {
            self.recent_logs.pop_front();
        }
        self.recent_logs.push_back(entry.clone());
        if is_error {
            if self.recent_errors.len() >= MAX_RECENT_ERRORS {
                self.recent_errors.pop_front();
            }
            self.recent_errors.push_back(entry.clone());
        }
        entry
    }

    fn to_status_snapshot(&self, handoff_phase: HandoffPhase) -> DaemonStatusSnapshot {
        let selected_phone = self.config.resolve_phone(None).cloned();
        let selected_device = self.config.resolve_device(None).cloned();
        let selected_device_location = if let Some(dev) = &selected_device {
            let pc_bt = self
                .host_bt
                .find_device(&dev.mac, dev.preferred_adapter.as_deref())
                .is_some_and(|d| d.connected);
            let pc_sink = self.host_audio.find_bluetooth_sink(&dev.mac).is_some();
            derive_audio_location(&dev.mac, self.android_bt.as_ref(), pc_bt, pc_sink)
        } else {
            AudioLocation::Unknown
        };

        DaemonStatusSnapshot {
            daemon_running: true,
            daemon_pid: std::process::id(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            selected_phone,
            adb_state: self.adb_state,
            adb_transport: self.adb_transport.clone(),
            phone_endpoint: self.phone_endpoint.clone(),
            network_trusted: self.network_trusted,
            active_networks: self.active_networks.clone(),
            android_capabilities: self.android_caps.clone(),
            android_bluetooth: self.android_bt.clone(),
            host_bluetooth: self.host_bt.clone(),
            host_audio: self.host_audio.clone(),
            selected_device,
            selected_device_location,
            handoff_phase,
            last_handoff: self.last_handoff.clone(),
            recent_errors: self.recent_errors.iter().cloned().collect(),
        }
    }
}

/// Core daemon coordinator owning backends, IPC server, and event subscriptions.
pub struct YoinkerDaemon {
    paths: YoinkerPaths,
    adb: AdbClient,
    android: Arc<dyn AndroidBluetoothController>,
    bluetooth: Arc<dyn HostBluetoothBackend>,
    audio: Arc<dyn HostAudioBackend>,
    handoff: Arc<HandoffEngine>,
    state: Arc<Mutex<DaemonRuntimeState>>,
    events_tx: broadcast::Sender<DaemonEvent>,
    shutdown_tx: watch::Sender<bool>,
}

impl YoinkerDaemon {
    pub fn new(paths: YoinkerPaths) -> Result<Arc<Self>> {
        paths.ensure_dirs()?;
        let (cfg, recovery_note) = load_config(&paths)?;
        let mut rt_state = DaemonRuntimeState::new(cfg);
        if let Some(note) = recovery_note {
            rt_state.push_log(note, true);
        }
        rt_state.push_log("yoinkerd initialized", false);

        let adb = AdbClient::new();
        let android: Arc<dyn AndroidBluetoothController> =
            Arc::new(AdbAndroidBackend::new(adb.clone()));
        let bluetooth: Arc<dyn HostBluetoothBackend> = Arc::new(BluezBackend::new());
        let audio: Arc<dyn HostAudioBackend> = Arc::new(PipeWireAudioBackend::new());
        let handoff = Arc::new(HandoffEngine::new());
        let (events_tx, _) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);

        Ok(Arc::new(Self {
            paths,
            adb,
            android,
            bluetooth,
            audio,
            handoff,
            state: Arc::new(Mutex::new(rt_state)),
            events_tx,
            shutdown_tx,
        }))
    }

    /// Run `yoinkerd` until graceful shutdown signal or IPC Shutdown.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let listener = bind_private_unix_socket(&self.paths.socket_path)?;
        let pid_str = format!("{}\n", std::process::id());
        let _ = write_atomic_file(&self.paths.pid_file, pid_str.as_bytes());

        // Forward HandoffEngine phase transitions to IPC subscribers
        {
            let mut phase_rx = self.handoff.subscribe_phase();
            let ev_tx = self.events_tx.clone();
            tokio::spawn(async move {
                while phase_rx.changed().await.is_ok() {
                    let phase = *phase_rx.borrow();
                    let _ = ev_tx.send(DaemonEvent::HandoffPhaseChanged { phase });
                }
            });
        }

        // Initial snapshot hydration (one-shot at startup)
        self.refresh_network_state().await;
        self.refresh_host_state().await;
        self.refresh_adb_and_maybe_reconnect(false).await;

        // Spawn zero-polling OS / BlueZ / ADB / Avahi event monitors
        let (adb_tx, mut adb_rx) = mpsc::channel::<AdbMonitorEvent>(32);
        spawn_adb_monitors(self.adb.clone(), adb_tx);

        let (bt_tx, mut bt_rx) = mpsc::channel::<BluetoothMonitorEvent>(32);
        spawn_bluez_monitor(bt_tx);

        let (plat_tx, mut plat_rx) = mpsc::channel::<PlatformEvent>(16);
        #[cfg(target_os = "linux")]
        crate::platform::linux::spawn_platform_monitors(plat_tx);
        #[cfg(not(target_os = "linux"))]
        let _ = plat_tx;

        let res = self
            .event_loop(listener, &mut adb_rx, &mut bt_rx, &mut plat_rx)
            .await;

        let _ = self.events_tx.send(DaemonEvent::DaemonStopping);
        let _ = fs::remove_file(&self.paths.socket_path);
        let _ = fs::remove_file(&self.paths.pid_file);
        res
    }

    async fn event_loop(
        self: &Arc<Self>,
        listener: UnixListener,
        adb_rx: &mut mpsc::Receiver<AdbMonitorEvent>,
        bt_rx: &mut mpsc::Receiver<BluetoothMonitorEvent>,
        plat_rx: &mut mpsc::Receiver<PlatformEvent>,
    ) -> Result<()> {
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        #[cfg(unix)]
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        #[cfg(unix)]
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

        loop {
            let next_wake = {
                let st = self.state.lock().await;
                st.next_reconnect_at
            };

            let sleep_fut = async {
                match next_wake {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(sleep_fut);

            let term_fut = async {
                #[cfg(unix)]
                {
                    tokio::select! {
                        _ = sigterm.recv() => {},
                        _ = sigint.recv() => {},
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
            };

            tokio::select! {
                _ = term_fut => {
                    tracing::info!("received termination signal; shutting down gracefully");
                    break;
                }
                res = shutdown_rx.changed() => {
                    if res.is_ok() && *shutdown_rx.borrow() {
                        tracing::info!("received IPC shutdown request");
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _)) => {
                            let daemon = Arc::clone(self);
                            tokio::spawn(async move {
                                daemon.handle_ipc_client(stream).await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!("IPC accept error: {e}");
                        }
                    }
                }
                Some(ev) = adb_rx.recv() => {
                    match ev {
                        AdbMonitorEvent::DevicesUpdated(devs) => {
                            {
                                let mut st = self.state.lock().await;
                                st.adb_devices = devs;
                            }
                            self.refresh_adb_and_maybe_reconnect(false).await;
                        }
                        AdbMonitorEvent::MdnsServiceChanged { added, instance_name, .. } => {
                            if added {
                                let matches_phone = {
                                    let st = self.state.lock().await;
                                    st.config.resolve_phone(None).is_some_and(|p| {
                                        p.mdns_service_name.as_deref() == Some(instance_name.as_str())
                                            || instance_name.contains(&p.hardware_serial)
                                    })
                                };
                                if matches_phone {
                                    self.reset_backoff_and_reconnect().await;
                                }
                            } else {
                                self.refresh_adb_and_maybe_reconnect(false).await;
                            }
                        }
                        AdbMonitorEvent::TrackStreamEnded(reason) => {
                            let mut st = self.state.lock().await;
                            let line = st.push_log(format!("ADB track stream ended: {reason}"), true);
                            let _ = self.events_tx.send(DaemonEvent::LogLine { line });
                        }
                    }
                }
                Some(_) = bt_rx.recv() => {
                    self.refresh_host_state().await;
                    self.emit_status_update().await;
                }
                Some(pev) = plat_rx.recv() => {
                    match pev {
                        PlatformEvent::SleepChanged { going_to_sleep: false } => {
                            {
                                let mut st = self.state.lock().await;
                                let line = st.push_log("system resumed from sleep; verifying ADB and BlueZ", false);
                                let _ = self.events_tx.send(DaemonEvent::LogLine { line });
                            }
                            self.refresh_network_state().await;
                            self.refresh_host_state().await;
                            self.reset_backoff_and_reconnect().await;
                        }
                        PlatformEvent::SleepChanged { going_to_sleep: true } => {
                            let mut st = self.state.lock().await;
                            st.next_reconnect_at = None;
                            st.push_log("system suspending", false);
                        }
                        PlatformEvent::NetworkChanged { online, active_connections } => {
                            let should_disconnect;
                            let should_reconnect;
                            {
                                let mut st = self.state.lock().await;
                                let trusted = crate::platform::NetworkState {
                                    online,
                                    active_connections: active_connections.clone(),
                                }
                                .is_trusted(&st.config.adb.trusted_networks);
                                st.network_trusted = trusted;
                                st.active_networks = active_connections;
                                should_disconnect = !trusted;
                                should_reconnect = trusted && online;
                            }
                            if should_disconnect {
                                self.disconnect_adb_for_policy().await;
                            } else if should_reconnect {
                                self.reset_backoff_and_reconnect().await;
                            }
                            self.emit_status_update().await;
                        }
                    }
                }
                _ = &mut sleep_fut => {
                    self.refresh_adb_and_maybe_reconnect(true).await;
                }
            }
        }
        Ok(())
    }

    async fn handle_ipc_client(self: &Arc<Self>, stream: UnixStream) {
        if let Err(e) = verify_peer_uid(&stream) {
            tracing::warn!("{e}");
            return;
        }
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let line = match read_ipc_line(&mut reader).await {
            Ok(Some(l)) => l,
            Ok(None) => return,
            Err(e) => {
                let _ = write_json_line(
                    &mut write_half,
                    &IpcResponse::Error {
                        code: "invalid_ipc".into(),
                        message: e.to_string(),
                    },
                )
                .await;
                return;
            }
        };

        let req: IpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = write_json_line(
                    &mut write_half,
                    &IpcResponse::Error {
                        code: "invalid_request".into(),
                        message: format!("malformed IPC JSON: {e}"),
                    },
                )
                .await;
                return;
            }
        };

        if matches!(req, IpcRequest::SubscribeEvents) {
            let mut rx = self.events_tx.subscribe();
            let initial = {
                let st = self.state.lock().await;
                st.to_status_snapshot(self.handoff.current_phase())
            };
            if write_json_line(
                &mut write_half,
                &DaemonEvent::StatusUpdated(Box::new(initial)),
            )
            .await
            .is_err()
            {
                return;
            }
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if write_json_line(&mut write_half, &ev).await.is_err() {
                            break;
                        }
                        if matches!(ev, DaemonEvent::DaemonStopping) {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            return;
        }

        let resp = self.dispatch_request(req).await;
        let _ = write_json_line(&mut write_half, &resp).await;
    }

    async fn dispatch_request(self: &Arc<Self>, req: IpcRequest) -> IpcResponse {
        match req {
            IpcRequest::Ping => IpcResponse::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
            },
            IpcRequest::GetStatus { refresh } => {
                if refresh {
                    self.refresh_network_state().await;
                    self.refresh_host_state().await;
                    self.refresh_adb_and_maybe_reconnect(false).await;
                    self.refresh_android_snapshot().await;
                }
                let st = self.state.lock().await;
                IpcResponse::Status(Box::new(
                    st.to_status_snapshot(self.handoff.current_phase()),
                ))
            }
            IpcRequest::Yoink { device } => self.handle_handoff(true, device.as_deref()).await,
            IpcRequest::Yeet { device } => self.handle_handoff(false, device.as_deref()).await,
            IpcRequest::Toggle { device } => self.handle_toggle(device.as_deref()).await,
            IpcRequest::ConnectPhone { phone } => {
                if let Some(q) = phone {
                    let mut st = self.state.lock().await;
                    if let Some(p) = st.config.resolve_phone(Some(&q)).cloned() {
                        st.config.selected_phone_id = Some(p.id);
                        let _ = save_config(&self.paths, &st.config);
                    } else {
                        return err_resp("not_found", format!("configured phone '{q}' not found"));
                    }
                }
                match self.connect_selected_phone().await {
                    Ok(msg) => IpcResponse::Ack { message: msg },
                    Err(e) => err_from(e),
                }
            }
            IpcRequest::DisconnectPhone => {
                self.disconnect_adb_for_policy().await;
                IpcResponse::Ack {
                    message: "disconnected wireless ADB transport".into(),
                }
            }
            IpcRequest::ReconnectPhone => {
                self.reset_backoff_and_reconnect().await;
                let st = self.state.lock().await;
                IpcResponse::Status(Box::new(
                    st.to_status_snapshot(self.handoff.current_phase()),
                ))
            }
            IpcRequest::PairPhone {
                endpoint,
                pairing_code,
            } => match self.handle_pair(endpoint.as_deref(), &pairing_code).await {
                Ok(identity) => IpcResponse::Paired(identity),
                Err(e) => err_from(e),
            },
            IpcRequest::ListPhones => {
                let st = self.state.lock().await;
                IpcResponse::Phones {
                    selected_id: st.config.selected_phone_id.clone(),
                    phones: st.config.phones.clone(),
                }
            }
            IpcRequest::SelectPhone { query } => {
                let mut st = self.state.lock().await;
                if let Some(p) = st.config.resolve_phone(Some(&query)).cloned() {
                    st.config.selected_phone_id = Some(p.id.clone());
                    if let Err(e) = save_config(&self.paths, &st.config) {
                        return err_from(e);
                    }
                    drop(st);
                    self.reset_backoff_and_reconnect().await;
                    IpcResponse::Ack {
                        message: format!(
                            "selected phone '{}' ({})",
                            p.display_name, p.hardware_serial
                        ),
                    }
                } else {
                    err_resp("not_found", format!("phone '{query}' not found in config"))
                }
            }
            IpcRequest::ListDevices => {
                self.refresh_host_state().await;
                self.refresh_android_snapshot().await;
                let st = self.state.lock().await;
                IpcResponse::Devices {
                    selected_id: st.config.selected_device_id.clone(),
                    devices: st.config.devices.clone(),
                    android: st.android_bt.clone(),
                    host: st.host_bt.clone(),
                }
            }
            IpcRequest::SelectDevice { query } => {
                let mut st = self.state.lock().await;
                if let Some(d) = st.config.resolve_device(Some(&query)).cloned() {
                    st.config.selected_device_id = Some(d.id.clone());
                    if let Err(e) = save_config(&self.paths, &st.config) {
                        return err_from(e);
                    }
                    drop(st);
                    self.emit_status_update().await;
                    IpcResponse::Ack {
                        message: format!("selected audio device '{}' ({})", d.name, d.mac),
                    }
                } else {
                    err_resp(
                        "not_found",
                        format!("audio device '{query}' not configured"),
                    )
                }
            }
            IpcRequest::RegisterDevice {
                name,
                mac,
                kind,
                multipoint,
                select,
            } => {
                let mac = match normalize_mac(&mac) {
                    Ok(m) => m,
                    Err(e) => return err_from(e),
                };
                let dev = ConfiguredAudioDevice {
                    id: slugify(&name),
                    name: name.clone(),
                    mac: mac.clone(),
                    kind,
                    multipoint,
                    preferred_adapter: None,
                };
                let mut st = self.state.lock().await;
                if let Err(e) = st.config.upsert_device(dev, select) {
                    return err_from(e);
                }
                if let Err(e) = save_config(&self.paths, &st.config) {
                    return err_from(e);
                }
                drop(st);
                self.emit_status_update().await;
                IpcResponse::Ack {
                    message: format!("saved audio device '{name}' ({mac})"),
                }
            }
            IpcRequest::ReloadConfig => match load_config(&self.paths) {
                Ok((cfg, _)) => {
                    {
                        let mut st = self.state.lock().await;
                        st.config = cfg;
                        st.push_log("reloaded config.toml", false);
                    }
                    self.refresh_network_state().await;
                    self.refresh_adb_and_maybe_reconnect(false).await;
                    IpcResponse::Ack {
                        message: "configuration reloaded".into(),
                    }
                }
                Err(e) => err_from(e),
            },
            IpcRequest::GetLogs { limit } => {
                let st = self.state.lock().await;
                let total = st.recent_logs.len();
                let skip = total.saturating_sub(limit);
                IpcResponse::Logs {
                    lines: st.recent_logs.iter().skip(skip).cloned().collect(),
                }
            }
            IpcRequest::Doctor => IpcResponse::Doctor(Box::new(self.run_doctor().await)),
            IpcRequest::Shutdown => {
                let _ = self.shutdown_tx.send(true);
                IpcResponse::Ack {
                    message: "yoinkerd shutting down".into(),
                }
            }
            IpcRequest::SubscribeEvents => {
                err_resp("internal", "unexpected subscribe in unary path")
            }
        }
    }

    async fn handle_handoff(
        self: &Arc<Self>,
        is_yoink: bool,
        device_query: Option<&str>,
    ) -> IpcResponse {
        // Refresh fresh host & ADB state (reconnecting on-demand if needed) before handoff
        self.refresh_host_state().await;
        self.refresh_adb_and_maybe_reconnect(true).await;

        let (phone, adb_state, transport, device, routing) = {
            let st = self.state.lock().await;
            let phone = st.config.resolve_phone(None).cloned();
            let device = match st.config.resolve_device(device_query).cloned() {
                Some(d) => d,
                None => {
                    return err_resp(
                        "invalid_input",
                        "no configured Bluetooth audio device found; run 'yoinker setup' or 'yoinker select-device'",
                    );
                }
            };
            (
                phone,
                st.adb_state,
                st.adb_transport.clone(),
                device,
                st.config.audio.clone(),
            )
        };

        let result = if is_yoink {
            self.handoff
                .yoink(
                    phone.as_ref(),
                    adb_state,
                    transport.as_deref(),
                    &device,
                    &routing,
                    self.android.as_ref(),
                    self.bluetooth.as_ref(),
                    self.audio.as_ref(),
                )
                .await
        } else {
            self.handoff
                .yeet(
                    phone.as_ref(),
                    adb_state,
                    transport.as_deref(),
                    &device,
                    &routing,
                    self.android.as_ref(),
                    self.bluetooth.as_ref(),
                    self.audio.as_ref(),
                )
                .await
        };

        self.refresh_host_state().await;
        self.refresh_android_snapshot().await;

        match result {
            Ok(report) => {
                {
                    let mut st = self.state.lock().await;
                    let line = st.push_log(
                        format!("{} ({}ms)", report.summary, report.elapsed_ms),
                        false,
                    );
                    st.last_handoff = Some(report.clone());
                    let _ = self.events_tx.send(DaemonEvent::LogLine { line });
                }
                self.emit_status_update().await;
                IpcResponse::Handoff(Box::new(report))
            }
            Err(e) => {
                {
                    let mut st = self.state.lock().await;
                    let line = st.push_log(format!("handoff error: {e}"), true);
                    let _ = self.events_tx.send(DaemonEvent::LogLine { line });
                }
                self.emit_status_update().await;
                err_from(e)
            }
        }
    }

    async fn handle_toggle(self: &Arc<Self>, device_query: Option<&str>) -> IpcResponse {
        self.refresh_host_state().await;
        self.refresh_android_snapshot().await;
        let go_yoink = {
            let st = self.state.lock().await;
            let Some(dev) = st.config.resolve_device(device_query) else {
                return err_resp("invalid_input", "no Bluetooth audio device configured");
            };
            let pc_bt = st
                .host_bt
                .find_device(&dev.mac, dev.preferred_adapter.as_deref())
                .is_some_and(|d| d.connected);
            let pc_sink = st.host_audio.find_bluetooth_sink(&dev.mac).is_some();
            let loc = derive_audio_location(&dev.mac, st.android_bt.as_ref(), pc_bt, pc_sink);
            match loc {
                AudioLocation::Computer => false, // yeet back to phone
                AudioLocation::BothMultipoint => {
                    // If PC currently has default sink, yeet to phone; otherwise yoink to PC
                    !st.host_audio
                        .find_bluetooth_sink(&dev.mac)
                        .is_some_and(|s| s.is_default)
                }
                AudioLocation::Phone | AudioLocation::Disconnected | AudioLocation::Unknown => true,
            }
        };
        self.handle_handoff(go_yoink, device_query).await
    }

    async fn handle_pair(
        self: &Arc<Self>,
        endpoint: Option<&str>,
        pairing_code: &str,
    ) -> Result<PhoneIdentity> {
        let target_ep = if let Some(ep) = endpoint {
            ep.to_string()
        } else {
            let svcs = discover_mdns_services(&self.adb, "_adb-tls-pairing._tcp").await?;
            let svc = svcs.into_iter().next().ok_or_else(|| {
                YoinkerError::Adb(
                    "no _adb-tls-pairing._tcp service discovered; open 'Pair device with pairing code' on phone or pass --endpoint <ip:port>".into(),
                )
            })?;
            svc.endpoint()
        };

        let guid = self.adb.pair(&target_ep, pairing_code).await?;
        let mdns_connect = discover_mdns_services(&self.adb, "_adb-tls-connect._tcp").await?;
        if let Some(svc) = mdns_connect
            .iter()
            .find(|s| guid.as_deref().is_some_and(|g| s.instance_name == g))
        {
            let _ = self.adb.connect(&svc.endpoint()).await;
        } else if let Some(svc) = mdns_connect.first()
            && guid.is_none()
        {
            let _ = self.adb.connect(&svc.endpoint()).await;
        }

        tokio::time::sleep(Duration::from_millis(400)).await;
        let devs = self.adb.list_devices().await?;
        let matched = devs
            .iter()
            .find(|d| {
                guid.as_deref()
                    .is_some_and(|g| d.mdns_instance_name() == Some(g))
            })
            .or_else(|| devs.iter().find(|d| d.state == crate::adb::protocol::AdbTransportState::Device))
            .ok_or_else(|| {
                YoinkerError::PhoneDisconnected(
                    "paired successfully, but no authorized connect transport appeared yet; ensure Wireless debugging is enabled".into(),
                )
            })?;

        let mut identity = self.adb.read_phone_identity(&matched.serial).await?;
        if identity.mdns_service_name.is_none() {
            identity.mdns_service_name = guid;
        }

        {
            let mut st = self.state.lock().await;
            st.config.upsert_phone(identity.clone(), true)?;
            save_config(&self.paths, &st.config)?;
            st.push_log(
                format!(
                    "paired phone {} ({})",
                    identity.display_name, identity.hardware_serial
                ),
                false,
            );
        }
        self.refresh_adb_and_maybe_reconnect(false).await;
        self.refresh_android_snapshot().await;
        self.emit_status_update().await;
        Ok(identity)
    }

    async fn connect_selected_phone(self: &Arc<Self>) -> Result<String> {
        let (phone, trusted) = {
            let st = self.state.lock().await;
            (st.config.resolve_phone(None).cloned(), st.network_trusted)
        };
        let phone = phone.ok_or_else(|| {
            YoinkerError::InvalidInput("no configured phone; run 'yoinker pair' first".into())
        })?;
        let (state, transport, ep) = ensure_phone_connected(&self.adb, &phone, trusted).await?;
        {
            let mut st = self.state.lock().await;
            st.adb_state = state;
            st.adb_transport = Some(transport.clone());
            st.phone_endpoint = ep;
            st.next_reconnect_at = None;
            st.reconnect_backoff_ms = st.config.adb.initial_backoff_ms.max(1000);
        }
        self.refresh_android_snapshot().await;
        self.emit_status_update().await;
        Ok(format!(
            "connected to {} via {}",
            phone.display_name, transport
        ))
    }

    async fn disconnect_adb_for_policy(self: &Arc<Self>) {
        let endpoints: Vec<String> = {
            let mut st = self.state.lock().await;
            let mut eps = Vec::new();
            if let Some(ep) = st.phone_endpoint.take() {
                eps.push(ep);
            }
            if let Some(t) = st.adb_transport.take()
                && !t.ends_with("._adb-tls-connect._tcp")
                && !eps.contains(&t)
            {
                eps.push(t);
            }
            st.adb_state = if st.network_trusted {
                AdbConnectionState::Disconnected
            } else {
                AdbConnectionState::BlockedByNetworkPolicy
            };
            st.next_reconnect_at = None;
            st.android_bt = None;
            eps
        };
        for ep in endpoints {
            let _ = self.adb.disconnect_endpoint(&ep).await;
        }
    }

    async fn reset_backoff_and_reconnect(self: &Arc<Self>) {
        {
            let mut st = self.state.lock().await;
            st.reconnect_backoff_ms = st.config.adb.initial_backoff_ms.max(1000);
            st.next_reconnect_at = None;
        }
        self.refresh_adb_and_maybe_reconnect(true).await;
        self.refresh_android_snapshot().await;
        self.emit_status_update().await;
    }

    async fn refresh_network_state(self: &Arc<Self>) {
        let plat = crate::platform::current_platform();
        if let Ok(net) = plat.query_network_state().await {
            let mut st = self.state.lock().await;
            st.network_trusted = net.is_trusted(&st.config.adb.trusted_networks);
            st.active_networks = net.active_connections;
        }
    }

    async fn refresh_host_state(self: &Arc<Self>) {
        if let Ok(bt) = self.bluetooth.snapshot().await {
            let mut st = self.state.lock().await;
            st.host_bt = bt;
        }
        if let Ok(audio) = self.audio.snapshot().await {
            let mut st = self.state.lock().await;
            st.host_audio = audio;
        }
    }

    async fn refresh_android_snapshot(self: &Arc<Self>) {
        let (state, transport) = {
            let st = self.state.lock().await;
            (st.adb_state, st.adb_transport.clone())
        };
        if state != AdbConnectionState::Connected {
            return;
        }
        let Some(t) = transport else {
            return;
        };
        if let Ok(snap) = self.android.query_bluetooth_state(&t).await {
            let mut st = self.state.lock().await;
            st.android_bt = Some(snap);
        }
        let need_caps = {
            let st = self.state.lock().await;
            st.android_caps.is_none()
        };
        if need_caps && let Ok(caps) = self.android.probe_capabilities(&t).await {
            let mut st = self.state.lock().await;
            st.android_caps = Some(caps);
        }
    }

    async fn refresh_adb_and_maybe_reconnect(self: &Arc<Self>, try_connect: bool) {
        if let Ok(devs) = self.adb.list_devices().await {
            let mut st = self.state.lock().await;
            st.adb_devices = devs;
        }
        if let Ok(mdns) = discover_mdns_services(&self.adb, "_adb-tls-connect._tcp").await {
            let mut st = self.state.lock().await;
            st.mdns_services = mdns;
        }

        let (phone_opt, devs, mdns, trusted, auto_recon) = {
            let mut st = self.state.lock().await;
            let phone = st.config.resolve_phone(None).cloned();
            let trusted = st.network_trusted;
            let auto_recon = st.config.adb.auto_reconnect;
            if let Some(p) = &phone {
                let (state, transport, ep) =
                    evaluate_phone_connection(p, &st.adb_devices, &st.mdns_services, trusted);
                st.adb_state = state;
                st.adb_transport = transport;
                st.phone_endpoint = ep;
                if state == AdbConnectionState::Connected {
                    st.reconnect_backoff_ms = st.config.adb.initial_backoff_ms.max(1000);
                    st.next_reconnect_at = None;
                }
            } else {
                st.adb_state = AdbConnectionState::Disconnected;
                st.adb_transport = None;
                st.phone_endpoint = None;
                st.next_reconnect_at = None;
            }
            (
                phone,
                st.adb_devices.clone(),
                st.mdns_services.clone(),
                trusted,
                auto_recon,
            )
        };

        let Some(phone) = phone_opt else {
            return;
        };

        let cur_state = {
            let st = self.state.lock().await;
            st.adb_state
        };

        if cur_state != AdbConnectionState::Connected
            && cur_state != AdbConnectionState::Unauthorized
            && trusted
            && auto_recon
        {
            if try_connect {
                match ensure_phone_connected(&self.adb, &phone, trusted).await {
                    Ok((new_state, t, ep)) => {
                        let mut st = self.state.lock().await;
                        st.adb_state = new_state;
                        st.adb_transport = Some(t);
                        st.phone_endpoint = ep;
                        st.reconnect_backoff_ms = st.config.adb.initial_backoff_ms.max(1000);
                        st.next_reconnect_at = None;
                        st.push_log(format!("reconnected to {}", phone.display_name), false);
                        drop(st);
                        self.refresh_android_snapshot().await;
                    }
                    Err(e) => {
                        let mut st = self.state.lock().await;
                        if matches!(e, YoinkerError::AdbUnauthorized(_)) {
                            st.adb_state = AdbConnectionState::Unauthorized;
                            st.next_reconnect_at = None;
                        } else {
                            let wait = st.reconnect_backoff_ms;
                            let max = st.config.adb.max_backoff_ms.max(wait);
                            st.next_reconnect_at =
                                Some(Instant::now() + Duration::from_millis(wait));
                            st.reconnect_backoff_ms = (wait * 2).min(max);
                        }
                        st.push_log(format!("reconnect failed: {e}"), true);
                    }
                }
            } else {
                let mut st = self.state.lock().await;
                if st.next_reconnect_at.is_none() {
                    let wait = st.reconnect_backoff_ms;
                    st.next_reconnect_at = Some(Instant::now() + Duration::from_millis(wait));
                }
            }
        } else if cur_state == AdbConnectionState::Connected {
            self.refresh_android_snapshot().await;
        }
        let _ = (devs, mdns);
    }

    async fn emit_status_update(self: &Arc<Self>) {
        let snap = {
            let st = self.state.lock().await;
            st.to_status_snapshot(self.handoff.current_phase())
        };
        let _ = self
            .events_tx
            .send(DaemonEvent::StatusUpdated(Box::new(snap)));
    }

    async fn run_doctor(self: &Arc<Self>) -> DoctorReport {
        let mut checks = Vec::new();

        let adb_ver = self.adb.version().await;
        checks.push(DoctorCheck {
            name: "ADB binary".into(),
            ok: adb_ver.is_ok(),
            detail: adb_ver.unwrap_or_else(|e| e.to_string()),
        });

        let mdns_services = discover_mdns_services(&self.adb, "_adb-tls-connect._tcp")
            .await
            .unwrap_or_default();
        checks.push(DoctorCheck {
            name: "mDNS wireless ADB discovery".into(),
            ok: !mdns_services.is_empty(),
            detail: if mdns_services.is_empty() {
                "no _adb-tls-connect._tcp services found on LAN".into()
            } else {
                format!("found {} service(s)", mdns_services.len())
            },
        });

        self.refresh_host_state().await;
        self.refresh_adb_and_maybe_reconnect(false).await;
        let (adb_state, transport, bt, audio, trusted) = {
            let st = self.state.lock().await;
            (
                st.adb_state,
                st.adb_transport.clone(),
                st.host_bt.clone(),
                st.host_audio.clone(),
                st.network_trusted,
            )
        };

        checks.push(DoctorCheck {
            name: "Trusted network policy".into(),
            ok: trusted,
            detail: if trusted {
                "current network permitted".into()
            } else {
                "current network is NOT in trusted_networks".into()
            },
        });

        checks.push(DoctorCheck {
            name: "Configured phone ADB transport".into(),
            ok: adb_state == AdbConnectionState::Connected,
            detail: format!("state={adb_state:?}, transport={transport:?}"),
        });

        if let Some(t) = transport
            .as_deref()
            .filter(|_| adb_state == AdbConnectionState::Connected)
        {
            match self.android.probe_capabilities(t).await {
                Ok(caps) => {
                    checks.push(DoctorCheck {
                        name: "Android Bluetooth capability probe".into(),
                        ok: caps.can_connect_device && caps.can_disconnect_device,
                        detail: format!(
                            "Android {} (SDK {}), OneUI={:?}, connect={}, disconnect={}, bridge={}, limitation={:?}",
                            caps.android_release,
                            caps.sdk_int,
                            caps.oneui_version,
                            caps.can_connect_device,
                            caps.can_disconnect_device,
                            caps.app_process_bridge_available,
                            caps.limitation_reason
                        ),
                    });
                }
                Err(e) => {
                    checks.push(DoctorCheck {
                        name: "Android Bluetooth capability probe".into(),
                        ok: false,
                        detail: e.to_string(),
                    });
                }
            }
        }

        checks.push(DoctorCheck {
            name: "BlueZ D-Bus adapter".into(),
            ok: bt.any_adapter_ready(),
            detail: format!(
                "{} adapter(s), {} paired device(s)",
                bt.adapters.len(),
                bt.devices.iter().filter(|d| d.paired).count()
            ),
        });

        checks.push(DoctorCheck {
            name: "PipeWire / WirePlumber".into(),
            ok: audio.available,
            detail: format!(
                "{} sink(s), default={:?}",
                audio.sinks.len(),
                audio.default_sink_name
            ),
        });

        let overall_ok = checks.iter().all(|c| c.ok);
        DoctorReport {
            checks,
            mdns_services,
            overall_ok,
        }
    }
}

async fn write_json_line<T: serde::Serialize>(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    value: &T,
) -> std::io::Result<()> {
    let json = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writer.write_all(json.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

fn err_resp(code: &str, message: impl Into<String>) -> IpcResponse {
    IpcResponse::Error {
        code: code.to_string(),
        message: message.into(),
    }
}

fn err_from(err: YoinkerError) -> IpcResponse {
    let code = match err {
        YoinkerError::InvalidInput(_) => "invalid_input",
        YoinkerError::AdbUnauthorized(_) => "adb_unauthorized",
        YoinkerError::PhoneDisconnected(_) => "phone_disconnected",
        YoinkerError::UntrustedNetwork(_) => "untrusted_network",
        YoinkerError::AndroidUnsupported(_) => "android_unsupported",
        YoinkerError::Bluetooth(_) => "bluetooth",
        YoinkerError::Audio(_) => "audio",
        YoinkerError::HandoffBusy(_) => "handoff_busy",
        YoinkerError::HandoffFailed(_) => "handoff_failed",
        _ => "error",
    };
    IpcResponse::Error {
        code: code.to_string(),
        message: err.to_string(),
    }
}
