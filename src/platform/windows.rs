//! Windows platform backend skeleton enabling future WinRT Bluetooth,
//! Windows Audio Session/Policy, Named Pipe IPC, and PowerNotify integration.

use super::{NetworkState, PlatformFuture, PlatformIntegration, ServiceStatus};
use crate::error::{Result, YoinkerError};

pub struct WindowsPlatform;

impl PlatformIntegration for WindowsPlatform {
    fn query_network_state(&self) -> PlatformFuture<'_, Result<NetworkState>> {
        Box::pin(async {
            Err(YoinkerError::PlatformUnsupported(
                "Windows platform backend is not yet implemented".into(),
            ))
        })
    }

    fn autostart_status(&self) -> PlatformFuture<'_, Result<ServiceStatus>> {
        Box::pin(async {
            Err(YoinkerError::PlatformUnsupported(
                "Windows autostart integration is not yet implemented".into(),
            ))
        })
    }

    fn set_autostart(&self, _enable: bool) -> PlatformFuture<'_, Result<ServiceStatus>> {
        Box::pin(async {
            Err(YoinkerError::PlatformUnsupported(
                "Windows autostart integration is not yet implemented".into(),
            ))
        })
    }

    fn start_service(&self) -> PlatformFuture<'_, Result<()>> {
        Box::pin(async {
            Err(YoinkerError::PlatformUnsupported(
                "Windows daemon startup is not yet implemented".into(),
            ))
        })
    }

    fn stop_service(&self) -> PlatformFuture<'_, Result<()>> {
        Box::pin(async {
            Err(YoinkerError::PlatformUnsupported(
                "Windows daemon stop is not yet implemented".into(),
            ))
        })
    }

    fn restart_service(&self) -> PlatformFuture<'_, Result<()>> {
        Box::pin(async {
            Err(YoinkerError::PlatformUnsupported(
                "Windows daemon restart is not yet implemented".into(),
            ))
        })
    }
}
