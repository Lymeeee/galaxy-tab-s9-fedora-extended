use crate::sys::fs::SysRoot;
use crate::sys::inotify::DirWatcher;
use crate::sys::input::{find_event_device, query_key_bit, AsyncInputDevice, UinputKeyboard, BTN_TOOL_PEN, EV_KEY};
use crate::sys::sysfs_notify::SysfsNotifyWatcher;
use crate::system::spen_button::{load_button_keys, SPEN_BUTTON_DIR};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, Connection, DBusError, MatchRule, MessageStream};

const SPEN_SERVICE_1: &str = "0000fd6c-0000-1000-8000-00805f9b34fb";
const SPEN_SERVICE_2: &str = "0000fef5-0000-1000-8000-00805f9b34fb";
const BATTERY_UUID: &str = "5a87b4ef-3bfa-76a8-e642-92933c31434f";
const MODE_UUID: &str = "aca1ab48-08ba-e79e-ab48-a9b9e6429293";
const BUTTON_UUID: &str = "6c290d2e-1c03-aca1-ab48-a9b908bae79e";

const AGENT_PATH: &str = "/org/gts9wifi/SPenRemote/agent";
const BATTERY_ROOT: &str = "/org/gts9wifi/SPenRemote/battery";
const BATTERY_PEN_PATH: &str = "/org/gts9wifi/SPenRemote/battery/pen";
const BATTERY_FILE: &str = "/run/gts9wifi/spen-battery";

const PAIR_WINDOW_S: f64 = 65.0;
const PAIR_ATTEMPTS: u32 = 2;
const BATTERY_POLL_CHARGING_S: u64 = 60;
const BATTERY_POLL_UNDOCKED_S: u64 = 180;
const UNDOCKED_CONNECT_MAX_FAILURES: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
enum BluezWatchMode {
    None,
    Device(String),
    Pairing,
}

fn battery_poll_interval(docked: bool, last_pct: Option<u8>) -> Option<Duration> {
    if docked && last_pct == Some(100) {
        None
    } else if docked {
        Some(Duration::from_secs(BATTERY_POLL_CHARGING_S))
    } else {
        Some(Duration::from_secs(BATTERY_POLL_UNDOCKED_S))
    }
}

fn connect_backoff(failures: u32, docked: bool) -> Option<Duration> {
    if !docked && failures >= UNDOCKED_CONNECT_MAX_FAILURES {
        return None;
    }
    let secs = match failures {
        0 => 3,
        1 => 8,
        2 => 15,
        3 => 30,
        _ => 60,
    };
    Some(Duration::from_secs(secs))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonEvent {
    Press,
    Release,
}

/// Faithful port of `_button_data` packet decoder from `gts9wifi-spen-remote`.
pub fn decode_button_packet(value: &[u8]) -> Vec<ButtonEvent> {
    let mut events = Vec::new();
    let (mut offset, count) = if value.len() >= 2 && value[0] == 0xF0 {
        (2usize, value[1] as usize)
    } else {
        (0usize, 1usize)
    };
    for _ in 0..count {
        if offset >= value.len() {
            break;
        }
        let header = value[offset];
        if header == 3 {
            events.push(ButtonEvent::Press);
            offset += 1;
        } else if header == 0 && offset + 6 <= value.len() {
            events.push(ButtonEvent::Release);
            offset += 6;
        } else if matches!(header, 14 | 15 | 142 | 143) && offset + 6 <= value.len() {
            if header == 15 || header == 143 {
                events.push(ButtonEvent::Press);
            } else {
                events.push(ButtonEvent::Release);
            }
            offset += 6;
        } else {
            break;
        }
    }
    events
}

fn find_i2c_attr(root: &SysRoot, attr: &str) -> Option<PathBuf> {
    let dir = root.path("/sys/bus/i2c/devices");
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path().join(attr);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn is_spen_name(props: &HashMap<String, OwnedValue>) -> bool {
    let alias = props
        .get("Alias")
        .and_then(|v| String::try_from(v.clone()).ok())
        .unwrap_or_default();
    let name = props
        .get("Name")
        .and_then(|v| String::try_from(v.clone()).ok())
        .unwrap_or_default();
    let chosen = if !alias.is_empty() { alias } else { name };
    chosen.starts_with("SPEN")
}

fn is_spen_device(props: &HashMap<String, OwnedValue>) -> bool {
    if !is_spen_name(props) {
        return false;
    }
    let uuids: HashSet<String> = props
        .get("UUIDs")
        .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_ascii_lowercase())
        .collect();
    uuids.contains(SPEN_SERVICE_1) && uuids.contains(SPEN_SERVICE_2)
}

#[derive(DBusError, Debug)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    Rejected(String),
}

struct AgentState {
    docked: bool,
    pairing: bool,
}

struct SpenAgent {
    state: Arc<Mutex<AgentState>>,
}

