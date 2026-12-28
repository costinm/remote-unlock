//! BlueZ D-Bus integration (`Agent1`, `MediaEndpoint1`, discovery, pairing, A2DP).

use crate::audio_pump::{AudioPump, PumpCommand};
use crate::sbc::{parse_sbc_config, select_sbc_config, A2DP_SBC_CAPABILITIES};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use zbus::fdo::{ManagedObjects, ObjectManagerProxy};
use zbus::names::{BusName, InterfaceName};
use zbus::{
    interface, proxy, Connection, DBusError, ObjectPath, OwnedFd, OwnedObjectPath, OwnedVariant,
    Variant,
};

pub const A2DP_SOURCE_UUID: &str = "0000110a-0000-1000-8000-00805f9b34fb";
pub const A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";
const HEADSET_UUID_PREFIX: &str = "00001108";
const HFP_UUID_PREFIX: &str = "0000111e";
const A2DP_SINK_PREFIX: &str = "0000110b";

const AGENT_PATH: &str = "/org/remote_unlock/agent";
const ENDPOINT_PATH: &str = "/org/remote_unlock/a2dp_source_sbc";

#[derive(Debug, DBusError)]
#[zbus(prefix = "org.bluez.Error")]
pub enum BluezAgentError {
    Rejected(String),
    Canceled(String),
    #[zbus(error)]
    ZBus(zbus::Error),
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub addr: String,
    pub path: String,
    pub name: Option<String>,
    pub alias: Option<String>,
    pub rssi: Option<i16>,
    pub class: Option<u32>,
    pub icon: Option<String>,
    pub uuids: Vec<String>,
    pub is_audio: bool,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdapterStatus {
    pub path: String,
    pub address: String,
    pub alias: String,
    pub powered: bool,
    pub discovering: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingConfirmation {
    pub addr: String,
    pub passkey: u32,
}

pub fn is_audio_device(uuids: &[String], class: Option<u32>, icon: Option<&str>) -> bool {
    if uuids.iter().any(|u| {
        let lower = u.to_ascii_lowercase();
        lower.starts_with(A2DP_SINK_PREFIX)
            || lower.starts_with(HEADSET_UUID_PREFIX)
            || lower.starts_with(HFP_UUID_PREFIX)
    }) {
        return true;
    }
    // Bluetooth Class of Device major class 0x04 = Audio/Video (bits 12..8).
    if let Some(cod) = class {
        if ((cod >> 8) & 0x1f) == 0x04 {
            return true;
        }
    }
    if let Some(icon) = icon {
        if icon.starts_with("audio-") {
            return true;
        }
    }
    false
}

struct ActivePair {
    target_addr: String,
    auto_confirm: bool,
    pin: String,
    pending_passkey: Option<u32>,
    confirm_tx: Option<oneshot::Sender<bool>>,
}

#[derive(Default)]
struct EndpointState {
    active_transport_path: Option<String>,
    active_volume: Option<u16>,
}

struct PairingAgent {
    state: Arc<Mutex<Option<ActivePair>>>,
}

impl PairingAgent {
    fn check_active_target(
        &self,
        device: &ObjectPath<'_>,
    ) -> std::result::Result<(bool, String), BluezAgentError> {
        let dev_addr = addr_from_device_path(device.as_str());
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.as_ref() else {
            return Err(BluezAgentError::Rejected(
                "unsolicited pairing rejected".into(),
            ));
        };
        if let Some(addr) = dev_addr {
            if !addr.eq_ignore_ascii_case(&active.target_addr) {
                return Err(BluezAgentError::Rejected(format!(
                    "device {addr} does not match active pairing target {}",
                    active.target_addr
                )));
            }
        }
        Ok((active.auto_confirm, active.pin.clone()))
    }
}

#[interface(name = "org.bluez.Agent1")]
impl PairingAgent {
    async fn release(&self) {}

    async fn request_pin_code(
        &self,
        device: ObjectPath<'_>,
    ) -> std::result::Result<String, BluezAgentError> {
        let (_auto, pin) = self.check_active_target(&device)?;
        Ok(pin)
    }

    async fn display_pin_code(&self, device: ObjectPath<'_>, pincode: &str) {
        eprintln!("remote-audio: PIN for {}: {pincode}", device.as_str());
    }

    async fn request_passkey(
        &self,
        device: ObjectPath<'_>,
    ) -> std::result::Result<u32, BluezAgentError> {
        let (_auto, pin) = self.check_active_target(&device)?;
        Ok(pin.parse::<u32>().unwrap_or(0))
    }

    async fn display_passkey(&self, device: ObjectPath<'_>, passkey: u32, _entered: u16) {
        eprintln!(
            "remote-audio: passkey for {}: {passkey:06}",
            device.as_str()
        );
    }

    async fn request_confirmation(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
    ) -> std::result::Result<(), BluezAgentError> {
        let dev_addr = addr_from_device_path(device.as_str()).unwrap_or_default();
        let rx = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = guard.as_mut() else {
                return Err(BluezAgentError::Rejected(
                    "unsolicited pairing rejected".into(),
                ));
            };
            if !dev_addr.is_empty() && !dev_addr.eq_ignore_ascii_case(&active.target_addr) {
                return Err(BluezAgentError::Rejected("pairing device mismatch".into()));
            }
            if active.auto_confirm {
                eprintln!(
                    "remote-audio: auto-confirming pairing for {} (passkey {passkey:06})",
                    active.target_addr
                );
                return Ok(());
            }
            let (tx, rx) = oneshot::channel();
            active.pending_passkey = Some(passkey);
            active.confirm_tx = Some(tx);
            rx
        };

        eprintln!("remote-audio: awaiting confirmation for {dev_addr} passkey {passkey:06}");
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(BluezAgentError::Rejected("rejected by operator".into())),
            _ => Err(BluezAgentError::Canceled("confirmation timed out".into())),
        }
    }

