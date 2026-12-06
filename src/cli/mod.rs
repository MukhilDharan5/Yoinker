//! Clap command-line interface for `yoinker`.

use crate::adb::{AdbClient, discover_mdns_services, validate_pairing_code};
use crate::android::AndroidBluetoothController;
use crate::android::adb_backend::AdbAndroidBackend;
use crate::bluetooth::HostBluetoothBackend;
use crate::bluetooth::bluez::BluezBackend;
use crate::config::{
    AudioDeviceKind, ConfiguredAudioDevice, YoinkerPaths, load_config, normalize_mac, save_config,
    slugify,
};
use crate::error::{Result, YoinkerError, YoinkerExitCode};
use crate::ipc::{
    DaemonEvent, IpcRequest, IpcResponse, read_ipc_line, send_ipc_request, subscribe_ipc_events,
};
use crate::platform::current_platform;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[derive(Parser, Debug)]
#[command(
    name = "yoinker",
    version,
    about = "Wireless Bluetooth audio handoff between Android and Linux via wireless ADB and BlueZ"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Guided setup: checks dependencies, detects phone/headset, and writes config.toml
    Setup,
    /// Pair a phone via modern TLS wireless ADB debugging
    Pair {
        /// Optional pairing ip:port (discovers _adb-tls-pairing._tcp via mDNS if omitted)
        #[arg(long)]
        endpoint: Option<String>,
        /// 6-digit wireless pairing code (prompts interactively if omitted; never stored)
        #[arg(long)]
        code: Option<String>,
    },
    /// Connect to the configured phone (or specified phone) over wireless ADB
    Connect { phone: Option<String> },
    /// Disconnect Yoinker's wireless ADB transport for the configured phone
    Disconnect,
    /// Re-discover and reconnect the configured phone over wireless ADB
    Reconnect,
    /// List configured and mDNS-discovered phones
    Phones {
        #[arg(long)]
        json: bool,
    },
    /// List configured, BlueZ-paired, and Android-bonded Bluetooth audio devices
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Select the active phone by ID, name, or hardware serial
    SelectPhone { phone: String },
    /// Select or register a Bluetooth audio device
    SelectDevice {
        /// Device ID, name, or MAC address
        device: String,
        /// Register/update this device with explicit MAC if not already in config.toml
        #[arg(long)]
        mac: Option<String>,
        #[arg(long, value_enum, default_value_t = DeviceKindArg::Headphones)]
        kind: DeviceKindArg,
        #[arg(long)]
        multipoint: bool,
    },
    /// Transfer Bluetooth audio from phone to computer
    Yoink {
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Yeet Bluetooth audio from computer back to phone
    Yeet {
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Toggle Bluetooth audio between phone and computer
    Toggle {
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show current phone, ADB, BlueZ, PipeWire, and daemon status
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        refresh: bool,
    },
    /// Stream real-time daemon state and handoff events
    Watch {
        #[arg(long)]
        json: bool,
    },
    /// Open the lightweight Ratatui terminal interface
    Tui,
    /// Manage the background yoinkerd daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Enable or disable login autostart via systemd user service
    Autostart {
        #[command(subcommand)]
        action: AutostartAction,
    },
    /// Inspect or modify configuration
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Show recent daemon logs
    Logs {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        follow: bool,
    },
    /// Run diagnostic checks on ADB, mDNS, Android permissions, BlueZ, and PipeWire
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completions (bash, zsh, fish)
    Completions {
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Print version information
    Version,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum DeviceKindArg {
    Headphones,
    Earbuds,
    Speaker,
}

impl From<DeviceKindArg> for AudioDeviceKind {
    fn from(value: DeviceKindArg) -> Self {
        match value {
            DeviceKindArg::Headphones => AudioDeviceKind::Headphones,
            DeviceKindArg::Earbuds => AudioDeviceKind::Earbuds,
            DeviceKindArg::Speaker => AudioDeviceKind::Speaker,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

#[derive(Subcommand, Debug)]
pub enum DaemonAction {
    Start,
    Stop,
    Restart,
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum AutostartAction {
    Enable,
    Disable,
    Status,
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    Show,
    Path,
    Reload,
    SetDefaultSink { enabled: bool },
    AddTrustedNetwork { name: String },
    RemoveTrustedNetwork { name: String },
    SetMultipoint { device: String, enabled: bool },
}

pub async fn run_cli(cli: Cli) -> std::result::Result<(), YoinkerError> {
    let paths = YoinkerPaths::from_env()?;
    match cli.command {
        Commands::Version => {
            println!(
                "yoinker {} ({})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS
            );
            Ok(())
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            let s = match shell {
                CompletionShell::Bash => Shell::Bash,
                CompletionShell::Zsh => Shell::Zsh,
                CompletionShell::Fish => Shell::Fish,
            };
            generate(s, &mut cmd, "yoinker", &mut io::stdout());
            Ok(())
        }
        Commands::Config { action } => handle_config(&paths, action).await,
        Commands::Daemon { action } => handle_daemon(&paths, action).await,
        Commands::Autostart { action } => handle_autostart(&paths, action).await,
        Commands::Tui => crate::tui::run_tui(&paths).await,
        Commands::Setup => handle_setup(&paths).await,
        Commands::Pair { endpoint, code } => handle_pair(&paths, endpoint, code).await,
        Commands::Connect { phone } => {
            let resp = send_ipc_request(&paths, &IpcRequest::ConnectPhone { phone }).await?;
            print_ack_or_err(resp)
        }
        Commands::Disconnect => {
            let resp = send_ipc_request(&paths, &IpcRequest::DisconnectPhone).await?;
            print_ack_or_err(resp)
        }
        Commands::Reconnect => {
            let resp = send_ipc_request(&paths, &IpcRequest::ReconnectPhone).await?;
            match resp {
                IpcResponse::Status(s) => {
                    println!(
                        "ADB: {:?} (endpoint: {})",
                        s.adb_state,
                        s.phone_endpoint.as_deref().unwrap_or("-")
                    );
                    Ok(())
                }
                other => print_ack_or_err(other),
            }
        }
        Commands::Phones { json } => handle_phones(&paths, json).await,
        Commands::Devices { json } => handle_devices(&paths, json).await,
        Commands::SelectPhone { phone } => {
            let resp = send_ipc_request(&paths, &IpcRequest::SelectPhone { query: phone }).await?;
            print_ack_or_err(resp)
        }
        Commands::SelectDevice {
            device,
            mac,
            kind,
            multipoint,
        } => handle_select_device(&paths, device, mac, kind.into(), multipoint).await,
        Commands::Yoink { device, json } => {
            let resp = send_ipc_request(&paths, &IpcRequest::Yoink { device }).await?;
            print_handoff(resp, json)
        }
        Commands::Yeet { device, json } => {
            let resp = send_ipc_request(&paths, &IpcRequest::Yeet { device }).await?;
            print_handoff(resp, json)
        }
        Commands::Toggle { device, json } => {
            let resp = send_ipc_request(&paths, &IpcRequest::Toggle { device }).await?;
            print_handoff(resp, json)
        }
        Commands::Status { json, refresh } => handle_status(&paths, json, refresh).await,
        Commands::Watch { json } => handle_watch(&paths, json).await,
        Commands::Logs { limit, follow } => handle_logs(&paths, limit, follow).await,
        Commands::Doctor { json } => handle_doctor(&paths, json).await,
    }
}

async fn handle_setup(paths: &YoinkerPaths) -> Result<()> {
    paths.ensure_dirs()?;
    let (mut cfg, _) = load_config(paths)?;
    let adb = AdbClient::new();
    let adb_ver = adb.version().await?;
    println!("Found ADB: {}", adb_ver.lines().next().unwrap_or(&adb_ver));

    adb.ensure_server().await?;
    let mut devices = adb.list_devices().await?;
    let mdns = discover_mdns_services(&adb, "_adb-tls-connect._tcp").await?;
    println!("Discovered {} wireless ADB mDNS service(s).", mdns.len());

    if devices.is_empty() && !mdns.is_empty() {
        for svc in &mdns {
            println!(
                "  - {} at {} (serial={:?}, model={:?})",
                svc.instance_name,
                svc.endpoint(),
                svc.serial,
                svc.model
            );
        }
        print!("Attempt connect to first discovered service? [y/N]: ");
        io::stdout().flush()?;
        let mut ans = String::new();
        io::stdin().read_line(&mut ans)?;
        if ans.trim().eq_ignore_ascii_case("y") {
            let _ = adb.connect(&mdns[0].endpoint()).await;
            devices = adb.list_devices().await?;
        }
    }

    if let Some(dev) = devices
        .iter()
        .find(|d| d.is_mdns_tls() && d.state == crate::adb::protocol::AdbTransportState::Device)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.state == crate::adb::protocol::AdbTransportState::Device)
        })
    {
        let mut identity = adb.read_phone_identity(&dev.serial).await?;
        if identity.mdns_service_name.is_none()
            && let Some(svc) = mdns
                .iter()
                .find(|s| s.serial.as_deref() == Some(identity.hardware_serial.as_str()))
        {
            identity.mdns_service_name = Some(svc.instance_name.clone());
        }
        println!(
            "Verified phone: {} (serial={}, model={:?})",
            identity.display_name, identity.hardware_serial, identity.model
        );
        let android = AdbAndroidBackend::new(adb.clone());
        match android.probe_capabilities(&dev.serial).await {
            Ok(caps) => {
                println!(
                    "Android {} (SDK {}), connect={}, disconnect={}, limitation={:?}",
                    caps.android_release,
                    caps.sdk_int,
                    caps.can_connect_device,
                    caps.can_disconnect_device,
                    caps.limitation_reason
                );
            }
            Err(e) => println!("Capability probe warning: {e}"),
        }
        cfg.upsert_phone(identity, true)?;
    } else {
        println!(
            "No authorized phone currently connected. Run `yoinker pair` once Wireless debugging is open."
        );
    }

    let bt = BluezBackend::new().snapshot().await?;
    let paired_audio: Vec<_> = bt
        .devices
        .into_iter()
        .filter(|d| d.paired && d.is_audio_device)
        .collect();
    println!("Found {} paired BlueZ audio device(s):", paired_audio.len());
    for (idx, d) in paired_audio.iter().enumerate() {
        println!("  [{}] {} ({})", idx + 1, d.alias, d.address);
        let entry = ConfiguredAudioDevice {
            id: slugify(&d.alias),
            name: d.alias.clone(),
            mac: d.address.clone(),
            kind: AudioDeviceKind::Headphones,
            multipoint: false,
            preferred_adapter: Some(d.adapter_path.clone()),
        };
        cfg.upsert_device(entry, idx == 0)?;
    }

    save_config(paths, &cfg)?;
    println!("Saved configuration to {}", paths.config_file.display());
    if send_ipc_request(paths, &IpcRequest::ReloadConfig)
        .await
        .is_ok()
    {
        println!("Reloaded running yoinkerd configuration.");
    } else {
        println!("Start the background daemon with: yoinker daemon start");
    }
    Ok(())
}

async fn handle_pair(
    paths: &YoinkerPaths,
    endpoint: Option<String>,
    code: Option<String>,
) -> Result<()> {
    let pairing_code = match code {
        Some(c) => validate_pairing_code(&c)?,
        None => {
            print!("Enter 6-digit wireless ADB pairing code: ");
            io::stdout().flush()?;
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            validate_pairing_code(&input)?
        }
    };

    if let Ok(resp) = send_ipc_request(
        paths,
        &IpcRequest::PairPhone {
            endpoint: endpoint.clone(),
            pairing_code: pairing_code.clone(),
        },
    )
    .await
    {
        return match resp {
            IpcResponse::Paired(p) => {
                println!(
                    "Paired and selected {} (serial={}, mDNS={:?})",
                    p.display_name, p.hardware_serial, p.mdns_service_name
                );
                Ok(())
            }
            other => print_ack_or_err(other),
        };
    }

    // Direct pairing fallback when daemon is not running yet
    let adb = AdbClient::new();
    let target_ep = if let Some(ep) = endpoint {
        ep
    } else {
        let svcs = discover_mdns_services(&adb, "_adb-tls-pairing._tcp").await?;
        let svc = svcs.into_iter().next().ok_or_else(|| {
            YoinkerError::Adb(
                "no _adb-tls-pairing._tcp service discovered; pass --endpoint <ip:port> or open 'Pair device with pairing code'".into(),
            )
        })?;
        svc.endpoint()
    };

    let guid = adb.pair(&target_ep, &pairing_code).await?;
    let mdns_conn = discover_mdns_services(&adb, "_adb-tls-connect._tcp").await?;
    if let Some(svc) = mdns_conn
        .iter()
        .find(|s| guid.as_deref() == Some(s.instance_name.as_str()))
    {
        let _ = adb.connect(&svc.endpoint()).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let devs = adb.list_devices().await?;
    let matched = devs
        .iter()
        .find(|d| guid.as_deref() == d.mdns_instance_name())
        .or_else(|| {
            devs.iter()
                .find(|d| d.state == crate::adb::protocol::AdbTransportState::Device)
        })
        .ok_or_else(|| {
            YoinkerError::PhoneDisconnected("paired, waiting for connect transport".into())
        })?;
    let mut identity = adb.read_phone_identity(&matched.serial).await?;
    if identity.mdns_service_name.is_none() {
        identity.mdns_service_name = guid;
    }
    let (mut cfg, _) = load_config(paths)?;
    cfg.upsert_phone(identity.clone(), true)?;
    save_config(paths, &cfg)?;
    println!(
        "Paired and saved {} (serial={}) to {}",
        identity.display_name,
        identity.hardware_serial,
        paths.config_file.display()
    );
    Ok(())
}

async fn handle_phones(paths: &YoinkerPaths, json: bool) -> Result<()> {
    match send_ipc_request(paths, &IpcRequest::ListPhones).await {
        Ok(IpcResponse::Phones {
            selected_id,
            phones,
        }) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "selected_phone_id": selected_id,
                        "phones": phones
                    }))
                    .unwrap_or_default()
                );
            } else if phones.is_empty() {
                println!("No phones configured. Run `yoinker pair` or `yoinker setup`.");
            } else {
                for p in phones {
                    let sel = if selected_id.as_deref() == Some(p.id.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    println!(
                        "{sel} {}  serial={}  model={}  mdns={}",
                        p.display_name,
                        p.hardware_serial,
                        p.model.as_deref().unwrap_or("-"),
                        p.mdns_service_name.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }
        Ok(other) => print_ack_or_err(other),
        Err(_) => {
            let (cfg, _) = load_config(paths)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "selected_phone_id": cfg.selected_phone_id,
                        "phones": cfg.phones
                    }))
                    .unwrap_or_default()
                );
            } else {
                for p in cfg.phones {
                    let sel = if cfg.selected_phone_id.as_deref() == Some(p.id.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    println!("{sel} {}  serial={}", p.display_name, p.hardware_serial);
                }
            }
            Ok(())
        }
    }
}