impl SpenAgent {
    fn accept(&self) -> Result<(), AgentError> {
        let st = self.state.lock().unwrap();
        if st.docked && st.pairing {
            Ok(())
        } else {
            Err(AgentError::Rejected("Not accepting S Pen pairing".into()))
        }
    }
}

#[interface(name = "org.bluez.Agent1")]
impl SpenAgent {
    fn release(&self) {}

    fn request_pin_code(&self, _device: ObjectPath<'_>) -> Result<String, AgentError> {
        self.accept()?;
        Ok("0000".to_string())
    }

    fn request_passkey(&self, _device: ObjectPath<'_>) -> Result<u32, AgentError> {
        self.accept()?;
        Ok(0)
    }

    fn display_passkey(&self, _device: ObjectPath<'_>, _passkey: u32, _entered: u16) {}

    fn display_pin_code(&self, _device: ObjectPath<'_>, _pincode: &str) {}

    fn request_confirmation(&self, _device: ObjectPath<'_>, _passkey: u32) -> Result<(), AgentError> {
        self.accept()
    }

    fn request_authorization(&self, _device: ObjectPath<'_>) -> Result<(), AgentError> {
        self.accept()
    }

    fn authorize_service(&self, _device: ObjectPath<'_>, _uuid: &str) -> Result<(), AgentError> {
        self.accept()
    }

    fn cancel(&self) {}
}

struct BatteryObject {
    device: String,
    percentage: u8,
}

#[interface(name = "org.bluez.BatteryProvider1")]
impl BatteryObject {
    #[zbus(property)]
    fn device(&self) -> OwnedObjectPath {
        ObjectPath::try_from(self.device.as_str())
            .unwrap_or_else(|_| ObjectPath::from_static_str_unchecked("/"))
            .into()
    }

    #[zbus(property)]
    fn percentage(&self) -> u8 {
        self.percentage
    }

    #[zbus(property)]
    fn source(&self) -> &str {
        "Samsung S Pen"
    }
}

struct RuntimeState {
    root: SysRoot,
    agent_state: Arc<Mutex<AgentState>>,
    button_keys: Option<Vec<u16>>,
    uinput: Option<UinputKeyboard>,
    pen_in_proximity: bool,
    button_down: bool,
    suspending: bool,
    pairing: bool,
    pairing_deadline: Option<Instant>,
    pairing_attempts: u32,
    pairing_attempted: bool,
    next_pair_at: Option<Instant>,
    pairable_before: bool,
    wake_attempted: bool,
    connect_failures: u32,
    repairs: u32,
    last_connect_at: Option<Instant>,
    next_battery_at: Option<Instant>,
    mode_written_for: Option<String>,
    battery_registered_for: Option<String>,
    battery_retry_at: Option<Instant>,
    battery_published: bool,
    last_battery_dev: Option<String>,
    last_battery_pct: Option<u8>,
    gatt_ready_for: Option<String>,
    active_adapter: Option<String>,
    active_device: Option<String>,
    button_char: Option<String>,
    battery_char: Option<String>,
    mode_char: Option<String>,
    notifying_chars: HashSet<String>,
}

impl RuntimeState {
    fn reload_button_config(&mut self) {
        self.button_keys = load_button_keys(&self.root);
        if self.button_keys.is_some() {
            if self.uinput.is_none() {
                self.uinput = UinputKeyboard::create("Galaxy Tab S9 S Pen button").ok();
            }
        } else {
            self.uinput = None;
            self.pen_in_proximity = false;
        }
    }

    fn set_docked(&mut self, docked: bool) {
        let mut st = self.agent_state.lock().unwrap();
        if docked && !st.docked {
            self.pairing_attempted = false;
            self.pairing_attempts = 0;
            self.connect_failures = 0;
            self.wake_attempted = false;
            self.repairs = 0;
        }
        st.docked = docked;
    }

    fn docked(&self) -> bool {
        self.agent_state.lock().unwrap().docked
    }

    fn handle_button_bytes(&mut self, data: &[u8]) {
        if self.docked() {
            return;
        }
        for ev in decode_button_packet(data) {
            match ev {
                ButtonEvent::Press => {
                    if self.button_down {
                        continue;
                    }
                    self.button_down = true;
                    if !self.pen_in_proximity {
                        if let (Some(keys), Some(kb)) = (&self.button_keys, self.uinput.as_mut()) {
                            let _ = kb.chord(keys);
                        }
                    }
                }
                ButtonEvent::Release => {
                    self.button_down = false;
                }
            }
        }
    }

    fn desired_bluez_watch(&self) -> BluezWatchMode {
        if self.suspending {
            BluezWatchMode::None
        } else if self.pairing {
            BluezWatchMode::Pairing
        } else if let Some(dev) = &self.active_device {
            BluezWatchMode::Device(dev.clone())
        } else {
            BluezWatchMode::None
        }
    }

    fn write_battery_file(&self, pct: u8) {
        let _ = self.root.ensure_dir("/run/gts9wifi", 0o755, None);
        let _ = self
            .root
            .atomic_write(BATTERY_FILE, &format!("{pct}\n"), 0o644, None);
    }
}

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

async fn get_managed_objects(conn: &Connection) -> Option<ManagedObjects> {
    conn.call_method(
        Some("org.bluez"),
        "/",
        Some("org.freedesktop.DBus.ObjectManager"),
        "GetManagedObjects",
        &(),
    )
    .await
    .ok()?
    .body()
    .deserialize()
    .ok()
}

async fn update_battery_dbus(
    conn: &Connection,
    st: &mut RuntimeState,
    device: Option<&str>,
    pct: Option<u8>,
) {
    let server = conn.object_server();
    match (device, pct) {
        (Some(dev), Some(p)) if p <= 100 => {
            if st.battery_published
                && st.last_battery_pct == Some(p)
                && st.last_battery_dev.as_deref() == Some(dev)
            {
                return;
            }
            st.write_battery_file(p);
            if let Some(adapter) = dev.rsplit_once("/dev_").map(|x| x.0) {
                let need_reg = st.battery_registered_for.as_deref() != Some(adapter)
                    && st.battery_retry_at.map(|t| Instant::now() >= t).unwrap_or(true);
                if need_reg {
                    let root_path = ObjectPath::from_static_str_unchecked(BATTERY_ROOT);
                    if conn
                        .call_method(
                            Some("org.bluez"),
                            adapter,
                            Some("org.bluez.BatteryProviderManager1"),
                            "RegisterBatteryProvider",
                            &(root_path,),
                        )
                        .await
                        .is_ok()
                    {
                        st.battery_registered_for = Some(adapter.to_string());
                        st.battery_retry_at = None;
                    } else {
                        st.battery_retry_at = Some(Instant::now() + Duration::from_secs(60));
                    }
                }
            }
            if st.battery_published {
                let _ = server
                    .remove::<BatteryObject, _>(BATTERY_PEN_PATH)
                    .await;
            }
            if server
                .at(
                    BATTERY_PEN_PATH,
                    BatteryObject {
                        device: dev.to_string(),
                        percentage: p,
                    },
                )
                .await
                .is_ok()
            {
                st.battery_published = true;
                st.last_battery_dev = Some(dev.to_string());
                st.last_battery_pct = Some(p);
            }
        }
        _ => {
            if st.battery_published {
                let _ = server
                    .remove::<BatteryObject, _>(BATTERY_PEN_PATH)
                    .await;
                st.battery_published = false;
            }
            st.last_battery_dev = None;
            st.last_battery_pct = None;
        }
    }
}

async fn write_adapter_bool(conn: &Connection, adapter: &str, prop: &str, val: bool) {
    let _ = conn
        .call_method(
            Some("org.bluez"),
            adapter,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.bluez.Adapter1", prop, Value::from(val)),
        )
        .await;
}

async fn read_adapter_bool(conn: &Connection, adapter: &str, prop: &str) -> bool {
    let Ok(reply) = conn
        .call_method(
            Some("org.bluez"),
            adapter,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.bluez.Adapter1", prop),
        )
        .await
    else {
        return false;
    };
    reply
        .body()
        .deserialize::<OwnedValue>()
        .ok()
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

async fn finish_pairing(conn: &Connection, st: &mut RuntimeState) {
    if !st.pairing {
        return;
    }
    st.pairing = false;
    st.agent_state.lock().unwrap().pairing = false;
    st.pairing_deadline = None;
    if let Some(adapter) = st.active_adapter.clone() {
        let _ = conn
            .call_method(
                Some("org.bluez"),
                adapter.as_str(),
                Some("org.bluez.Adapter1"),
                "StopDiscovery",
                &(),
            )
            .await;
        write_adapter_bool(conn, &adapter, "Pairable", st.pairable_before).await;
    }
    let ap = ObjectPath::from_static_str_unchecked(AGENT_PATH);
    let _ = conn
        .call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.AgentManager1"),
            "UnregisterAgent",
            &(ap,),
        )
        .await;
}

async fn begin_pairing(conn: &Connection, st: &mut RuntimeState) {
    let Some(reset_path) = find_i2c_attr(&st.root, "pen_ble_reset") else {
        return;
    };
    let Some(adapter) = st.active_adapter.clone() else {
        return;
    };
    st.pairable_before = read_adapter_bool(conn, &adapter, "Pairable").await;
    write_adapter_bool(conn, &adapter, "Powered", true).await;
    write_adapter_bool(conn, &adapter, "Pairable", true).await;

    let ap = ObjectPath::from_static_str_unchecked(AGENT_PATH);
    let _ = conn
        .call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.AgentManager1"),
            "RegisterAgent",
            &(ap.clone(), "DisplayYesNo"),
        )
        .await;
    let _ = conn
        .call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.AgentManager1"),
            "RequestDefaultAgent",
            &(ap,),
        )
        .await;
    let _ = conn
        .call_method(
            Some("org.bluez"),
            adapter.as_str(),
            Some("org.bluez.Adapter1"),
            "StartDiscovery",
            &(),
        )
        .await;
    let _ = fs::write(&reset_path, "1\n");
    st.pairing = true;
    st.agent_state.lock().unwrap().pairing = true;
    st.pairing_deadline = Some(Instant::now() + Duration::from_secs_f64(PAIR_WINDOW_S));
    st.pairing_attempts += 1;
}

