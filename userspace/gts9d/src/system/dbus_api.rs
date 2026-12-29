use crate::sys::fs::SysRoot;
use crate::system::controls::{
    fast_charge_node, fast_poll_node, list_controls, live_charge_limit, write_charge_limit_nodes,
};
use crate::system::power::{apply_cgroup_uclamp, apply_profile, get_saved_profile, PowerProfile};
use crate::system::speaker_lock::{is_speaker_disabled, set_speaker_disabled};
use crate::system::spen_button::{get_button_raw, set_button_raw};
use crate::system::suspend_guard::charge_hold_node;
use crate::system::wifi_regdom::{get_saved_regdom, live_phy0_country, set_regdom};
use std::collections::HashMap;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::Value;
use zbus::{fdo, interface, Connection};

pub const BUS_NAME: &str = "io.github.lymeeee.Gts9wifi";
pub const OBJECT_PATH: &str = "/io/github/lymeeee/Gts9wifi";

const ACTION_CONTROL: &str = "io.github.lymeeee.gts9wifi.control";
const ACTION_POWER: &str = "io.github.lymeeee.gts9wifi.power";

pub struct Gts9wifiService {
    root: SysRoot,
    conn: Connection,
}

impl Gts9wifiService {
    pub fn new(root: SysRoot, conn: Connection) -> Self {
        Self { root, conn }
    }

    async fn authorize(&self, hdr: &Header<'_>, action: &str) -> fdo::Result<()> {
        let Some(sender) = hdr.sender() else {
            return Err(fdo::Error::AccessDenied("missing D-Bus sender".into()));
        };
        let sender_str = sender.to_string();

        // Fast path: root is always allowed.
        let uid: u32 = self
            .conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixUser",
                &(sender_str.as_str(),),
            )
            .await
            .map_err(|e| fdo::Error::AccessDenied(format!("uid lookup failed: {e}")))?
            .body()
            .deserialize()
            .map_err(|e| fdo::Error::AccessDenied(format!("uid decode failed: {e}")))?;
        if uid == 0 {
            return Ok(());
        }

        // Polkit check using system-bus-name subject.
        let mut details: HashMap<&str, Value<'_>> = HashMap::new();
        details.insert("name", Value::from(sender_str.as_str()));
        let subject = ("system-bus-name", details);
        let empty_details: HashMap<&str, &str> = HashMap::new();
        let (is_authorized, _is_challenge, _out): (bool, bool, HashMap<String, String>) = self
            .conn
            .call_method(
                Some("org.freedesktop.PolicyKit1"),
                "/org/freedesktop/PolicyKit1/Authority",
                Some("org.freedesktop.PolicyKit1.Authority"),
                "CheckAuthorization",
                &(subject, action, empty_details, 1u32, ""),
            )
            .await
            .map_err(|e| fdo::Error::AccessDenied(format!("polkit error: {e}")))?
            .body()
            .deserialize()
            .map_err(|e| fdo::Error::AccessDenied(format!("polkit decode error: {e}")))?;

        if is_authorized {
            Ok(())
        } else {
            Err(fdo::Error::AccessDenied(format!("not authorized for {action}")))
        }
    }
}

#[interface(name = "io.github.lymeeee.Gts9wifi")]
impl Gts9wifiService {
    async fn list_controls(&self) -> Vec<(String, String, String, String, String)> {
        list_controls(&self.root)
    }

    async fn get_charge_limit(&self) -> String {
        live_charge_limit(&self.root)
    }

    async fn set_charge_limit(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        value: &str,
    ) -> fdo::Result<String> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        let canon = write_charge_limit_nodes(&self.root, value)
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        let _ = Self::charge_limit_changed(&emitter, canon).await;
        Ok(canon.to_string())
    }

    async fn get_spen_button(&self) -> String {
        get_button_raw(&self.root)
    }

    async fn set_spen_button(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        mapping: &str,
    ) -> fdo::Result<()> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        set_button_raw(&self.root, mapping)
            .map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?;
        let _ = Self::spen_button_changed(&emitter, mapping.trim()).await;
        Ok(())
    }

    async fn set_charge_hold(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        enabled: bool,
    ) -> fdo::Result<()> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        let val = if enabled { "1" } else { "0" };
        if let Some(node) = charge_hold_node(&self.root) {
            self.root
                .write_line(&node, val)
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        Ok(())
    }

    async fn set_fast_charge(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        enabled: bool,
    ) -> fdo::Result<()> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        let val = if enabled { "1" } else { "0" };
        if let Some(node) = fast_charge_node(&self.root) {
            self.root
                .write_line(&node, val)
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        Ok(())
    }

    async fn set_fast_poll(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        enabled: bool,
    ) -> fdo::Result<()> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        let val = if enabled { "1" } else { "0" };
        if let Some(node) = fast_poll_node(&self.root) {
            self.root
                .write_line(&node, val)
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        Ok(())
    }

    async fn get_power_profile(&self) -> String {
        get_saved_profile(&self.root)
    }

    async fn get_wifi_regdom(&self) -> (String, String) {
        let saved = get_saved_regdom(&self.root);
        let live = live_phy0_country().unwrap_or_default();
        (saved, live)
    }

    async fn set_wifi_regdom(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        code: &str,
    ) -> fdo::Result<String> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        let canon = set_regdom(&self.root, code)
            .map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?;
        let _ = Self::wifi_regdom_changed(&emitter, &canon).await;
        Ok(canon)
    }

    async fn get_speaker_disabled(&self) -> bool {
        is_speaker_disabled(&self.root)
    }

    async fn set_speaker_disabled(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        disabled: bool,
    ) -> fdo::Result<bool> {
        self.authorize(&hdr, ACTION_CONTROL).await?;
        let root = self.root.clone();
        let state = tokio::task::spawn_blocking(move || set_speaker_disabled(&root, disabled))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        let _ = Self::speaker_disabled_changed(&emitter, state).await;
        Ok(state)
    }

    async fn sync_cgroup_uclamp(&self) -> fdo::Result<()> {
        let p = PowerProfile::parse(&get_saved_profile(&self.root))
            .unwrap_or(PowerProfile::Balanced);
        apply_cgroup_uclamp(&self.root, p);
        Ok(())
    }

    async fn set_power_profile(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        profile: &str,
    ) -> fdo::Result<()> {
        self.authorize(&hdr, ACTION_POWER).await?;
        let p = PowerProfile::parse(profile)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("unknown profile: {profile}")))?;
        apply_profile(&self.root, p).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    #[zbus(signal)]
    async fn charge_limit_changed(emitter: &SignalEmitter<'_>, value: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn spen_button_changed(emitter: &SignalEmitter<'_>, mapping: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn wifi_regdom_changed(emitter: &SignalEmitter<'_>, code: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn speaker_disabled_changed(emitter: &SignalEmitter<'_>, disabled: bool) -> zbus::Result<()>;
}