async fn handle_devices(paths: &YoinkerPaths, json: bool) -> Result<()> {
    match send_ipc_request(paths, &IpcRequest::ListDevices).await {
        Ok(IpcResponse::Devices {
            selected_id,
            devices,
            android,
            host,
        }) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "selected_device_id": selected_id,
                        "configured": devices,
                        "host_bluetooth": host.devices,
                        "android_bluetooth": android
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("Configured audio devices:");
                for d in &devices {
                    let sel = if selected_id.as_deref() == Some(d.id.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    let pc_conn = host
                        .find_device(&d.mac, d.preferred_adapter.as_deref())
                        .is_some_and(|b| b.connected);
                    let ph_conn = android
                        .as_ref()
                        .and_then(|a| a.find_device(&d.mac))
                        .is_some_and(|b| b.connected);
                    println!(
                        "  {sel} {} ({}) [pc={pc_conn}, phone={ph_conn}, multipoint={}]",
                        d.name, d.mac, d.multipoint
                    );
                }
                println!("\nPaired BlueZ audio devices:");
                for d in host
                    .devices
                    .iter()
                    .filter(|d| d.paired && d.is_audio_device)
                {
                    println!("    {} ({}) connected={}", d.alias, d.address, d.connected);
                }
            }
            Ok(())
        }
        Ok(other) => print_ack_or_err(other),
        Err(e) => Err(e),
    }
}