    async fn request_authorization(
        &self,
        device: ObjectPath<'_>,
    ) -> std::result::Result<(), BluezAgentError> {
        self.check_active_target(&device).map(|_| ())
    }

    async fn authorize_service(
        &self,
        device: ObjectPath<'_>,
        _uuid: &str,
    ) -> std::result::Result<(), BluezAgentError> {
        // Allow services on already-active pair target or return Ok when BlueZ routes trusted device.
        let _ = device;
        Ok(())
    }

    async fn cancel(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.as_mut() {
            if let Some(tx) = active.confirm_tx.take() {
                let _ = tx.send(false);
            }
        }
    }
}

struct A2dpSourceEndpoint {
    conn: Connection,
    pump: Arc<AudioPump>,
    state: Arc<Mutex<EndpointState>>,
}

#[interface(name = "org.bluez.MediaEndpoint1")]
impl A2dpSourceEndpoint {
    async fn select_configuration(&self, capabilities: Vec<u8>) -> zbus::fdo::Result<Vec<u8>> {
        select_sbc_config(&capabilities)
            .map(|cfg| cfg.to_vec())
            .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))
    }

    async fn set_configuration(
        &self,
        transport: ObjectPath<'_>,
        properties: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let cfg = prop_bytes(&properties, "Configuration").ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs("missing SBC Configuration property".into())
        })?;
        let params =
            parse_sbc_config(&cfg).map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;

        let transport_path = OwnedObjectPath::from(transport);
        let conn = self.conn.clone();
        let pump = Arc::clone(&self.pump);
        let state = Arc::clone(&self.state);
        let initial_vol = prop_u16(&properties, "Volume");

        // Spawn Acquire() asynchronously so bluetoothd finishes SetConfiguration state transition first.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            if let Err(err) =
                acquire_transport(&conn, &pump, &state, &transport_path, params, initial_vol).await
            {
                eprintln!(
                    "remote-audio: MediaTransport1.Acquire({}) failed: {err:#}",
                    transport_path.as_str()
                );
            }
        });
        Ok(())
    }

    async fn clear_configuration(&self, transport: ObjectPath<'_>) -> zbus::fdo::Result<()> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_transport_path.as_deref() == Some(transport.as_str()) {
            guard.active_transport_path = None;
            guard.active_volume = None;
            let _ = self.pump.send(PumpCommand::ClearTransport);
        }
        Ok(())
    }

    async fn release(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_transport_path = None;
        guard.active_volume = None;
        let _ = self.pump.send(PumpCommand::ClearTransport);
        Ok(())
    }
}

