//! Native BlueZ D-Bus backend using `zbus` (system bus `org.bluez`).
//! Zero `bluetoothctl` subprocesses; subscribes directly to ObjectManager/PropertiesChanged signals.

use super::{
    BluetoothAdapterInfo, BluetoothDeviceInfo, BluetoothMonitorEvent, BtFuture,
    HostBluetoothBackend, HostBluetoothSnapshot, is_audio_uuids_or_icon,
};
use crate::config::normalize_mac;
use crate::error::{Result, YoinkerError};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use zbus::MatchRule;
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

const BLUEZ_SERVICE: &str = "org.bluez";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const TRANSPORT_IFACE: &str = "org.bluez.MediaTransport1";
const A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";

#[derive(Debug, Clone, Default)]
pub struct BluezBackend;

impl BluezBackend {
    pub fn new() -> Self {
        Self
    }

    async fn system_bus() -> Result<zbus::Connection> {
        zbus::Connection::system()
            .await
            .map_err(|e| YoinkerError::Bluetooth(format!("failed to connect to system D-Bus: {e}")))
    }

    async fn managed_objects(conn: &zbus::Connection) -> Result<ManagedObjects> {
        let proxy = zbus::Proxy::new(
            conn,
            BLUEZ_SERVICE,
            "/",
            "org.freedesktop.DBus.ObjectManager",
        )
        .await
        .map_err(|e| YoinkerError::Bluetooth(format!("BlueZ ObjectManager unavailable: {e}")))?;

        proxy
            .call("GetManagedObjects", &())
            .await
            .map_err(|e| YoinkerError::Bluetooth(format!("BlueZ GetManagedObjects failed: {e}")))
    }

    async fn fetch_snapshot(conn: &zbus::Connection) -> Result<HostBluetoothSnapshot> {
        let objects = Self::managed_objects(conn).await?;
        Ok(parse_managed_objects(&objects))
    }
}