async fn handle_select_device(
    paths: &YoinkerPaths,
    device: String,
    mac: Option<String>,
    kind: AudioDeviceKind,
    multipoint: bool,
) -> Result<()> {
    if let Some(m) = mac {
        let m = normalize_mac(&m)?;
        let resp = send_ipc_request(
            paths,
            &IpcRequest::RegisterDevice {
                name: device.clone(),
                mac: m.clone(),
                kind,
                multipoint,
                select: true,
            },
        )
        .await;
        match resp {
            Ok(other) => return print_ack_or_err(other),
            Err(_) => {
                let (mut cfg, _) = load_config(paths)?;
                cfg.upsert_device(
                    ConfiguredAudioDevice {
                        id: slugify(&device),
                        name: device.clone(),
                        mac: m,
                        kind,
                        multipoint,
                        preferred_adapter: None,
                    },
                    true,
                )?;
                save_config(paths, &cfg)?;
                println!("Saved and selected {device}.");
                return Ok(());
            }
        }
    }

    match send_ipc_request(
        paths,
        &IpcRequest::SelectDevice {
            query: device.clone(),
        },
    )
    .await
    {
        Ok(IpcResponse::Ack { message }) => {
            println!("{message}");
            Ok(())
        }
        Ok(IpcResponse::Error { code, message }) if code == "not_found" => {
            // Try matching against paired BlueZ devices automatically
            let bt = BluezBackend::new().snapshot().await?;
            let q_lower = device.trim().to_ascii_lowercase();
            let q_mac = normalize_mac(&device).ok();
            if let Some(found) = bt.devices.iter().find(|d| {
                d.paired
                    && (d.alias.to_ascii_lowercase() == q_lower
                        || d.name.to_ascii_lowercase() == q_lower
                        || q_mac.as_ref() == Some(&d.address))
            }) {
                let resp = send_ipc_request(
                    paths,
                    &IpcRequest::RegisterDevice {
                        name: found.alias.clone(),
                        mac: found.address.clone(),
                        kind,
                        multipoint,
                        select: true,
                    },
                )
                .await?;
                return print_ack_or_err(resp);
            }
            Err(YoinkerError::InvalidInput(message))
        }
        Ok(other) => print_ack_or_err(other),
        Err(e) => Err(e),
    }
}

