//! Fedora / Linux platform integration using D-Bus (`systemd-logind`, `NetworkManager`)
//! and `systemctl --user`.

use super::{NetworkState, PlatformEvent, PlatformFuture, PlatformIntegration, ServiceStatus};
use crate::error::{Result, YoinkerError};
use futures_util::StreamExt;
use std::path::PathBuf;
use tokio::process::Command;
use tokio::sync::mpsc;
use zbus::MatchRule;
use zbus::message::Type as MessageType;

const SERVICE_NAME: &str = "yoinkerd.service";

pub struct LinuxPlatform;

impl LinuxPlatform {
    pub fn new() -> Self {
        Self
    }

    pub fn user_unit_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Some(config.join("systemd/user").join(SERVICE_NAME))
    }
}

impl Default for LinuxPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformIntegration for LinuxPlatform {
    fn query_network_state(&self) -> PlatformFuture<'_, Result<NetworkState>> {
        Box::pin(async { query_nm_state().await })
    }

    fn autostart_status(&self) -> PlatformFuture<'_, Result<ServiceStatus>> {
        Box::pin(async {
            let unit_installed = Self::user_unit_path().is_some_and(|p| p.exists());
            let enabled_out = Command::new("systemctl")
                .args(["--user", "is-enabled", SERVICE_NAME])
                .output()
                .await;
            let autostart_enabled = enabled_out.as_ref().is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "enabled"
            });
            let active_out = Command::new("systemctl")
                .args(["--user", "is-active", SERVICE_NAME])
                .output()
                .await;
            let active_str = active_out
                .as_ref()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            Ok(ServiceStatus {
                unit_installed,
                autostart_enabled,
                active: active_str == "active",
                detail: active_str,
            })
        })
    }

    fn set_autostart(&self, enable: bool) -> PlatformFuture<'_, Result<ServiceStatus>> {
        Box::pin(async move {
            let unit_path = Self::user_unit_path().ok_or_else(|| {
                YoinkerError::Config("cannot resolve ~/.config/systemd/user".into())
            })?;
            if !unit_path.exists() {
                return Err(YoinkerError::Config(format!(
                    "systemd user unit not installed at {}; run scripts/install.sh first",
                    unit_path.display()
                )));
            }
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status()
                .await;
            let verb = if enable { "enable" } else { "disable" };
            let out = Command::new("systemctl")
                .args(["--user", verb, SERVICE_NAME])
                .output()
                .await?;
            if !out.status.success() {
                return Err(YoinkerError::Config(format!(
                    "systemctl --user {verb} {SERVICE_NAME} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            self.autostart_status().await
        })
    }

    fn start_service(&self) -> PlatformFuture<'_, Result<()>> {
        Box::pin(async { run_systemctl(&["--user", "start", SERVICE_NAME]).await })
    }

    fn stop_service(&self) -> PlatformFuture<'_, Result<()>> {
        Box::pin(async { run_systemctl(&["--user", "stop", SERVICE_NAME]).await })
    }

    fn restart_service(&self) -> PlatformFuture<'_, Result<()>> {
        Box::pin(async { run_systemctl(&["--user", "restart", SERVICE_NAME]).await })
    }
}

async fn run_systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl").args(args).output().await?;
    if !out.status.success() {
        return Err(YoinkerError::DaemonUnavailable(format!(
            "systemctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Query NetworkManager via D-Bus (with `nmcli` fallback) for active connection names and online state.
pub async fn query_nm_state() -> Result<NetworkState> {
    if let Ok(conn) = zbus::Connection::system().await
        && let Ok(proxy) = zbus::Proxy::new(
            &conn,
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager",
            "org.freedesktop.NetworkManager",
        )
        .await
    {
        let state: u32 = proxy.get_property("State").await.unwrap_or(0);
        let active_paths: Vec<zbus::zvariant::OwnedObjectPath> = proxy
            .get_property("ActiveConnections")
            .await
            .unwrap_or_default();
        let mut names = Vec::new();
        for path in active_paths {
            if let Ok(ac_proxy) = zbus::Proxy::new(
                &conn,
                "org.freedesktop.NetworkManager",
                path.as_str(),
                "org.freedesktop.NetworkManager.Connection.Active",
            )
            .await
                && let Ok(id) = ac_proxy.get_property::<String>("Id").await
                && !id.is_empty()
                && id != "lo"
            {
                names.push(id);
            }
        }
        // NM_STATE_CONNECTED_LOCAL(50), SITE(60), GLOBAL(70)
        let online = state >= 50 || !names.is_empty();
        return Ok(NetworkState {
            online,
            active_connections: names,
        });
    }

    // Fallback when D-Bus NM query fails
    let out = Command::new("nmcli")
        .args(["-t", "-f", "NAME,TYPE", "connection", "show", "--active"])
        .output()
        .await;
    if let Ok(out) = out
        && out.status.success()
    {
        let mut names = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some((name, kind)) = line.split_once(':')
                && kind != "loopback"
                && !name.is_empty()
            {
                names.push(name.to_string());
            }
        }
        return Ok(NetworkState {
            online: !names.is_empty(),
            active_connections: names,
        });
    }

    Ok(NetworkState {
        online: true,
        active_connections: Vec::new(),
    })
}

/// Spawn event-driven D-Bus listeners for `org.freedesktop.login1.Manager.PrepareForSleep`
/// and `org.freedesktop.NetworkManager` state changes. Zero polling.
pub fn spawn_platform_monitors(tx: mpsc::Sender<PlatformEvent>) {
    let tx_sleep = tx.clone();
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            tracing::warn!("system D-Bus unavailable; sleep monitor disabled");
            return;
        };
        let Ok(rule) = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.login1")
            .and_then(|b| b.interface("org.freedesktop.login1.Manager"))
            .and_then(|b| b.member("PrepareForSleep"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &conn, Some(16)).await
        else {
            tracing::warn!("failed to subscribe to logind PrepareForSleep");
            return;
        };
        while let Some(msg) = stream.next().await {
            if let Ok(msg) = msg
                && let Ok(going_to_sleep) = msg.body().deserialize::<bool>()
                && tx_sleep
                    .send(PlatformEvent::SleepChanged { going_to_sleep })
                    .await
                    .is_err()
            {
                break;
            }
        }
    });

    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            return;
        };
        let Ok(rule) = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.NetworkManager")
            .and_then(|b| b.interface("org.freedesktop.NetworkManager"))
            .and_then(|b| b.member("StateChanged"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &conn, Some(16)).await
        else {
            tracing::warn!("failed to subscribe to NetworkManager StateChanged");
            return;
        };
        while let Some(msg) = stream.next().await {
            if msg.is_ok()
                && let Ok(state) = query_nm_state().await
                && tx
                    .send(PlatformEvent::NetworkChanged {
                        online: state.online,
                        active_connections: state.active_connections,
                    })
                    .await
                    .is_err()
            {
                break;
            }
        }
    });
}