async fn acquire_transport(
    conn: &Connection,
    pump: &AudioPump,
    state: &Mutex<EndpointState>,
    transport_path: &OwnedObjectPath,
    params: nanoaudio_sbc::SbcParameters,
    initial_vol: Option<u16>,
) -> Result<()> {
    let proxy = MediaTransportProxy::builder(conn)
        .path(transport_path)
        .build()
        .await?;

    let mut last_err = None;
    for attempt in 0..3 {
        match proxy.acquire().await {
            Ok((zfd, _read_mtu, write_mtu)) => {
                let fd: std::os::fd::OwnedFd = zfd.into();
                let label = format!(
                    "{} ({} Hz {:?} bp={} mtu={})",
                    transport_path.as_str(),
                    params.sample_rate,
                    params.channel_mode,
                    params.bitpool,
                    write_mtu
                );
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.active_transport_path = Some(transport_path.as_str().to_string());
                    guard.active_volume = initial_vol;
                }
                pump.send(PumpCommand::SetTransport {
                    fd,
                    params,
                    write_mtu: usize::from(write_mtu),
                    label,
                })?;
                return Ok(());
            }
            Err(err) if attempt < 2 => {
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            Err(err) => {
                return Err(err).context("Acquire A2DP transport FD");
            }
        }
    }
    Err(last_err.expect("attempt error")).context("Acquire A2DP transport FD")
}

