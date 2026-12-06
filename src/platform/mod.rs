//! Cross-platform OS abstraction layer for power/sleep events, network state,
//! and user-session service/autostart management.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;

use crate::error::Result;
use async_trait_lite::PlatformFuture;

/// Events emitted by OS power and network monitors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformEvent {
    /// System is about to suspend (`true`) or has just resumed (`false`).
    SleepChanged { going_to_sleep: bool },
    /// Active network connection or Wi-Fi SSID changed.
    NetworkChanged {
        online: bool,
        active_connections: Vec<String>,
    },
}

/// Snapshot of current host network status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkState {
    pub online: bool,
    pub active_connections: Vec<String>,
}

impl NetworkState {
    /// Evaluate trusted-network policy. Empty `trusted` list means any network is permitted.
    pub fn is_trusted(&self, trusted: &[String]) -> bool {
        if trusted.is_empty() {
            return true;
        }
        self.active_connections.iter().any(|conn| {
            let c_lower = conn.to_ascii_lowercase();
            trusted
                .iter()
                .any(|allowed| allowed.trim().to_ascii_lowercase() == c_lower)
        })
    }
}

/// Status of the user-level background service manager (systemd on Linux).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    pub unit_installed: bool,
    pub autostart_enabled: bool,
    pub active: bool,
    pub detail: String,
}

pub mod async_trait_lite {
    use std::future::Future;
    use std::pin::Pin;
    pub type PlatformFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
}

/// Platform-specific system integration facade.
pub trait PlatformIntegration: Send + Sync {
    fn query_network_state(&self) -> PlatformFuture<'_, Result<NetworkState>>;
    fn autostart_status(&self) -> PlatformFuture<'_, Result<ServiceStatus>>;
    fn set_autostart(&self, enable: bool) -> PlatformFuture<'_, Result<ServiceStatus>>;
    fn start_service(&self) -> PlatformFuture<'_, Result<()>>;
    fn stop_service(&self) -> PlatformFuture<'_, Result<()>>;
    fn restart_service(&self) -> PlatformFuture<'_, Result<()>>;
}

/// Construct the active platform backend.
pub fn current_platform() -> Box<dyn PlatformIntegration> {
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxPlatform::new())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsPlatform)
    }
}