async fn refresh_gatt(conn: &Connection, st: &mut RuntimeState, dev_path: &str, objects: &ManagedObjects) {
    let dev_prefix = format!("{dev_path}/");
    let mut btn = None;
    let mut bat = None;
    let mut mode = None;
    for (path, ifaces) in objects {
        let ps = path.as_str();
        if !ps.starts_with(&dev_prefix) {
            continue;
        }
        let Some(ch) = ifaces.get("org.bluez.GattCharacteristic1") else {
            continue;
        };
        let uuid = ch
            .get("UUID")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match uuid.as_str() {
            BUTTON_UUID => btn = Some(ps.to_string()),
            BATTERY_UUID => bat = Some(ps.to_string()),
            MODE_UUID => mode = Some(ps.to_string()),
            _ => {}
        }
    }
    st.button_char = btn.clone();
    st.battery_char = bat.clone();
    st.mode_char = mode.clone();

    if let Some(m) = mode {
        if st.mode_written_for.as_deref() != Some(dev_path) {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            if conn
                .call_method(
                    Some("org.bluez"),
                    m.as_str(),
                    Some("org.bluez.GattCharacteristic1"),
                    "WriteValue",
                    &(vec![0x10u8], opts),
                )
                .await
                .is_ok()
            {
                st.mode_written_for = Some(dev_path.to_string());
            }
        }
    }
    for ch_path in [btn.clone(), bat.clone()].into_iter().flatten() {
        if !st.notifying_chars.contains(&ch_path) {
            if conn
                .call_method(
                    Some("org.bluez"),
                    ch_path.as_str(),
                    Some("org.bluez.GattCharacteristic1"),
                    "StartNotify",
                    &(),
                )
                .await
                .is_ok()
            {
                st.notifying_chars.insert(ch_path);
            }
        }
    }
    if let Some(b) = bat.clone() {
        let due = st.last_battery_pct.is_none()
            || st.next_battery_at.map(|t| Instant::now() >= t).unwrap_or(false);
        if due {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            if let Ok(reply) = conn
                .call_method(
                    Some("org.bluez"),
                    b.as_str(),
                    Some("org.bluez.GattCharacteristic1"),
                    "ReadValue",
                    &(opts,),
                )
                .await
            {
                if let Ok(bytes) = reply.body().deserialize::<Vec<u8>>() {
                    if let Some(&pct) = bytes.first() {
                        if pct <= 100 {
                            update_battery_dbus(conn, st, Some(dev_path), Some(pct)).await;
                        }
                    }
                }
            }
            st.next_battery_at =
                battery_poll_interval(st.docked(), st.last_battery_pct).map(|d| Instant::now() + d);
        }
    }

    let mode_ok = st.mode_char.is_none() || st.mode_written_for.as_deref() == Some(dev_path);
    let btn_ok = btn
        .as_deref()
        .map(|p| st.notifying_chars.contains(p))
        .unwrap_or(false);
    let bat_ok = bat
        .as_deref()
        .map(|p| st.notifying_chars.contains(p))
        .unwrap_or(false);
    if mode_ok && btn_ok && bat_ok {
        st.gatt_ready_for = Some(dev_path.to_string());
    } else {
        st.gatt_ready_for = None;
    }
}