#[proxy(
    interface = "org.bluez.AgentManager1",
    default_service = "org.bluez",
    default_path = "/org/bluez"
)]
trait AgentManager {
    fn register_agent(&self, agent: ObjectPath<'_>, capability: &str) -> zbus::Result<()>;
    fn request_default_agent(&self, agent: ObjectPath<'_>) -> zbus::Result<()>;
}

#[proxy(interface = "org.bluez.Media1", default_service = "org.bluez")]
trait BluezMedia {
    fn register_endpoint(
        &self,
        endpoint: ObjectPath<'_>,
        properties: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;
}

#[proxy(interface = "org.bluez.Adapter1", default_service = "org.bluez")]
trait BluezAdapter {
    fn start_discovery(&self) -> zbus::Result<()>;
    fn stop_discovery(&self) -> zbus::Result<()>;
    fn remove_device(&self, device: ObjectPath<'_>) -> zbus::Result<()>;
}

#[proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
trait BluezDevice {
    fn pair(&self) -> zbus::Result<()>;
    fn connect(&self) -> zbus::Result<()>;
    fn connect_profile(&self, uuid: &str) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
}

#[proxy(interface = "org.bluez.MediaTransport1", default_service = "org.bluez")]
trait MediaTransport {
    fn acquire(&self) -> zbus::Result<(OwnedFd, u16, u16)>;
}

pub struct BluezManager {
    conn: Connection,
    adapter_path: OwnedObjectPath,
    pairing: Arc<Mutex<Option<ActivePair>>>,
    endpoint_state: Arc<Mutex<EndpointState>>,
    pump: Arc<AudioPump>,
}

impl BluezManager {
    pub async fn connect(
        dbus_addr: &str,
        preferred_adapter: Option<&str>,
        pump: Arc<AudioPump>,
    ) -> Result<Self> {
        let conn = zbus::connection::Builder::address(dbus_addr)
            .build()
            .await
            .with_context(|| format!("connect to bt-bus at {dbus_addr}"))?;

        wait_for_bluez(&conn).await?;

        let pairing = Arc::new(Mutex::new(None));
        let endpoint_state = Arc::new(Mutex::new(EndpointState::default()));

        conn.object_server()
            .at(
                AGENT_PATH,
                PairingAgent {
                    state: Arc::clone(&pairing),
                },
            )
            .await
            .context("register Agent1 object")?;

        conn.object_server()
            .at(
                ENDPOINT_PATH,
                A2dpSourceEndpoint {
                    conn: conn.clone(),
                    pump: Arc::clone(&pump),
                    state: Arc::clone(&endpoint_state),
                },
            )
            .await
            .context("register MediaEndpoint1 object")?;

        let agent_mgr = AgentManagerProxy::new(&conn).await?;
        let agent_obj = ObjectPath::try_from(AGENT_PATH)?;
        agent_mgr
            .register_agent(agent_obj.clone(), "DisplayYesNo")
            .await
            .context("AgentManager1.RegisterAgent")?;
        agent_mgr
            .request_default_agent(agent_obj)
            .await
            .context("AgentManager1.RequestDefaultAgent")?;

        let adapter_path = discover_adapter(&conn, preferred_adapter).await?;

        let media = BluezMediaProxy::builder(&conn)
            .path(&adapter_path)
            .build()
            .await?;
        let mut props: HashMap<&str, Variant<'_>> = HashMap::new();
        props.insert("UUID", Variant::from(A2DP_SOURCE_UUID));
        props.insert("Codec", Variant::from(0u8));
        props.insert("DelayReporting", Variant::from(true));
        props.insert("Capabilities", Variant::from(&A2DP_SBC_CAPABILITIES[..]));
        media
            .register_endpoint(ObjectPath::try_from(ENDPOINT_PATH)?, props)
            .await
            .context("Media1.RegisterEndpoint")?;

        Ok(Self {
            conn,
            adapter_path,
            pairing,
            endpoint_state,
            pump,
        })
    }

    pub async fn adapter_status(&self) -> Result<AdapterStatus> {
        let objects = self.managed_objects().await?;
        let ifaces = objects
            .get(&self.adapter_path)
            .ok_or_else(|| anyhow::anyhow!("adapter {} disappeared", self.adapter_path.as_str()))?;
        let props = ifaces
            .get(&InterfaceName::from_static_str("org.bluez.Adapter1").unwrap())
            .ok_or_else(|| anyhow::anyhow!("missing org.bluez.Adapter1 properties"))?;
        Ok(AdapterStatus {
            path: self.adapter_path.as_str().to_string(),
            address: prop_string(props, "Address").unwrap_or_default(),
            alias: prop_string(props, "Alias").unwrap_or_default(),
            powered: prop_bool(props, "Powered").unwrap_or(false),
            discovering: prop_bool(props, "Discovering").unwrap_or(false),
        })
    }

    pub fn pending_confirmation(&self) -> Option<PendingConfirmation> {
        let guard = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|p| {
            p.pending_passkey.map(|passkey| PendingConfirmation {
                addr: p.target_addr.clone(),
                passkey,
            })
        })
    }

    pub fn active_transport_volume(&self) -> Option<u16> {
        self.endpoint_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_volume
    }

    pub async fn set_powered(&self, powered: bool) -> Result<()> {
        self.set_property(
            self.adapter_path.as_str(),
            "org.bluez.Adapter1",
            "Powered",
            Variant::from(powered),
        )
        .await
    }

    pub async fn set_discovery(&self, enable: bool) -> Result<()> {
        if enable {
            self.set_powered(true).await?;
        }
        let adapter = BluezAdapterProxy::builder(&self.conn)
            .path(&self.adapter_path)
            .build()
            .await?;
        if enable {
            if let Err(err) = adapter.start_discovery().await {
                if !err.to_string().contains("InProgress") {
                    return Err(err).context("StartDiscovery");
                }
            }
        } else if let Err(err) = adapter.stop_discovery().await {
            if !err.to_string().contains("NotReady") && !err.to_string().contains("No discovery") {
                return Err(err).context("StopDiscovery");
            }
        }
        Ok(())
    }

    pub async fn list_devices(&self) -> Result<Vec<DeviceInfo>> {
        let objects = self.managed_objects().await?;
        let dev_iface = InterfaceName::from_static_str("org.bluez.Device1").unwrap();
        let prefix = format!("{}/", self.adapter_path.as_str());
        let mut devices = Vec::new();
        for (path, ifaces) in &objects {
            if !path.as_str().starts_with(&prefix) {
                continue;
            }
            let Some(props) = ifaces.get(&dev_iface) else {
                continue;
            };
            let Some(addr) = prop_string(props, "Address") else {
                continue;
            };
            let name = prop_string(props, "Name");
            let alias = prop_string(props, "Alias");
            let rssi = prop_i16(props, "RSSI");
            let class = prop_u32(props, "Class");
            let icon = prop_string(props, "Icon");
            let uuids = prop_string_vec(props, "UUIDs");
            let is_audio = is_audio_device(&uuids, class, icon.as_deref());
            devices.push(DeviceInfo {
                addr,
                path: path.as_str().to_string(),
                name,
                alias,
                rssi,
                class,
                icon,
                uuids,
                is_audio,
                paired: prop_bool(props, "Paired").unwrap_or(false),
                trusted: prop_bool(props, "Trusted").unwrap_or(false),
                connected: prop_bool(props, "Connected").unwrap_or(false),
            });
        }
        devices.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then(b.is_audio.cmp(&a.is_audio))
                .then(b.rssi.unwrap_or(i16::MIN).cmp(&a.rssi.unwrap_or(i16::MIN)))
                .then_with(|| a.addr.cmp(&b.addr))
        });
        Ok(devices)
    }

    pub async fn pair_device(
        &self,
        addr: &str,
        auto_confirm: bool,
        pin: &str,
        trust: bool,
    ) -> Result<DeviceInfo> {
        self.set_powered(true).await?;
        let dev_path = self.resolve_device_path(addr).await?;
        let normalized = normalize_addr(addr)?;
        {
            let mut guard = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_some() {
                bail!("another pairing operation is already in progress");
            }
            *guard = Some(ActivePair {
                target_addr: normalized.clone(),
                auto_confirm,
                pin: pin.to_string(),
                pending_passkey: None,
                confirm_tx: None,
            });
        }

        let dev = BluezDeviceProxy::builder(&self.conn)
            .path(&dev_path)
            .build()
            .await?;

        let pair_res = tokio::time::timeout(Duration::from_secs(45), dev.pair()).await;
        {
            let mut guard = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }

        match pair_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                if !err.to_string().contains("AlreadyExists") {
                    return Err(err).with_context(|| format!("Pair({normalized})"));
                }
            }
            Err(_) => bail!("Pair({normalized}) timed out"),
        }

