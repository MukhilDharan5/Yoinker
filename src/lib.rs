//! Yoinker library crate: modular Bluetooth audio handoff engine,
//! wireless ADB manager, BlueZ D-Bus, PipeWire integration, daemon, CLI, and TUI.

pub mod adb;
pub mod android;
pub mod audio;
pub mod bluetooth;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod error;
pub mod handoff;
pub mod ipc;
pub mod platform;
pub mod tui;