/// Lightweight periodic battery fallback that reads the cached GATT
/// characteristic directly without calling BlueZ `GetManagedObjects`.
async fn poll_battery_char(
    conn: &Connection,
    st: &mut RuntimeState,
) -> Result<Option<Duration>, ()> {
    let Some(dev_path) = st.active_device.clone() else {
        return Err(());
    };
    let Some(bat_path) = st.battery_char.clone() else {
        return Err(());
    };
    if battery_poll_interval(st.docked(), st.last_battery_pct).is_none() {
        st.next_battery_at = None;
        return Ok(None);
    }
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some("org.bluez"),
            bat_path.as_str(),
            Some("org.bluez.GattCharacteristic1"),
            "ReadValue",
            &(opts,),
        )
        .await
        .map_err(|_| ())?;
    if let Ok(bytes) = reply.body().deserialize::<Vec<u8>>() {
        if let Some(&pct) = bytes.first() {
            if pct <= 100 {
                update_battery_dbus(conn, st, Some(&dev_path), Some(pct)).await;
            }
        }
    }
    let wait = battery_poll_interval(st.docked(), st.last_battery_pct);
    st.next_battery_at = wait.map(|d| Instant::now() + d);
    Ok(wait)
}

async fn spen_tick(conn: &Connection, st: &mut RuntimeState) -> Option<Duration> {
    if st.suspending {
        return None;
    }
    let Some(objects) = get_managed_objects(conn).await else {
        return Some(Duration::from_secs(5));
    };

    let mut adapter: Option<String> = None;
    let mut paired_spen: Option<(String, bool, bool)> = None;
    let mut discovered_unpaired: Option<String> = None;

    for (path, ifaces) in &objects {
        if ifaces.contains_key("org.bluez.Adapter1") && adapter.is_none() {
            adapter = Some(path.as_str().to_string());
        }
        if let Some(dev) = ifaces.get("org.bluez.Device1") {
            let paired = dev
                .get("Paired")
                .and_then(|v| bool::try_from(v.clone()).ok())
                .unwrap_or(false);
            let connected = dev
                .get("Connected")
                .and_then(|v| bool::try_from(v.clone()).ok())
                .unwrap_or(false);
            let resolved = dev
                .get("ServicesResolved")
                .and_then(|v| bool::try_from(v.clone()).ok())
                .unwrap_or(false);
            if paired && is_spen_name(dev) {
                paired_spen = Some((path.as_str().to_string(), connected, resolved));
            } else if !paired && is_spen_device(dev) && st.pairing {
                discovered_unpaired = Some(path.as_str().to_string());
            }
        }
    }

    st.active_adapter = adapter.clone();
    let Some(adapter_path) = adapter else {
        return Some(Duration::from_secs(3));
    };

    if let Some((dev_path, connected, resolved)) = paired_spen {
        if st.pairing {
            finish_pairing(conn, st).await;
        }
        st.active_device = Some(dev_path.clone());
        if connected {
            st.connect_failures = 0;
            st.wake_attempted = false;
            if resolved {
                refresh_gatt(conn, st, &dev_path, &objects).await;
                if st.gatt_ready_for.as_deref() == Some(dev_path.as_str()) {
                    return st
                        .next_battery_at
                        .map(|t| t.saturating_duration_since(Instant::now()).max(Duration::from_secs(5)));
                }
                return Some(Duration::from_secs(5));
            }
            st.gatt_ready_for = None;
            return Some(Duration::from_secs(2));
        }

        // Not connected
        st.gatt_ready_for = None;
        st.notifying_chars.clear();
        st.mode_written_for = None;
        update_battery_dbus(conn, st, None, None).await;

        let docked = st.docked();
        if connect_backoff(st.connect_failures, docked).is_none() {
            return None;
        }
        let cooldown_ok = st
            .last_connect_at
            .map(|t| Instant::now() >= t)
            .unwrap_or(true);
        if cooldown_ok {
            if let Err(err) = conn
                .call_method(
                    Some("org.bluez"),
                    dev_path.as_str(),
                    Some("org.bluez.Device1"),
                    "Connect",
                    &(),
                )
                .await
            {
                let msg = err.to_string();
                if !msg.contains("AlreadyConnected") && !msg.contains("InProgress") {
                    st.connect_failures += 1;
                    if st.connect_failures == 1 && docked && !st.wake_attempted {
                        if let Some(wake) = find_i2c_attr(&st.root, "pen_ble_wake") {
                            let _ = fs::write(wake, "1\n");
                            st.wake_attempted = true;
                            st.last_connect_at =
                                Some(Instant::now() + Duration::from_millis(2500));
                            return Some(Duration::from_secs(3));
                        }
                    }
                    let threshold = if find_i2c_attr(&st.root, "pen_ble_wake").is_some() {
                        3
                    } else {
                        2
                    };
                    if st.connect_failures >= threshold && docked && st.repairs < 1 {
                        st.repairs += 1;
                        let dp = ObjectPath::try_from(dev_path.as_str()).unwrap();
                        let _ = conn
                            .call_method(
                                Some("org.bluez"),
                                adapter_path.as_str(),
                                Some("org.bluez.Adapter1"),
                                "RemoveDevice",
                                &(dp,),
                            )
                            .await;
                        st.pairing_attempts = 0;
                        st.pairing_attempted = false;
                        st.next_pair_at = Some(Instant::now() + Duration::from_secs(2));
                        return Some(Duration::from_secs(2));
                    }
                }
            }
            let next_wait = connect_backoff(st.connect_failures, docked);
            st.last_connect_at = next_wait.map(|d| Instant::now() + d);
            return next_wait;
        }
        return st
            .last_connect_at
            .map(|t| t.saturating_duration_since(Instant::now()).max(Duration::from_secs(1)));
    }

    // No paired S Pen
    st.active_device = None;
    st.gatt_ready_for = None;
    st.notifying_chars.clear();
    if !st.docked() {
        if st.pairing {
            finish_pairing(conn, st).await;
        }
        return None;
    }

    if let Some(unpaired) = discovered_unpaired {
        let _ = conn
            .call_method(
                Some("org.bluez"),
                unpaired.as_str(),
                Some("org.bluez.Device1"),
                "Pair",
                &(),
            )
            .await;
    }

    if st.pairing {
        if st.pairing_deadline.map(|d| Instant::now() >= d).unwrap_or(true) {
            finish_pairing(conn, st).await;
            if st.pairing_attempts < PAIR_ATTEMPTS {
                st.next_pair_at = Some(Instant::now() + Duration::from_secs(2));
                return Some(Duration::from_secs(2));
            }
            st.pairing_attempted = true;
            return None;
        }
        return Some(Duration::from_secs(2));
    }

    if !st.pairing_attempted {
        if let Some(t) = st.next_pair_at {
            if Instant::now() < t {
                return Some(t.saturating_duration_since(Instant::now()).max(Duration::from_secs(1)));
            }
        }
        begin_pairing(conn, st).await;
        return Some(Duration::from_secs(2));
    }
    None
}