        if trust {
            self.set_trusted(addr, true).await?;
        }
        self.connect_a2dp(addr).await
    }

    pub fn confirm_pair(&self, addr: &str, accept: bool) -> Result<()> {
        let mut guard = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.as_mut() else {
            bail!("no pending pairing confirmation");
        };
        if !addr.is_empty() && !addr.eq_ignore_ascii_case(&active.target_addr) {
            bail!(
                "active pairing target is {}, not {}",
                active.target_addr,
                addr
            );
        }
        let Some(tx) = active.confirm_tx.take() else {
            bail!(
                "pairing for {} has not requested confirmation yet",
                active.target_addr
            );
        };
        active.pending_passkey = None;
        let _ = tx.send(accept);
        Ok(())
    }

    pub async fn connect_a2dp(&self, addr: &str) -> Result<DeviceInfo> {
        self.set_powered(true).await?;
        let dev_path = self.resolve_device_path(addr).await?;
        let dev = BluezDeviceProxy::builder(&self.conn)
            .path(&dev_path)
            .build()
            .await?;

        if let Err(err) = dev.connect_profile(A2DP_SINK_UUID).await {
            // Some headsets prefer full Device1.Connect() after initial pair.
            dev.connect()
                .await
                .with_context(|| format!("connect {addr} (A2DP error was: {err})"))?;
        }
        // Give BlueZ a moment to trigger SetConfiguration + Acquire().
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.find_device(addr)
            .await?
            .ok_or_else(|| anyhow::anyhow!("device {addr} missing after connect"))
    }

    pub async fn disconnect(&self, addr: Option<&str>) -> Result<()> {
        let target = match addr {
            Some(a) => vec![self.resolve_device_path(a).await?],
            None => self
                .list_devices()
                .await?
                .into_iter()
                .filter(|d| d.connected)
                .filter_map(|d| OwnedObjectPath::try_from(d.path).ok())
                .collect(),
        };
        for path in target {
            let dev = BluezDeviceProxy::builder(&self.conn)
                .path(&path)
                .build()
                .await?;
            dev.disconnect().await?;
        }
        Ok(())
    }

    pub async fn set_trusted(&self, addr: &str, trusted: bool) -> Result<()> {
        let dev_path = self.resolve_device_path(addr).await?;
        self.set_property(
            dev_path.as_str(),
            "org.bluez.Device1",
            "Trusted",
            Variant::from(trusted),
        )
        .await
    }

    pub async fn remove_device(&self, addr: &str) -> Result<()> {
        let dev_path = self.resolve_device_path(addr).await?;
        let adapter = BluezAdapterProxy::builder(&self.conn)
            .path(&self.adapter_path)
            .build()
            .await?;
        adapter
            .remove_device(ObjectPath::from(dev_path.as_ref()))
            .await
            .with_context(|| format!("RemoveDevice({addr})"))
    }

    pub async fn set_volume(&self, level: u16) -> Result<&'static str> {
        let level = level.min(127);
        let transport_path = self
            .endpoint_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_transport_path
            .clone();

        if let Some(path) = transport_path {
            if self
                .set_property(
                    &path,
                    "org.bluez.MediaTransport1",
                    "Volume",
                    Variant::from(level),
                )
                .await
                .is_ok()
            {
                self.endpoint_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active_volume = Some(level);
                let _ = self.pump.send(PumpCommand::SetSoftwareVolume(127));
                return Ok("avrcp");
            }
        }
        self.pump.send(PumpCommand::SetSoftwareVolume(level))?;
        Ok("software")
    }

    async fn managed_objects(&self) -> Result<ManagedObjects> {
        let om = ObjectManagerProxy::new(&self.conn, "org.bluez", "/").await?;
        om.get_managed_objects()
            .await
            .context("org.bluez ObjectManager.GetManagedObjects")
    }

    async fn find_device(&self, addr: &str) -> Result<Option<DeviceInfo>> {
        let norm = normalize_addr(addr)?;
        Ok(self
            .list_devices()
            .await?
            .into_iter()
            .find(|d| d.addr.eq_ignore_ascii_case(&norm)))
    }

    async fn resolve_device_path(&self, addr: &str) -> Result<OwnedObjectPath> {
        let norm = normalize_addr(addr)?;
        if let Some(dev) = self.find_device(&norm).await? {
            return Ok(OwnedObjectPath::try_from(dev.path)?);
        }
        bail!("unknown Bluetooth device {norm}; run scan first")
    }

    async fn set_property(
        &self,
        path: &str,
        iface: &str,
        prop: &str,
        value: Variant<'_>,
    ) -> Result<()> {
        let proxy = zbus::fdo::PropertiesProxy::builder(&self.conn)
            .destination("org.bluez")
            .path(path)
            .build()
            .await?;
        proxy
            .set(InterfaceName::try_from(iface)?, prop, &value)
            .await
            .with_context(|| format!("set {iface}.{prop} on {path}"))
    }
}