async fn handle_status(paths: &YoinkerPaths, json: bool, refresh: bool) -> Result<()> {
    match send_ipc_request(paths, &IpcRequest::GetStatus { refresh }).await {
        Ok(IpcResponse::Status(s)) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&*s).unwrap_or_default());
            } else {
                println!(
                    "Daemon:      Running (pid {}, uptime {}s)",
                    s.daemon_pid, s.uptime_secs
                );
                println!(
                    "Phone:       {}",
                    s.selected_phone
                        .as_ref()
                        .map(|p| format!("{} ({})", p.display_name, p.hardware_serial))
                        .unwrap_or_else(|| "(none)".into())
                );
                println!(
                    "ADB:         {:?} (endpoint: {})",
                    s.adb_state,
                    s.phone_endpoint.as_deref().unwrap_or("-")
                );
                println!(
                    "Bluetooth:   {}",
                    if s.host_bluetooth.any_adapter_ready() {
                        "Ready"
                    } else {
                        "Unavailable"
                    }
                );
                println!(
                    "Headphones:  {}",
                    s.selected_device
                        .as_ref()
                        .map(|d| format!("{} ({})", d.name, d.mac))
                        .unwrap_or_else(|| "(none)".into())
                );
                println!("Location:    {}", s.selected_device_location);
                println!("Operation:   {}", s.handoff_phase);
                if let Some(last) = &s.last_handoff {
                    println!("Last:        {} ({} ms)", last.summary, last.elapsed_ms);
                }
            }
            Ok(())
        }
        Ok(other) => print_ack_or_err(other),
        Err(e) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "daemon_running": false,
                        "error": e.to_string()
                    }))
                    .unwrap_or_default()
                );
            }
            Err(e)
        }
    }
}

