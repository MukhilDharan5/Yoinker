//! Host audio routing backend abstraction (PipeWire / WirePlumber on Linux).

pub mod pipewire;

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

pub type AudioFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// PipeWire / host audio output sink descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioSinkInfo {
    pub node_id: u32,
    pub node_name: String,
    pub description: String,
    pub bluetooth_mac: Option<String>,
    pub is_default: bool,
    pub is_configured_default: bool,
    pub state: String,
}

/// Snapshot of PipeWire / WirePlumber audio state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct HostAudioSnapshot {
    pub available: bool,
    pub default_sink_name: Option<String>,
    pub configured_default_sink_name: Option<String>,
    pub sinks: Vec<AudioSinkInfo>,
}

impl HostAudioSnapshot {
    pub fn find_bluetooth_sink(&self, mac: &str) -> Option<&AudioSinkInfo> {
        let target = mac.to_ascii_uppercase();
        self.sinks
            .iter()
            .find(|s| s.bluetooth_mac.as_ref().is_some_and(|m| m == &target))
    }
}

/// Trait abstracting host audio output verification and default sink routing.
pub trait HostAudioBackend: Send + Sync {
    fn snapshot(&self) -> AudioFuture<'_, Result<HostAudioSnapshot>>;

    fn wait_for_bluetooth_sink(
        &self,
        mac: &str,
        timeout_ms: u64,
    ) -> AudioFuture<'_, Result<AudioSinkInfo>>;

    fn set_default_sink(&self, node_id: u32) -> AudioFuture<'_, Result<()>>;

    fn set_default_sink_by_name(&self, node_name: &str) -> AudioFuture<'_, Result<()>>;
}