async fn wait_for_bluez(conn: &Connection) -> Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let name: BusName<'_> = "org.bluez".try_into()?;
    for _ in 0..50 {
        if dbus.name_has_owner(name.clone()).await.unwrap_or(false) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("timed out waiting for org.bluez on bt-bus (is bluetoothd running?)")
}

async fn discover_adapter(conn: &Connection, preferred: Option<&str>) -> Result<OwnedObjectPath> {
    let om = ObjectManagerProxy::new(conn, "org.bluez", "/").await?;
    let adapter_iface = InterfaceName::from_static_str("org.bluez.Adapter1").unwrap();
    for _ in 0..30 {
        let objects = om.get_managed_objects().await?;
        if let Some(pref) = preferred {
            let pref_path = OwnedObjectPath::try_from(pref)?;
            if objects
                .get(&pref_path)
                .is_some_and(|m| m.contains_key(&adapter_iface))
            {
                return Ok(pref_path);
            }
        } else if let Some((path, _)) = objects
            .iter()
            .find(|(_, ifaces)| ifaces.contains_key(&adapter_iface))
        {
            return Ok(path.clone());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("no org.bluez.Adapter1 found on org.bluez")
}

fn normalize_addr(addr: &str) -> Result<String> {
    let parts: Vec<&str> = addr.split(':').collect();
    if parts.len() != 6
        || parts
            .iter()
            .any(|p| p.len() != 2 || u8::from_str_radix(p, 16).is_err())
    {
        bail!("invalid Bluetooth address {addr:?}");
    }
    Ok(addr.to_ascii_uppercase())
}

fn addr_from_device_path(path: &str) -> Option<String> {
    let tail = path.rsplit('/').next()?;
    let hex = tail.strip_prefix("dev_")?;
    let addr = hex.replace('_', ":");
    normalize_addr(&addr).ok()
}

fn prop_bool(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    props.get(key).and_then(|v| bool::try_from(v).ok())
}

fn prop_i16(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<i16> {
    props.get(key).and_then(|v| i16::try_from(v).ok())
}

fn prop_u16(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<u16> {
    props.get(key).and_then(|v| u16::try_from(v).ok())
}

fn prop_u32(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<u32> {
    props.get(key).and_then(|v| u32::try_from(v).ok())
}

fn prop_string(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| <&str>::try_from(v).ok().map(ToString::to_string))
}

fn prop_string_vec(props: &HashMap<String, OwnedVariant>, key: &str) -> Vec<String> {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .unwrap_or_default()
}

fn prop_bytes(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<u8>> {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<u8>::try_from(v).ok())
}