enum SpenSignal {
    PrepareForSleep(bool),
    BluezOwnerChanged,
    GattValue { path: String, bytes: Vec<u8> },
    DeviceChanged { path: String },
    InterfacesAdded,
}

/// Manages the D-Bus signal subscription for `org.bluez` scoped to the current
/// state so `dbus-broker` drops unrelated BLE advertisement/RSSI traffic in
/// the broker instead of waking `gts9d`.
struct BluezWatcher {
    mode: BluezWatchMode,
    task: Option<JoinHandle<()>>,
}

impl BluezWatcher {
    fn new() -> Self {
        Self {
            mode: BluezWatchMode::None,
            task: None,
        }
    }

    async fn sync(
        &mut self,
        conn: &Connection,
        desired: BluezWatchMode,
        sig_tx: &mpsc::UnboundedSender<SpenSignal>,
    ) {
        if self.mode == desired {
            return;
        }
        if let Some(handle) = self.task.take() {
            handle.abort();
            let _ = handle.await;
        }
        self.mode = BluezWatchMode::None;

        let rule = match desired {
            BluezWatchMode::None => return,
            BluezWatchMode::Device(ref dev_path) => MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.bluez")
                .ok()
                .and_then(|b| b.interface("org.freedesktop.DBus.Properties").ok())
                .and_then(|b| b.member("PropertiesChanged").ok())
                .and_then(|b| b.path_namespace(dev_path.as_str()).ok())
                .map(|b| b.build().to_owned()),
            BluezWatchMode::Pairing => MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.bluez")
                .ok()
                .map(|b| b.build().to_owned()),
        };

        let Some(rule) = rule else {
            return;
        };
        let Ok(mut stream) = MessageStream::for_match_rule(rule, conn, Some(128)).await else {
            return;
        };
        self.mode = desired;
        let tx = sig_tx.clone();
        self.task = Some(tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let hdr = msg.header();
                let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
                let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
                let path = hdr.path().map(|p| p.as_str()).unwrap_or("");
                if iface == "org.freedesktop.DBus.Properties" && member == "PropertiesChanged" {
                    if let Ok((changed_iface, changed, _)) = msg
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                    {
                        if changed_iface == "org.bluez.GattCharacteristic1" {
                            if let Some(val) = changed.get("Value") {
                                if let Ok(bytes) = Vec::<u8>::try_from(val.clone()) {
                                    if tx
                                        .send(SpenSignal::GattValue {
                                            path: path.to_string(),
                                            bytes,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        } else if changed_iface == "org.bluez.Device1" {
                            let relevant = changed.keys().any(|k| {
                                matches!(
                                    k.as_str(),
                                    "Connected"
                                        | "Paired"
                                        | "ServicesResolved"
                                        | "UUIDs"
                                        | "Name"
                                        | "Alias"
                                )
                            });
                            if relevant
                                && tx
                                    .send(SpenSignal::DeviceChanged {
                                        path: path.to_string(),
                                    })
                                    .is_err()
                            {
                                break;
                            }
                        }
                    }
                } else if iface == "org.freedesktop.DBus.ObjectManager"
                    && member == "InterfacesAdded"
                    && tx.send(SpenSignal::InterfacesAdded).is_err()
                {
                    break;
                }
            }
        }));
    }
}

pub async fn run_spen_remote(conn: Connection, root: SysRoot) {
    let initial_docked = find_i2c_attr(&root, "pen_docked")
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    let agent_state = Arc::new(Mutex::new(AgentState {
        docked: initial_docked,
        pairing: false,
    }));

    let _ = conn
        .object_server()
        .at(
            AGENT_PATH,
            SpenAgent {
                state: agent_state.clone(),
            },
        )
        .await;
    let _ = conn
        .object_server()
        .at(BATTERY_ROOT, zbus::fdo::ObjectManager)
        .await;

    let mut st = RuntimeState {
        root: root.clone(),
        agent_state,
        button_keys: None,
        uinput: None,
        pen_in_proximity: true, // fail-closed until Wacom reports otherwise
        button_down: false,
        suspending: false,
        pairing: false,
        pairing_deadline: None,
        pairing_attempts: 0,
        pairing_attempted: false,
        next_pair_at: None,
        pairable_before: false,
        wake_attempted: false,
        connect_failures: 0,
        repairs: 0,
        last_connect_at: None,
        next_battery_at: None,
        mode_written_for: None,
        battery_registered_for: None,
        battery_retry_at: None,
        battery_published: false,
        last_battery_dev: None,
        last_battery_pct: None,
        gatt_ready_for: None,
        active_adapter: None,
        active_device: None,
        button_char: None,
        battery_char: None,
        mode_char: None,
        notifying_chars: HashSet::new(),
    };
    st.reload_button_config();

    let dock_watcher = find_i2c_attr(&root, "pen_docked").and_then(SysfsNotifyWatcher::spawn);
    let (_dock_guard, mut dock_chan) = match dock_watcher {
        Some((w, rx)) => (Some(w), Some(rx)),
        None => (None, None),
    };

    let wacom_dev = find_event_device(&root, |n| n.contains("Wacom") && n.contains("Pen"))
        .and_then(|p| AsyncInputDevice::open(&p).ok());
    if let Some(ref w) = wacom_dev {
        st.pen_in_proximity = query_key_bit(w.raw_fd(), BTN_TOOL_PEN).unwrap_or(true);
    } else {
        st.pen_in_proximity = false;
    }

    let cfg_watcher = DirWatcher::watch(&[SPEN_BUTTON_DIR]).ok();

    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SpenSignal>();

    // Watch only `org.bluez` bus name changes so a bluetoothd restart resets
    // cached GATT state without subscribing to unrelated BLE signals.
    if let Some(noc_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .ok()
        .and_then(|b| b.interface("org.freedesktop.DBus").ok())
        .and_then(|b| b.member("NameOwnerChanged").ok())
        .and_then(|b| b.arg(0, "org.bluez").ok())
        .map(|b| b.build())
    {
        if let Ok(mut noc_stream) = MessageStream::for_match_rule(noc_rule, &conn, Some(16)).await {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = noc_stream.next().await {
                    if let Ok((name, _, _)) = msg.body().deserialize::<(String, String, String)>() {
                        if name == "org.bluez" && tx.send(SpenSignal::BluezOwnerChanged).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }

    if let Some(sleep_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")
        .ok()
        .and_then(|b| b.interface("org.freedesktop.login1.Manager").ok())
        .and_then(|b| b.member("PrepareForSleep").ok())
        .and_then(|b| b.path("/org/freedesktop/login1").ok())
        .map(|b| b.build())
    {
        if let Ok(mut sleep_stream) =
            MessageStream::for_match_rule(sleep_rule, &conn, Some(64)).await
        {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = sleep_stream.next().await {
                    if let Ok(going) = msg.body().deserialize::<bool>() {
                        if tx.send(SpenSignal::PrepareForSleep(going)).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }

    let mut bluez_watch = BluezWatcher::new();
    let mut next_tick = spen_tick(&conn, &mut st).await;
    bluez_watch
        .sync(&conn, st.desired_bluez_watch(), &sig_tx)
        .await;

    loop {
        let timer = async {
            match next_tick {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = timer => {
                if !st.suspending && st.gatt_ready_for.is_some() {
                    match poll_battery_char(&conn, &mut st).await {
                        Ok(wait) => next_tick = wait,
                        Err(()) => {
                            st.gatt_ready_for = None;
                            next_tick = spen_tick(&conn, &mut st).await;
                        }
                    }
                } else {
                    next_tick = spen_tick(&conn, &mut st).await;
                }
                bluez_watch.sync(&conn, st.desired_bluez_watch(), &sig_tx).await;
            }
            Some(docked) = async {
                match dock_chan.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if docked == st.docked() {
                    continue;
                }
                st.set_docked(docked);
                if st.gatt_ready_for.is_some() {
                    let wait = battery_poll_interval(st.docked(), st.last_battery_pct);
                    st.next_battery_at = wait.map(|d| Instant::now() + d);
                    next_tick = wait;
                } else {
                    next_tick = spen_tick(&conn, &mut st).await;
                    bluez_watch.sync(&conn, st.desired_bluez_watch(), &sig_tx).await;
                }
            }
            Ok(events) = async {
                match wacom_dev.as_ref() {
                    Some(dev) => dev.read_events().await,
                    None => std::future::pending().await,
                }
            } => {
                for ev in events {
                    if ev.type_ == EV_KEY && ev.code == BTN_TOOL_PEN {
                        let was_prox = st.pen_in_proximity;
                        st.pen_in_proximity = ev.value != 0;
                        // If an undocked pen went silent and we stopped
                        // periodic Connect() retries, try reconnecting once
                        // the user brings the pen back to the screen.
                        if !was_prox
                            && st.pen_in_proximity
                            && !st.suspending
                            && st.active_device.is_some()
                            && st.gatt_ready_for.is_none()
                            && next_tick.is_none()
                        {
                            st.connect_failures = 0;
                            st.last_connect_at = None;
                            next_tick = Some(Duration::from_millis(100));
                        }
                    }
                }
            }
            Ok(names) = async {
                match cfg_watcher.as_ref() {
                    Some(w) => w.next_names().await,
                    None => std::future::pending().await,
                }
            } => {
                if names.iter().any(|n| n == "spen-button") {
                    st.reload_button_config();
                }
            }
            Some(sig) = sig_rx.recv() => {
                match sig {
                    SpenSignal::PrepareForSleep(going) => {
                        if going {
                            st.suspending = true;
                            next_tick = None;
                        } else {
                            st.suspending = false;
                            st.gatt_ready_for = None;
                            st.repairs = 0;
                            st.connect_failures = 0;
                            st.pairing_attempted = false;
                            st.pairing_attempts = 0;
                            st.wake_attempted = false;
                            st.last_connect_at = Some(Instant::now() + Duration::from_millis(2500));
                            next_tick = Some(Duration::from_secs(3));
                        }
                        bluez_watch.sync(&conn, st.desired_bluez_watch(), &sig_tx).await;
                    }
                    SpenSignal::BluezOwnerChanged => {
                        st.gatt_ready_for = None;
                        st.notifying_chars.clear();
                        st.mode_written_for = None;
                        st.battery_registered_for = None;
                        st.active_device = None;
                        st.active_adapter = None;
                        st.connect_failures = 0;
                        st.last_connect_at = None;
                        next_tick = Some(Duration::from_millis(200));
                        bluez_watch.sync(&conn, st.desired_bluez_watch(), &sig_tx).await;
                    }
                    SpenSignal::GattValue { path, bytes } => {
                        if st.button_char.as_deref() == Some(path.as_str()) {
                            st.handle_button_bytes(&bytes);
                        } else if st.battery_char.as_deref() == Some(path.as_str()) {
                            if let Some(&pct) = bytes.first() {
                                if pct <= 100 {
                                    let dev = st.active_device.clone();
                                    update_battery_dbus(&conn, &mut st, dev.as_deref(), Some(pct))
                                        .await;
                                    let wait =
                                        battery_poll_interval(st.docked(), st.last_battery_pct);
                                    st.next_battery_at = wait.map(|d| Instant::now() + d);
                                    if st.gatt_ready_for.is_some() {
                                        next_tick = wait;
                                    }
                                }
                            }
                        }
                    }
                    SpenSignal::DeviceChanged { path } => {
                        let relevant = st.pairing
                            || st.active_device.as_deref() == Some(path.as_str())
                            || (!st.docked() && st.active_device.is_none());
                        if relevant {
                            st.gatt_ready_for = None;
                            next_tick = Some(Duration::from_millis(50));
                        }
                    }
                    SpenSignal::InterfacesAdded => {
                        if st.pairing {
                            next_tick = Some(Duration::from_millis(100));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_spen_button_frames() {
        assert_eq!(decode_button_packet(&[3]), vec![ButtonEvent::Press]);
        assert_eq!(
            decode_button_packet(&[0, 1, 2, 3, 4, 5]),
            vec![ButtonEvent::Release]
        );
        assert_eq!(
            decode_button_packet(&[15, 0, 0, 0, 0, 0]),
            vec![ButtonEvent::Press]
        );
        assert_eq!(
            decode_button_packet(&[142, 0, 0, 0, 0, 0]),
            vec![ButtonEvent::Release]
        );
        assert_eq!(
            decode_button_packet(&[0xF0, 2, 3, 0, 0, 0, 0, 0, 0]),
            vec![ButtonEvent::Press, ButtonEvent::Release]
        );
    }

    #[test]
    fn spen_battery_poll_policy() {
        assert_eq!(battery_poll_interval(true, Some(100)), None);
        assert_eq!(
            battery_poll_interval(true, Some(85)),
            Some(Duration::from_secs(BATTERY_POLL_CHARGING_S))
        );
        assert_eq!(
            battery_poll_interval(true, None),
            Some(Duration::from_secs(BATTERY_POLL_CHARGING_S))
        );
        assert_eq!(
            battery_poll_interval(false, Some(100)),
            Some(Duration::from_secs(BATTERY_POLL_UNDOCKED_S))
        );
        assert_eq!(
            battery_poll_interval(false, Some(40)),
            Some(Duration::from_secs(BATTERY_POLL_UNDOCKED_S))
        );
    }

    #[test]
    fn spen_connect_backoff_policy() {
        assert_eq!(connect_backoff(0, false), Some(Duration::from_secs(3)));
        assert_eq!(connect_backoff(1, false), Some(Duration::from_secs(8)));
        assert_eq!(connect_backoff(2, false), Some(Duration::from_secs(15)));
        assert_eq!(connect_backoff(3, false), None);
        assert_eq!(connect_backoff(3, true), Some(Duration::from_secs(30)));
        assert_eq!(connect_backoff(4, true), Some(Duration::from_secs(60)));
        assert_eq!(connect_backoff(10, true), Some(Duration::from_secs(60)));
    }
}
