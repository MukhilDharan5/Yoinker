//! Unified domain error types and deterministic CLI exit codes for Yoinker.

use std::process::ExitCode;
use thiserror::Error;

/// Meaningful process exit codes for shell scripting and desktop integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum YoinkerExitCode {
    Success = 0,
    GeneralError = 1,
    InvalidInput = 2,
    DaemonUnavailable = 3,
    PhoneDisconnected = 4,
    AdbUnauthorized = 5,
    BluetoothUnavailable = 6,
    AudioRoutingError = 7,
    AndroidUnsupported = 8,
    HandoffFailed = 9,
    HandoffBusy = 10,
    UntrustedNetwork = 11,
}

impl From<YoinkerExitCode> for ExitCode {
    fn from(code: YoinkerExitCode) -> Self {
        ExitCode::from(code as u8)
    }
}

/// Top-level error enum across Yoinker subsystems.
#[derive(Debug, Error)]
pub enum YoinkerError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("daemon unavailable: {0}")]
    DaemonUnavailable(String),

    #[error("IPC protocol error: {0}")]
    Ipc(String),

    #[error("ADB error: {0}")]
    Adb(String),

    #[error("phone is disconnected or unreachable: {0}")]
    PhoneDisconnected(String),

    #[error("wireless ADB authorization was revoked or pending: {0}")]
    AdbUnauthorized(String),

    #[error("blocked by trusted-network policy: {0}")]
    UntrustedNetwork(String),

    #[error("Android capability unavailable: {0}")]
    AndroidUnsupported(String),

    #[error("Bluetooth adapter or BlueZ error: {0}")]
    Bluetooth(String),

    #[error("PipeWire / audio routing error: {0}")]
    Audio(String),

    #[error("handoff already in progress: {0}")]
    HandoffBusy(String),

    #[error("handoff failed ({0})")]
    HandoffFailed(String),

    #[error("operation unsupported on this platform: {0}")]
    PlatformUnsupported(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl YoinkerError {
    /// Maps a domain error to a stable, scriptable CLI exit code.
    pub fn exit_code(&self) -> YoinkerExitCode {
        match self {
            Self::InvalidInput(_) | Self::Config(_) => YoinkerExitCode::InvalidInput,
            Self::DaemonUnavailable(_) => YoinkerExitCode::DaemonUnavailable,
            Self::Ipc(_) | Self::Io(_) => YoinkerExitCode::GeneralError,
            Self::PhoneDisconnected(_) | Self::Adb(_) => YoinkerExitCode::PhoneDisconnected,
            Self::AdbUnauthorized(_) => YoinkerExitCode::AdbUnauthorized,
            Self::UntrustedNetwork(_) => YoinkerExitCode::UntrustedNetwork,
            Self::AndroidUnsupported(_) => YoinkerExitCode::AndroidUnsupported,
            Self::Bluetooth(_) => YoinkerExitCode::BluetoothUnavailable,
            Self::Audio(_) => YoinkerExitCode::AudioRoutingError,
            Self::HandoffBusy(_) => YoinkerExitCode::HandoffBusy,
            Self::HandoffFailed(_) => YoinkerExitCode::HandoffFailed,
            Self::PlatformUnsupported(_) => YoinkerExitCode::GeneralError,
        }
    }
}

pub type Result<T> = std::result::Result<T, YoinkerError>;