async fn handle_watch(paths: &YoinkerPaths, json: bool) -> Result<()> {
    let mut reader = subscribe_ipc_events(paths).await?;
    while let Some(line) = read_ipc_line(&mut reader).await? {
        if json {
            println!("{line}");
        } else if let Ok(ev) = serde_json::from_str::<DaemonEvent>(&line) {
            match ev {
                DaemonEvent::StatusUpdated(s) => {
                    println!(
                        "[status] adb={:?} device={} location={} phase={}",
                        s.adb_state,
                        s.selected_device
                            .as_ref()
                            .map(|d| d.name.as_str())
                            .unwrap_or("-"),
                        s.selected_device_location,
                        s.handoff_phase
                    );
                }
                DaemonEvent::HandoffPhaseChanged { phase } => {
                    println!("[handoff] phase={phase}");
                }
                DaemonEvent::LogLine { line } => {
                    println!("[log] {line}");
                }
                DaemonEvent::DaemonStopping => {
                    println!("[daemon] stopping");
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn handle_logs(paths: &YoinkerPaths, limit: usize, follow: bool) -> Result<()> {
    if let Ok(IpcResponse::Logs { lines }) =
        send_ipc_request(paths, &IpcRequest::GetLogs { limit }).await
    {
        for l in lines {
            println!("{l}");
        }
    } else if paths.log_file.exists() {
        let content = std::fs::read_to_string(&paths.log_file)?;
        for l in content
            .lines()
            .rev()
            .take(limit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            println!("{l}");
        }
    } else {
        return Err(YoinkerError::DaemonUnavailable(
            "yoinkerd is not running and no log file exists".into(),
        ));
    }

    if follow {
        let mut reader = subscribe_ipc_events(paths).await?;
        while let Some(line) = read_ipc_line(&mut reader).await? {
            if let Ok(DaemonEvent::LogLine { line }) = serde_json::from_str::<DaemonEvent>(&line) {
                println!("{line}");
            }
        }
    }
    Ok(())
}

async fn handle_doctor(paths: &YoinkerPaths, json: bool) -> Result<()> {
    if let Ok(IpcResponse::Doctor(rep)) = send_ipc_request(paths, &IpcRequest::Doctor).await {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&*rep).unwrap_or_default()
            );
        } else {
            for c in &rep.checks {
                let badge = if c.ok { "OK" } else { "FAIL" };
                println!("[{badge:4}] {}: {}", c.name, c.detail);
            }
        }
        return if rep.overall_ok {
            Ok(())
        } else {
            Err(YoinkerError::HandoffFailed(
                "one or more doctor checks failed".into(),
            ))
        };
    }

    // Standalone diagnostics when daemon is stopped
    let adb = AdbClient::new();
    let adb_ver = adb.version().await;
    let bt = BluezBackend::new().snapshot().await;
    println!("[INFO] Daemon: not running");
    println!(
        "[{}] ADB: {}",
        if adb_ver.is_ok() { "OK" } else { "FAIL" },
        adb_ver.unwrap_or_else(|e| e.to_string())
    );
    println!(
        "[{}] BlueZ: {}",
        if bt.as_ref().is_ok_and(|s| s.any_adapter_ready()) {
            "OK"
        } else {
            "FAIL"
        },
        bt.map(|s| format!("{} adapter(s)", s.adapters.len()))
            .unwrap_or_else(|e| e.to_string())
    );
    Ok(())
}

async fn handle_daemon(paths: &YoinkerPaths, action: DaemonAction) -> Result<()> {
    let plat = current_platform();
    match action {
        DaemonAction::Start => {
            if send_ipc_request(paths, &IpcRequest::Ping).await.is_ok() {
                println!("yoinkerd is already running.");
                return Ok(());
            }
            if let Ok(svc) = plat.autostart_status().await
                && svc.unit_installed
            {
                plat.start_service().await?;
                wait_for_daemon_ready(paths).await?;
                println!("Started yoinkerd via systemd user service.");
                return Ok(());
            }
            spawn_detached_daemon()?;
            wait_for_daemon_ready(paths).await?;
            println!("Started yoinkerd.");
            Ok(())
        }
        DaemonAction::Stop => {
            if let Ok(svc) = plat.autostart_status().await
                && svc.active
            {
                plat.stop_service().await?;
                println!("Stopped yoinkerd systemd service.");
                return Ok(());
            }
            let resp = send_ipc_request(paths, &IpcRequest::Shutdown).await?;
            print_ack_or_err(resp)
        }
        DaemonAction::Restart => {
            if let Ok(svc) = plat.autostart_status().await
                && svc.unit_installed
            {
                plat.restart_service().await?;
                wait_for_daemon_ready(paths).await?;
                println!("Restarted yoinkerd via systemd user service.");
                return Ok(());
            }
            let _ = send_ipc_request(paths, &IpcRequest::Shutdown).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            spawn_detached_daemon()?;
            wait_for_daemon_ready(paths).await?;
            println!("Restarted yoinkerd.");
            Ok(())
        }
        DaemonAction::Status { json } => {
            let ping = send_ipc_request(paths, &IpcRequest::Ping).await;
            let svc = plat.autostart_status().await.ok();
            if json {
                let payload = match &ping {
                    Ok(IpcResponse::Pong { version, pid }) => serde_json::json!({
                        "running": true,
                        "pid": pid,
                        "version": version,
                        "systemd": svc.as_ref().map(|s| serde_json::json!({
                            "unit_installed": s.unit_installed,
                            "autostart_enabled": s.autostart_enabled,
                            "active": s.active
                        }))
                    }),
                    _ => serde_json::json!({
                        "running": false,
                        "systemd": svc.as_ref().map(|s| serde_json::json!({
                            "unit_installed": s.unit_installed,
                            "autostart_enabled": s.autostart_enabled,
                            "active": s.active
                        }))
                    }),
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_default()
                );
                return if ping.is_ok() {
                    Ok(())
                } else {
                    Err(YoinkerError::DaemonUnavailable(
                        "yoinkerd is not running".into(),
                    ))
                };
            }
            match ping {
                Ok(IpcResponse::Pong { version, pid }) => {
                    println!("yoinkerd running (pid {pid}, version {version})");
                    if let Some(s) = svc {
                        println!(
                            "systemd user unit: installed={}, autostart={}, active={}",
                            s.unit_installed, s.autostart_enabled, s.active
                        );
                    }
                    Ok(())
                }
                _ => Err(YoinkerError::DaemonUnavailable(
                    "yoinkerd is not running".into(),
                )),
            }
        }
    }
}

async fn handle_autostart(paths: &YoinkerPaths, action: AutostartAction) -> Result<()> {
    let plat = current_platform();
    let (mut cfg, _) = load_config(paths)?;
    match action {
        AutostartAction::Enable => {
            let st = plat.set_autostart(true).await?;
            cfg.autostart.enabled = true;
            save_config(paths, &cfg)?;
            println!("Autostart enabled (unit active={}).", st.active);
        }
        AutostartAction::Disable => {
            let st = plat.set_autostart(false).await?;
            cfg.autostart.enabled = false;
            save_config(paths, &cfg)?;
            println!("Autostart disabled (unit active={}).", st.active);
        }
        AutostartAction::Status => {
            let st = plat.autostart_status().await?;
            println!(
                "installed={}, enabled={}, active={} ({})",
                st.unit_installed, st.autostart_enabled, st.active, st.detail
            );
        }
    }
    Ok(())
}

async fn handle_config(paths: &YoinkerPaths, action: Option<ConfigAction>) -> Result<()> {
    match action.unwrap_or(ConfigAction::Show) {
        ConfigAction::Path => {
            println!("{}", paths.config_file.display());
            Ok(())
        }
        ConfigAction::Show => {
            let (cfg, note) = load_config(paths)?;
            if let Some(n) = note {
                eprintln!("Note: {n}");
            }
            println!(
                "{}",
                toml::to_string_pretty(&cfg).map_err(|e| YoinkerError::Config(e.to_string()))?
            );
            Ok(())
        }
        ConfigAction::Reload => {
            let resp = send_ipc_request(paths, &IpcRequest::ReloadConfig).await?;
            print_ack_or_err(resp)
        }
        ConfigAction::SetDefaultSink { enabled } => {
            let (mut cfg, _) = load_config(paths)?;
            cfg.audio.set_default_sink_on_yoink = enabled;
            save_config(paths, &cfg)?;
            let _ = send_ipc_request(paths, &IpcRequest::ReloadConfig).await;
            println!("set_default_sink_on_yoink = {enabled}");
            Ok(())
        }
        ConfigAction::AddTrustedNetwork { name } => {
            let (mut cfg, _) = load_config(paths)?;
            let trimmed = name.trim().to_string();
            if !cfg.adb.trusted_networks.iter().any(|n| n == &trimmed) {
                cfg.adb.trusted_networks.push(trimmed.clone());
            }
            save_config(paths, &cfg)?;
            let _ = send_ipc_request(paths, &IpcRequest::ReloadConfig).await;
            println!("Added trusted network '{trimmed}'.");
            Ok(())
        }
        ConfigAction::RemoveTrustedNetwork { name } => {
            let (mut cfg, _) = load_config(paths)?;
            cfg.adb.trusted_networks.retain(|n| n != name.trim());
            save_config(paths, &cfg)?;
            let _ = send_ipc_request(paths, &IpcRequest::ReloadConfig).await;
            println!("Removed trusted network '{}'.", name.trim());
            Ok(())
        }
        ConfigAction::SetMultipoint { device, enabled } => {
            let (mut cfg, _) = load_config(paths)?;
            let target_id = cfg
                .resolve_device(Some(&device))
                .map(|d| d.id.clone())
                .ok_or_else(|| {
                    YoinkerError::InvalidInput(format!("device '{device}' not found"))
                })?;
            if let Some(d) = cfg.devices.iter_mut().find(|d| d.id == target_id) {
                d.multipoint = enabled;
            }
            save_config(paths, &cfg)?;
            let _ = send_ipc_request(paths, &IpcRequest::ReloadConfig).await;
            println!("Set multipoint={enabled} for '{target_id}'.");
            Ok(())
        }
    }
}

fn spawn_detached_daemon() -> Result<()> {
    let cur_exe = std::env::current_exe()?;
    let sibling = cur_exe
        .parent()
        .map(|p| p.join("yoinkerd"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| "yoinkerd".into());
    Command::new(sibling)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| YoinkerError::DaemonUnavailable(format!("failed to start yoinkerd: {e}")))?;
    Ok(())
}

async fn wait_for_daemon_ready(paths: &YoinkerPaths) -> Result<()> {
    for _ in 0..30 {
        if send_ipc_request(paths, &IpcRequest::Ping).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(YoinkerError::DaemonUnavailable(
        "yoinkerd did not respond on IPC socket within 3s".into(),
    ))
}

fn print_handoff(resp: IpcResponse, json: bool) -> Result<()> {
    match resp {
        IpcResponse::Handoff(rep) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&*rep).unwrap_or_default()
                );
            } else {
                println!(
                    "{} ({} ms, location={})",
                    rep.summary, rep.elapsed_ms, rep.location
                );
            }
            Ok(())
        }
        other => print_ack_or_err(other),
    }
}