impl HostBluetoothBackend for BluezBackend {
    fn snapshot(&self) -> BtFuture<'_, Result<HostBluetoothSnapshot>> {
        Box::pin(async {
            let conn = Self::system_bus().await?;
            Self::fetch_snapshot(&conn).await
        })
    }

    fn connect_device(
        &self,
        mac: &str,
        preferred_adapter: Option<&str>,
        timeout_ms: u64,
    ) -> BtFuture<'_, Result<BluetoothDeviceInfo>> {
        let mac = mac.to_string();
        let preferred_adapter = preferred_adapter.map(ToString::to_string);
        Box::pin(async move {
            let mac = normalize_mac(&mac)?;
            let conn = Self::system_bus().await?;
            let snap = Self::fetch_snapshot(&conn).await?;
            if snap.adapters.is_empty() {
                return Err(YoinkerError::Bluetooth(
                    "no Bluetooth adapter found in BlueZ".into(),
                ));
            }
            let dev = snap
                .find_device(&mac, preferred_adapter.as_deref())
                .ok_or_else(|| {
                    YoinkerError::Bluetooth(format!(
                        "Bluetooth device {mac} is not paired on this computer"
                    ))
                })?
                .clone();

            let adapter_ready = snap
                .adapters
                .iter()
                .find(|a| a.path == dev.adapter_path)
                .is_some_and(|a| a.powered);
            if !adapter_ready {
                return Err(YoinkerError::Bluetooth(format!(
                    "Bluetooth adapter {} is powered off",
                    dev.adapter_path
                )));
            }

            if dev.connected && dev.services_resolved {
                return Ok(dev);
            }

            let dev_proxy = zbus::Proxy::new(&conn, BLUEZ_SERVICE, dev.path.as_str(), DEVICE_IFACE)
                .await
                .map_err(|e| YoinkerError::Bluetooth(format!("BlueZ Device1 proxy error: {e}")))?;

            // Call Connect() first; if audio profile wasn't automatically connected, fall back to ConnectProfile(A2DP_SINK_UUID).
            let connect_res: std::result::Result<(), zbus::Error> = tokio::time::timeout(
                Duration::from_millis(timeout_ms.max(4000)),
                dev_proxy.call("Connect", &()),
            )
            .await
            .map_err(|_| YoinkerError::Bluetooth(format!("BlueZ Connect({mac}) timed out")))?;

            if let Err(err) = connect_res {
                let err_str = err.to_string();
                // Try explicit A2DP sink profile connect before failing
                if dev
                    .uuids
                    .iter()
                    .any(|u| u.eq_ignore_ascii_case(A2DP_SINK_UUID))
                {
                    let prof_res: std::result::Result<(), zbus::Error> = tokio::time::timeout(
                        Duration::from_millis(timeout_ms.max(4000)),
                        dev_proxy.call("ConnectProfile", &(A2DP_SINK_UUID,)),
                    )
                    .await
                    .map_err(|_| {
                        YoinkerError::Bluetooth(format!("BlueZ ConnectProfile({mac}) timed out"))
                    })?;
                    if let Err(prof_err) = prof_res {
                        return Err(YoinkerError::Bluetooth(format!(
                            "BlueZ failed to connect {mac}: {err_str}; ConnectProfile: {prof_err}"
                        )));
                    }
                } else {
                    return Err(YoinkerError::Bluetooth(format!(
                        "BlueZ Connect({mac}) failed: {err_str}"
                    )));
                }
            }

            // Verify connected state on D-Bus
            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(3000));
            while Instant::now() < deadline {
                let updated = Self::fetch_snapshot(&conn).await?;
                if let Some(cur) = updated.find_device(&mac, preferred_adapter.as_deref())
                    && cur.connected
                {
                    return Ok(cur.clone());
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }

            Err(YoinkerError::Bluetooth(format!(
                "BlueZ Connect({mac}) returned without reaching Connected=true"
            )))
        })
    }

    fn disconnect_device(
        &self,
        mac: &str,
        preferred_adapter: Option<&str>,
        timeout_ms: u64,
    ) -> BtFuture<'_, Result<()>> {
        let mac = mac.to_string();
        let preferred_adapter = preferred_adapter.map(ToString::to_string);
        Box::pin(async move {
            let mac = normalize_mac(&mac)?;
            let conn = Self::system_bus().await?;
            let snap = Self::fetch_snapshot(&conn).await?;
            let Some(dev) = snap.find_device(&mac, preferred_adapter.as_deref()) else {
                return Ok(());
            };
            if !dev.connected {
                return Ok(());
            }

            let dev_proxy = zbus::Proxy::new(&conn, BLUEZ_SERVICE, dev.path.as_str(), DEVICE_IFACE)
                .await
                .map_err(|e| YoinkerError::Bluetooth(format!("BlueZ Device1 proxy error: {e}")))?;

            // Never toggle Adapter1.Powered; only disconnect this specific Device1 object.
            let _: () = tokio::time::timeout(
                Duration::from_millis(timeout_ms.max(4000)),
                dev_proxy.call("Disconnect", &()),
            )
            .await
            .map_err(|_| YoinkerError::Bluetooth(format!("BlueZ Disconnect({mac}) timed out")))?
            .map_err(|e| YoinkerError::Bluetooth(format!("BlueZ Disconnect({mac}) failed: {e}")))?;

            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(2000));
            while Instant::now() < deadline {
                let updated = Self::fetch_snapshot(&conn).await?;
                if let Some(cur) = updated.find_device(&mac, preferred_adapter.as_deref())
                    && !cur.connected
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }

            Err(YoinkerError::Bluetooth(format!(
                "BlueZ Disconnect({mac}) did not reach Connected=false within timeout"
            )))
        })
    }
}