fn print_ack_or_err(resp: IpcResponse) -> Result<()> {
    match resp {
        IpcResponse::Ack { message } => {
            println!("{message}");
            Ok(())
        }
        IpcResponse::Error { code, message } => Err(map_ipc_error(&code, message)),
        other => Err(YoinkerError::Ipc(format!(
            "unexpected IPC response: {other:?}"
        ))),
    }
}

fn map_ipc_error(code: &str, message: String) -> YoinkerError {
    match code {
        "invalid_input" => YoinkerError::InvalidInput(message),
        "adb_unauthorized" => YoinkerError::AdbUnauthorized(message),
        "phone_disconnected" => YoinkerError::PhoneDisconnected(message),
        "untrusted_network" => YoinkerError::UntrustedNetwork(message),
        "android_unsupported" => YoinkerError::AndroidUnsupported(message),
        "bluetooth" => YoinkerError::Bluetooth(message),
        "audio" => YoinkerError::Audio(message),
        "handoff_busy" => YoinkerError::HandoffBusy(message),
        "handoff_failed" => YoinkerError::HandoffFailed(message),
        _ => YoinkerError::Ipc(message),
    }
}

pub fn exit_code_for_error(err: &YoinkerError) -> YoinkerExitCode {
    err.exit_code()
}