fn parse_managed_objects(objects: &ManagedObjects) -> HostBluetoothSnapshot {
    let mut adapters = Vec::new();
    let mut devices = Vec::new();
    let mut transport_by_device: HashMap<String, String> = HashMap::new();

    for ifaces in objects.values() {
        if let Some(props) = ifaces.get(TRANSPORT_IFACE)
            && let (Some(dev_path), Some(state)) =
                (get_object_path(props, "Device"), get_string(props, "State"))
        {
            let replace = match transport_by_device.get(&dev_path) {
                None => true,
                Some(existing) => existing != "active" && state == "active",
            };
            if replace {
                transport_by_device.insert(dev_path, state);
            }
        }
    }

    for (path, ifaces) in objects {
        if let Some(props) = ifaces.get(ADAPTER_IFACE) {
            adapters.push(BluetoothAdapterInfo {
                path: path.to_string(),
                address: get_string(props, "Address")
                    .unwrap_or_default()
                    .to_ascii_uppercase(),
                name: get_string(props, "Name").unwrap_or_default(),
                alias: get_string(props, "Alias").unwrap_or_default(),
                powered: get_bool(props, "Powered").unwrap_or(false),
            });
        }

        if let Some(props) = ifaces.get(DEVICE_IFACE) {
            let address = get_string(props, "Address")
                .unwrap_or_default()
                .to_ascii_uppercase();
            if address.is_empty() {
                continue;
            }
            let uuids = get_string_array(props, "UUIDs");
            let icon = get_string(props, "Icon");
            let name = get_string(props, "Name")
                .or_else(|| get_string(props, "Alias"))
                .unwrap_or_else(|| address.clone());
            let alias = get_string(props, "Alias").unwrap_or_else(|| name.clone());
            let dev_path = path.to_string();

            devices.push(BluetoothDeviceInfo {
                transport_state: transport_by_device.get(&dev_path).cloned(),
                path: dev_path,
                adapter_path: get_object_path(props, "Adapter").unwrap_or_default(),
                address,
                name,
                alias,
                paired: get_bool(props, "Paired").unwrap_or(false),
                trusted: get_bool(props, "Trusted").unwrap_or(false),
                connected: get_bool(props, "Connected").unwrap_or(false),
                services_resolved: get_bool(props, "ServicesResolved").unwrap_or(false),
                is_audio_device: is_audio_uuids_or_icon(&uuids, icon.as_deref()),
                uuids,
                icon,
            });
        }
    }

    adapters.sort_by(|a, b| a.path.cmp(&b.path));
    devices.sort_by(|a, b| a.alias.cmp(&b.alias).then(a.address.cmp(&b.address)));

    HostBluetoothSnapshot { adapters, devices }
}

fn get_string(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let val = props.get(key)?;
    match &**val {
        Value::Str(s) => Some(s.to_string()),
        _ => None,
    }
}

fn get_object_path(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let val = props.get(key)?;
    match &**val {
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn get_bool(props: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    let val = props.get(key)?;
    match &**val {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn get_string_array(props: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
    let Some(val) = props.get(key) else {
        return Vec::new();
    };
    match &**val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Subscribe to BlueZ D-Bus `PropertiesChanged`, `InterfacesAdded`, and `InterfacesRemoved` signals.
pub fn spawn_bluez_monitor(tx: mpsc::Sender<BluetoothMonitorEvent>) {
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            tracing::warn!("system D-Bus unavailable; BlueZ event monitor disabled");
            return;
        };

        let tx_props = tx.clone();
        let conn_props = conn.clone();
        tokio::spawn(async move {
            let Ok(rule) = MatchRule::builder()
                .msg_type(MessageType::Signal)
                .sender(BLUEZ_SERVICE)
                .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
                .and_then(|b| b.member("PropertiesChanged"))
                .map(|b| b.build())
            else {
                return;
            };
            let Ok(mut stream) =
                zbus::MessageStream::for_match_rule(rule, &conn_props, Some(32)).await
            else {
                return;
            };
            while let Some(msg) = stream.next().await {
                if msg.is_ok()
                    && tx_props
                        .send(BluetoothMonitorEvent::StateChanged)
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });

        let Ok(rule) = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(BLUEZ_SERVICE)
            .and_then(|b| b.interface("org.freedesktop.DBus.ObjectManager"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &conn, Some(32)).await
        else {
            return;
        };
        while let Some(msg) = stream.next().await {
            if msg.is_ok() && tx.send(BluetoothMonitorEvent::StateChanged).await.is_err() {
                break;
            }
        }
    });
}
