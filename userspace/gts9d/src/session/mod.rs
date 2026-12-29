pub mod state;

use crate::sys::fs::{find_irq_by_suffix, SysRoot};
use crate::sys::inotify::DirWatcher;
use crate::sys::input::{find_event_device, AsyncInputDevice, EV_KEY, KEY_POWER};
use crate::sys::netlink::NetlinkSocket;
use crate::sys::time::{asleep_secs, monotonic_secs};
use crate::system::charge_guard::{BAT_CAP_NODE, USB_ONLINE_NODE};
use crate::system::controls::{fast_charge_node, STATE_DIR};
use crate::system::dbus_api::{BUS_NAME, OBJECT_PATH};
use crate::system::suspend_guard::{charge_hold_node, woke_by_pd_irq};
use futures_util::StreamExt;
use state::{
    SessionState, BLANK_AFTER_LOCK_MS, DPMS_NODE, GSD_RESTORE_FILE, IDLE_MS, LOCK_IDLE_RETRY_S,
    LOCK_IDLE_SUSPEND_S, LOCK_POLL_MS, LOCK_WAIT_MS, LONG_MS, POLL_MS, WAKE_GRACE_S,
};
use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use zbus::zvariant::{OwnedFd, OwnedValue, Value};
use zbus::{connection, Connection, MatchRule, MessageStream};

const DBUS_TIMEOUT: Duration = Duration::from_secs(2);
const PANEL_VRR_FPS_NODE: &str = "/sys/class/backlight/ae94000.dsi.0/vrr_fps";
const ADAPTIVE_VRR_FILE: &str = "/var/lib/gts9wifi/adaptive-vrr";
const VRR_IDLE_MS: u64 = 2500;

enum SessionSignal {
    PrepareForSleep(bool),
    ScreenSaverActive(bool),
    DisplayPowerSave(i32),
    MonitorsChanged,
    IdleWatchFired(u32),
}

fn adaptive_vrr_enabled(root: &SysRoot) -> bool {
    matches!(
        root.read_trimmed(ADAPTIVE_VRR_FILE).as_deref(),
        Some("1" | "true" | "on")
    )
}

fn write_vrr_fps(root: &SysRoot, fps: u8, last: &mut u8) {
    if *last == fps {
        return;
    }
    if root.exists(PANEL_VRR_FPS_NODE) && root.write_line(PANEL_VRR_FPS_NODE, &fps.to_string()).is_ok() {
        *last = fps;
    }
}

async fn sync_cgroup_uclamp(sys_conn: &Connection) {
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sys_conn.call_method(
            Some(BUS_NAME),
            OBJECT_PATH,
            Some(BUS_NAME),
            "SyncCgroupUclamp",
            &(),
        ),
    )
    .await;
}

async fn add_idle_watch(sess_conn: &Connection, interval_ms: u64) -> Option<u32> {
    let reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.Mutter.IdleMonitor"),
            "/org/gnome/Mutter/IdleMonitor/Core",
            Some("org.gnome.Mutter.IdleMonitor"),
            "AddIdleWatch",
            &(interval_ms,),
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<u32>().ok()
}

async fn add_user_active_watch(sess_conn: &Connection) -> Option<u32> {
    let reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.Mutter.IdleMonitor"),
            "/org/gnome/Mutter/IdleMonitor/Core",
            Some("org.gnome.Mutter.IdleMonitor"),
            "AddUserActiveWatch",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<u32>().ok()
}

async fn query_dsi_orientation(sess_conn: &Connection) -> Option<&'static str> {
    type MonitorMode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
    type PhysicalMonitor = (
        (String, String, String, String),
        Vec<MonitorMode>,
        HashMap<String, OwnedValue>,
    );
    type LogicalMonitor = (
        i32,
        i32,
        f64,
        u32,
        bool,
        Vec<(String, String, String, String)>,
        HashMap<String, OwnedValue>,
    );
    let reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let (_serial, _mons, logical, _props): (
        u32,
        Vec<PhysicalMonitor>,
        Vec<LogicalMonitor>,
        HashMap<String, OwnedValue>,
    ) = reply.body().deserialize().ok()?;

    let mut fallback: Option<u32> = None;
    for lm in &logical {
        let transform = lm.3;
        if lm.5.iter().any(|m| m.0.starts_with("DSI")) {
            return Some(match transform {
                1 => "left-up",
                2 => "bottom-up",
                3 => "right-up",
                _ => "normal",
            });
        }
        if lm.4 {
            fallback = Some(transform);
        }
    }
    fallback.map(|t| match t {
        1 => "left-up",
        2 => "bottom-up",
        3 => "right-up",
        _ => "normal",
    })
}

fn apply_speaker_orientation(orient: &'static str, last: &mut Option<&'static str>) {
    if std::path::Path::new("/etc/gts9wifi/speaker-disabled").exists() {
        *last = None;
        return;
    }
    if *last == Some(orient) {
        return;
    }
    if Command::new("/usr/libexec/gts9wifi-speaker-routing")
        .arg(orient)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        *last = Some(orient);
    }
}

fn build_signal_rule(
    sender: &'static str,
    iface: Option<&'static str>,
    member: Option<&'static str>,
    path: Option<&'static str>,
) -> Option<MatchRule<'static>> {
    let mut b = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(sender)
        .ok()?;
    if let Some(i) = iface {
        b = b.interface(i).ok()?;
    }
    if let Some(m) = member {
        b = b.member(m).ok()?;
    }
    if let Some(p) = path {
        b = b.path(p).ok()?;
    }
    Some(b.build())
}

fn state_file_path() -> String {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    format!("{dir}/gts9wifi-charge-mode.state")
}

fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    let out = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Some(s.trim_matches('\'').to_string())
}

fn gsettings_set(schema: &str, key: &str, val: &str) {
    let _ = Command::new("gsettings")
        .args(["set", schema, key, val])
        .status();
}

async fn set_charge_hold(sys_conn: &Connection, root: &SysRoot, enabled: bool) {
    let want = if enabled { 1 } else { 0 };
    let node = charge_hold_node(root);
    if node.as_deref().and_then(|n| root.read_i64(n)) == Some(want) {
        return;
    }
    let val = if enabled { "1" } else { "0" };
    if let Some(node) = node {
        if root.write_line(&node, val).is_ok() {
            return;
        }
    }
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sys_conn.call_method(
            Some(BUS_NAME),
            OBJECT_PATH,
            Some(BUS_NAME),
            "SetChargeHold",
            &(enabled,),
        ),
    )
    .await;
}

async fn set_fast_charge(sys_conn: &Connection, root: &SysRoot, enabled: bool) {
    let want = if enabled { 1 } else { 0 };
    let node = fast_charge_node(root);
    if node.as_deref().and_then(|n| root.read_i64(n)) == Some(want) {
        return;
    }
    let val = if enabled { "1" } else { "0" };
    if let Some(node) = node {
        if root.write_line(&node, val).is_ok() {
            return;
        }
    }
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sys_conn.call_method(
            Some(BUS_NAME),
            OBJECT_PATH,
            Some(BUS_NAME),
            "SetFastCharge",
            &(enabled,),
        ),
    )
    .await;
}

async fn acquire_inhibit(sys_conn: &Connection, reason: &str) -> Result<OwnedFd, String> {
    let reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        sys_conn.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep:handle-lid-switch", "gts9d-session", reason, "block"),
        ),
    )
    .await
    .map_err(|_| "timeout".to_string())?
    .map_err(|e| e.to_string())?;
    reply
        .body()
        .deserialize::<OwnedFd>()
        .map_err(|e| e.to_string())
}

async fn get_screen_locked(sess_conn: &Connection) -> bool {
    let Ok(Ok(reply)) = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.ScreenSaver"),
            "/org/gnome/ScreenSaver",
            Some("org.gnome.ScreenSaver"),
            "GetActive",
            &(),
        ),
    )
    .await
    else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

async fn set_screen_locked(sess_conn: &Connection, active: bool) {
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.ScreenSaver"),
            "/org/gnome/ScreenSaver",
            Some("org.gnome.ScreenSaver"),
            "SetActive",
            &(active,),
        ),
    )
    .await;
}

async fn get_display_off(sess_conn: &Connection, root: &SysRoot) -> bool {
    if let Ok(Ok(reply)) = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.gnome.Mutter.DisplayConfig", "PowerSaveMode"),
        ),
    )
    .await
    {
        if let Ok(v) = reply.body().deserialize::<OwnedValue>() {
            if let Ok(mode) = i32::try_from(v) {
                return mode != 0;
            }
        }
    }
    root.read_trimmed(DPMS_NODE)
        .map(|s| s.eq_ignore_ascii_case("off"))
        .unwrap_or(false)
}

async fn set_power_save_mode(sess_conn: &Connection, mode: i32) {
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(
                "org.gnome.Mutter.DisplayConfig",
                "PowerSaveMode",
                Value::from(mode),
            ),
        ),
    )
    .await;
}

async fn get_idle_ms(sess_conn: &Connection) -> Option<u64> {
    let reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.Mutter.IdleMonitor"),
            "/org/gnome/Mutter/IdleMonitor/Core",
            Some("org.gnome.Mutter.IdleMonitor"),
            "GetIdletime",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<u64>().ok()
}

async fn is_suspend_inhibited(sys_conn: &Connection, sess_conn: &Connection) -> bool {
    if let Ok(Ok(reply)) = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.SessionManager"),
            "/org/gnome/SessionManager",
            Some("org.gnome.SessionManager"),
            "IsInhibited",
            &(4u32,),
        ),
    )
    .await
    {
        if let Ok(true) = reply.body().deserialize::<bool>() {
            return true;
        }
    }
    if let Ok(Ok(reply)) = tokio::time::timeout(
        DBUS_TIMEOUT,
        sys_conn.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Manager", "BlockInhibited"),
        ),
    )
    .await
    {
        if let Ok(v) = reply.body().deserialize::<OwnedValue>() {
            if let Ok(s) = String::try_from(v) {
                return s.split(':').any(|t| t == "sleep");
            }
        }
    }
    false
}

async fn trigger_suspend(sys_conn: &Connection) {
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sys_conn.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Suspend",
            &(false,),
        ),
    )
    .await;
}

async fn trigger_shutdown_dialog(sess_conn: &Connection) {
    let _ = tokio::time::timeout(
        DBUS_TIMEOUT,
        sess_conn.call_method(
            Some("org.gnome.SessionManager"),
            "/org/gnome/SessionManager",
            Some("org.gnome.SessionManager"),
            "Shutdown",
            &(),
        ),
    )
    .await;
}

pub fn run_restore(root: &SysRoot) -> i32 {
    if let Some(node) = charge_hold_node(root) {
        let _ = root.write_line(&node, "0");
    }
    let sf = state_file_path();
    if let Ok(text) = fs::read_to_string(&sf) {
        for line in text.lines() {
            if let Some(val) = line.strip_prefix("fast_charge=") {
                if !val.is_empty() {
                    if let Some(node) = fast_charge_node(root) {
                        let _ = root.write_line(&node, val);
                    }
                }
            } else if let Some(val) = line.strip_prefix("gsd_ac_type=") {
                if !val.is_empty() {
                    gsettings_set(
                        "org.gnome.settings-daemon.plugins.power",
                        "sleep-inactive-ac-type",
                        val,
                    );
                }
            }
        }
        let _ = fs::remove_file(&sf);
    }
    if let Some(gsd) = root.read_trimmed(GSD_RESTORE_FILE) {
        if !gsd.is_empty() {
            gsettings_set(
                "org.gnome.settings-daemon.plugins.power",
                "sleep-inactive-ac-type",
                &gsd,
            );
        }
        let _ = root.remove_file(GSD_RESTORE_FILE);
    }
    0
}

fn save_state_file(st: &SessionState) {
    let content = format!(
        "fast_charge={}\ngsd_ac_type={}\n",
        st.saved_fast_charge.as_deref().unwrap_or(""),
        st.saved_gsd_ac_type.as_deref().unwrap_or("")
    );
    let _ = fs::write(state_file_path(), content);
}

async fn engage_charge_mode(
    sys_conn: &Connection,
    _sess_conn: &Connection,
    root: &SysRoot,
    st: &mut SessionState,
    ppd_cookie: &mut Option<u32>,
) {
    if st.engaged {
        return;
    }
    let prev_fast = fast_charge_node(root).and_then(|n| root.read_trimmed(&n));
    let prev_gsd = gsettings_get(
        "org.gnome.settings-daemon.plugins.power",
        "sleep-inactive-ac-type",
    );
    if let Some(ref g) = prev_gsd {
        let _ = root.write_str(GSD_RESTORE_FILE, &format!("{g}\n"));
    }
    st.saved_fast_charge = prev_fast;
    st.saved_gsd_ac_type = prev_gsd;
    save_state_file(st);

    gsettings_set(
        "org.gnome.settings-daemon.plugins.power",
        "sleep-inactive-ac-type",
        "nothing",
    );
    set_fast_charge(sys_conn, root, true).await;
    set_charge_hold(sys_conn, root, true).await;

    if ppd_cookie.is_none() {
        if let Ok(Ok(reply)) = tokio::time::timeout(
            DBUS_TIMEOUT,
            sys_conn.call_method(
                Some("org.freedesktop.UPower.PowerProfiles"),
                "/org/freedesktop/UPower/PowerProfiles",
                Some("org.freedesktop.UPower.PowerProfiles"),
                "HoldProfile",
                &(
                    "power-saver",
                    "Reduce AP draw during screen-off PPS direct charging",
                    "gts9d-session",
                ),
            ),
        )
        .await
        {
            if let Ok(cookie) = reply.body().deserialize::<u32>() {
                *ppd_cookie = Some(cookie);
            }
        }
    }
    st.engaged = true;
}

async fn release_charge_mode(
    sys_conn: &Connection,
    root: &SysRoot,
    st: &mut SessionState,
    ppd_cookie: &mut Option<u32>,
) {
    if !st.engaged {
        return;
    }
    set_charge_hold(sys_conn, root, false).await;
    if let Some(prev) = st.saved_fast_charge.take() {
        if !prev.is_empty() {
            set_fast_charge(sys_conn, root, prev == "1").await;
        }
    }
    if let Some(gsd) = st.saved_gsd_ac_type.take() {
        gsettings_set(
            "org.gnome.settings-daemon.plugins.power",
            "sleep-inactive-ac-type",
            &gsd,
        );
    }
    let _ = root.remove_file(GSD_RESTORE_FILE);
    let _ = fs::remove_file(state_file_path());
    if let Some(cookie) = ppd_cookie.take() {
        let _ = tokio::time::timeout(
            DBUS_TIMEOUT,
            sys_conn.call_method(
                Some("org.freedesktop.UPower.PowerProfiles"),
                "/org/freedesktop/UPower/PowerProfiles",
                Some("org.freedesktop.UPower.PowerProfiles"),
                "ReleaseProfile",
                &(cookie,),
            ),
        )
        .await;
    }
    st.engaged = false;
}

async fn charge_tick(
    sys_conn: &Connection,
    sess_conn: &Connection,
    root: &SysRoot,
    st: &mut SessionState,
    inhibit_fd: &mut Option<OwnedFd>,
    guard_inhibit_fd: &mut Option<OwnedFd>,
    ppd_cookie: &mut Option<u32>,
) {
    let now = monotonic_secs();

    // 1. Guard inhibit
    let guard_needed = st.guard_reason(root, now).is_some();
    if guard_needed && guard_inhibit_fd.is_none() && !st.sleeping && st.can_attempt_inhibit(now) {
        match acquire_inhibit(
            sys_conn,
            "Prevent deep suspend while charging with charge limit or full bypass enabled",
        )
        .await
        {
            Ok(fd) => {
                *guard_inhibit_fd = Some(fd);
                st.guard_err_logged = false;
            }
            Err(e) => {
                if e.contains("OperationInProgress") {
                    st.note_inhibit_in_progress(now);
                }
                if !st.guard_err_logged {
                    eprintln!("gts9d-session: guard inhibit failed: {e}");
                    st.guard_err_logged = true;
                }
            }
        }
    } else if !guard_needed && guard_inhibit_fd.is_some() {
        *guard_inhibit_fd = None;
    }

    // 2. PPS charge_hold
    let Some(hold_node) = charge_hold_node(root) else {
        if st.engaged {
            release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        }
        *inhibit_fd = None;
        return;
    };

    let online = root.read_i64(USB_ONLINE_NODE) == Some(1);
    let cap = root.read_i64(BAT_CAP_NODE);
    if !online || cap.is_none() {
        if st.in_wake_grace(now) {
            return;
        }
        st.nopps_ac = false;
        release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        *inhibit_fd = None;
        set_charge_hold(sys_conn, root, false).await;
        return;
    }

    if st.bypass_active(root) {
        release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        *inhibit_fd = None;
        set_charge_hold(sys_conn, root, false).await;
        return;
    }

    let cap_val = cap.unwrap();
    if cap_val >= st.pps_threshold(root) {
        if st.limit_on(root) && st.limit_settle_since.is_some() {
            return;
        }
        let was_engaged = st.engaged;
        release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        *inhibit_fd = None;
        set_charge_hold(sys_conn, root, false).await;
        if was_engaged && (st.screen_locked || st.display_off) && guard_inhibit_fd.is_none() {
            trigger_suspend(sys_conn).await;
        }
        return;
    }

    if st.nopps_ac {
        release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        *inhibit_fd = None;
        return;
    }

    if !st.engaged && root.read_i64(&hold_node) != Some(1) {
        set_charge_hold(sys_conn, root, true).await;
    }

    let locked = st.screen_locked;
    let display_off = st.display_off;
    let idle = get_idle_ms(sess_conn).await;

    if st.engaged {
        if !locked && !display_off {
            release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        } else if !display_off {
            if st.power_key_mark_fresh(now) || idle.map(|v| v < IDLE_MS).unwrap_or(false) {
                release_charge_mode(sys_conn, root, st, ppd_cookie).await;
            } else {
                set_power_save_mode(sess_conn, 1).await;
            }
        } else if root.read_i64(&hold_node) != Some(1) {
            if let Some(status) = state::hold_status_node(root).and_then(|n| root.read_trimmed(&n))
            {
                if status.contains("cleared=nopps") {
                    st.nopps_ac = true;
                }
            }
            release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        } else if fast_charge_node(root).and_then(|n| root.read_i64(&n)) != Some(1) {
            set_fast_charge(sys_conn, root, true).await;
        }
    } else {
        if !st.in_wake_grace(now) && inhibit_fd.is_some() {
            *inhibit_fd = None;
        }
        if display_off {
            if inhibit_fd.is_none() && !st.sleeping && st.can_attempt_inhibit(now) {
                if let Ok(fd) =
                    acquire_inhibit(sys_conn, "Keep PPS direct charging alive with screen off").await
                {
                    *inhibit_fd = Some(fd);
                }
            }
            engage_charge_mode(sys_conn, sess_conn, root, st, ppd_cookie).await;
        } else if locked
            && !st.power_key_mark_fresh(now)
            && idle.map(|v| v >= IDLE_MS).unwrap_or(false)
        {
            set_power_save_mode(sess_conn, 1).await;
            if inhibit_fd.is_none() && !st.sleeping && st.can_attempt_inhibit(now) {
                if let Ok(fd) =
                    acquire_inhibit(sys_conn, "Keep PPS direct charging alive with screen off").await
                {
                    *inhibit_fd = Some(fd);
                }
            }
            engage_charge_mode(sys_conn, sess_conn, root, st, ppd_cookie).await;
        }
    }
}

pub async fn run_session(root: SysRoot) -> i32 {
    run_restore(&root);

    let sys_conn = match connection::Builder::system() {
        Ok(b) => match b.build().await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("gts9d-session: system bus error: {e}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("gts9d-session: system bus builder error: {e}");
            return 1;
        }
    };
    let sess_conn = match connection::Builder::session() {
        Ok(b) => match b.build().await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("gts9d-session: session bus error: {e}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("gts9d-session: session bus builder error: {e}");
            return 1;
        }
    };

    let mut st = SessionState::default();
    st.screen_locked = get_screen_locked(&sess_conn).await;
    st.display_off = get_display_off(&sess_conn, &root).await;
    st.last_asleep = asleep_secs();

    let pwrkey_irq = find_irq_by_suffix(&root, "pmic_pwrkey");
    let pwrkey_dev = find_event_device(&root, |n| n == "pmic_pwrkey")
        .and_then(|p| AsyncInputDevice::open(&p).ok());
    let uevent_sock = NetlinkSocket::open().ok();
    let cfg_watcher = DirWatcher::watch(&[STATE_DIR]).ok();

    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SessionSignal>();
    let qcap = 128usize;

    if let Some(rule) = build_signal_rule(
        "org.freedesktop.login1",
        Some("org.freedesktop.login1.Manager"),
        Some("PrepareForSleep"),
        Some("/org/freedesktop/login1"),
    ) {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &sys_conn, Some(qcap)).await {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if let Ok(going) = msg.body().deserialize::<bool>() {
                        if tx.send(SessionSignal::PrepareForSleep(going)).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }

    if let Some(rule) = build_signal_rule(
        "org.gnome.ScreenSaver",
        Some("org.gnome.ScreenSaver"),
        Some("ActiveChanged"),
        Some("/org/gnome/ScreenSaver"),
    ) {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &sess_conn, Some(qcap)).await {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if let Ok(locked) = msg.body().deserialize::<bool>() {
                        if tx.send(SessionSignal::ScreenSaverActive(locked)).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }

    if let Some(rule) = build_signal_rule(
        "org.gnome.Mutter.DisplayConfig",
        Some("org.freedesktop.DBus.Properties"),
        Some("PropertiesChanged"),
        Some("/org/gnome/Mutter/DisplayConfig"),
    ) {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &sess_conn, Some(qcap)).await {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if let Ok((iface, changed, _)) = msg
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                    {
                        if iface == "org.gnome.Mutter.DisplayConfig" {
                            if let Some(mode_val) = changed.get("PowerSaveMode") {
                                if let Ok(mode) = i32::try_from(mode_val.clone()) {
                                    if tx.send(SessionSignal::DisplayPowerSave(mode)).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }
    }

    if let Some(rule) = build_signal_rule(
        "org.gnome.Mutter.DisplayConfig",
        Some("org.gnome.Mutter.DisplayConfig"),
        Some("MonitorsChanged"),
        Some("/org/gnome/Mutter/DisplayConfig"),
    ) {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &sess_conn, Some(qcap)).await {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(_msg)) = stream.next().await {
                    if tx.send(SessionSignal::MonitorsChanged).is_err() {
                        break;
                    }
                }
            });
        }
    }

    if let Some(rule) = build_signal_rule(
        "org.gnome.Mutter.IdleMonitor",
        Some("org.gnome.Mutter.IdleMonitor"),
        Some("WatchFired"),
        Some("/org/gnome/Mutter/IdleMonitor/Core"),
    ) {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &sess_conn, Some(qcap)).await {
            let tx = sig_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if let Ok(id) = msg.body().deserialize::<u32>() {
                        if tx.send(SessionSignal::IdleWatchFired(id)).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }
    drop(sig_tx);

    // Apply per-slice cgroup v2 uclamp now that user@UID.service slices exist.
    sync_cgroup_uclamp(&sys_conn).await;

    // Initial quad-speaker orientation sync & event-driven Adaptive VRR watch.
    let mut last_speaker_orient: Option<&'static str> = None;
    if let Some(orient) = query_dsi_orientation(&sess_conn).await {
        apply_speaker_orientation(orient, &mut last_speaker_orient);
    }
    let mut last_vrr_fps: u8 = 120;
    let vrr_idle_watch_id = add_idle_watch(&sess_conn, VRR_IDLE_MS).await;
    let mut vrr_active_watch_id: Option<u32> = None;

    let mut inhibit_fd: Option<OwnedFd> = None;
    let mut guard_inhibit_fd: Option<OwnedFd> = None;
    let mut ppd_cookie: Option<u32> = None;
    let mut long_press_deadline: Option<tokio::time::Instant> = None;
    let mut lock_poll_deadline: Option<tokio::time::Instant> = None;
    let mut lock_wait_started: Option<tokio::time::Instant> = None;
    let mut blank_deadline: Option<tokio::time::Instant> = None;
    let mut idle_suspend_deadline: Option<tokio::time::Instant> = None;

    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sigint = signal(SignalKind::interrupt()).ok();

    charge_tick(
        &sys_conn,
        &sess_conn,
        &root,
        &mut st,
        &mut inhibit_fd,
        &mut guard_inhibit_fd,
        &mut ppd_cookie,
    )
    .await;

    loop {
        let now = monotonic_secs();
        let poll_needed = st.want_poll(&root, now, guard_inhibit_fd.is_some());

        let poll_fut = async {
            if poll_needed {
                tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let long_fut = async {
            match long_press_deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        let lock_poll_fut = async {
            match lock_poll_deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        let blank_fut = async {
            match blank_deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        let idle_fut = async {
            match idle_suspend_deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = poll_fut => {
                charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
            }
            _ = long_fut => {
                long_press_deadline = None;
                st.ignore_release = true;
                trigger_shutdown_dialog(&sess_conn).await;
            }
            _ = lock_poll_fut => {
                let done = st.screen_locked
                    || get_screen_locked(&sess_conn).await
                    || lock_wait_started
                        .map(|s| s.elapsed().as_millis() >= LOCK_WAIT_MS as u128)
                        .unwrap_or(true);
                if done {
                    lock_poll_deadline = None;
                    lock_wait_started = None;
                    blank_deadline = Some(
                        tokio::time::Instant::now() + Duration::from_millis(BLANK_AFTER_LOCK_MS),
                    );
                } else {
                    lock_poll_deadline = Some(
                        tokio::time::Instant::now() + Duration::from_millis(LOCK_POLL_MS),
                    );
                }
            }
            _ = blank_fut => {
                blank_deadline = None;
                set_power_save_mode(&sess_conn, 1).await;
            }
            _ = idle_fut => {
                if st.screen_locked && st.display_off && !st.sleeping {
                    if is_suspend_inhibited(&sys_conn, &sess_conn).await {
                        idle_suspend_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(LOCK_IDLE_RETRY_S));
                    } else if st.charge_hold_eligible(&root) {
                        set_fast_charge(&sys_conn, &root, true).await;
                        set_charge_hold(&sys_conn, &root, true).await;
                        idle_suspend_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(LOCK_IDLE_RETRY_S));
                    } else {
                        idle_suspend_deadline = None;
                        set_charge_hold(&sys_conn, &root, false).await;
                        trigger_suspend(&sys_conn).await;
                    }
                } else {
                    idle_suspend_deadline = None;
                }
            }
            Ok(events) = async {
                match pwrkey_dev.as_ref() {
                    Some(dev) => dev.read_events().await,
                    None => std::future::pending().await,
                }
            } => {
                for ev in events {
                    if ev.type_ != EV_KEY || ev.code != KEY_POWER {
                        continue;
                    }
                    let ev_now = monotonic_secs();
                    if ev.value == 1 {
                        if lock_poll_deadline.is_some() || blank_deadline.is_some() {
                            lock_poll_deadline = None;
                            lock_wait_started = None;
                            blank_deadline = None;
                            st.ignore_release = true;
                            continue;
                        }
                        let dpms_off = root
                            .read_trimmed(DPMS_NODE)
                            .map(|s| s.eq_ignore_ascii_case("off"))
                            .unwrap_or(false);
                        let wake_irq_matches = pwrkey_irq
                            .as_deref()
                            .map(|irq| {
                                root.read_trimmed("/sys/power/pm_wakeup_irq").as_deref()
                                    == Some(irq)
                            })
                            .unwrap_or(false);
                        if st.woke_by_power_key(ev_now, asleep_secs(), dpms_off, wake_irq_matches) {
                            st.power_key_wake_at = Some(ev_now);
                            st.ignore_release = true;
                            if st.display_off || dpms_off {
                                set_power_save_mode(&sess_conn, 0).await;
                            }
                        } else {
                            st.ignore_release = false;
                            long_press_deadline = Some(
                                tokio::time::Instant::now() + Duration::from_millis(LONG_MS),
                            );
                        }
                    } else if ev.value == 0 {
                        let had_long_timer = long_press_deadline.take().is_some();
                        if st.ignore_release {
                            st.ignore_release = false;
                            continue;
                        }
                        if !had_long_timer {
                            continue;
                        }
                        let lock_enabled =
                            gsettings_get("org.gnome.desktop.screensaver", "lock-enabled")
                                .map(|s| s == "true")
                                .unwrap_or(true);
                        if !lock_enabled || get_screen_locked(&sess_conn).await {
                            set_power_save_mode(&sess_conn, 1).await;
                        } else {
                            set_screen_locked(&sess_conn, true).await;
                            let now_inst = tokio::time::Instant::now();
                            lock_wait_started = Some(now_inst);
                            lock_poll_deadline = Some(now_inst + Duration::from_millis(LOCK_POLL_MS));
                        }
                    }
                }
            }
            Ok(ev) = async {
                match uevent_sock.as_ref() {
                    Some(s) => s.next_event().await,
                    None => std::future::pending().await,
                }
            } => {
                if ev.subsystem == "power_supply" && ev.devname.starts_with("sm5714") {
                    charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                }
            }
            Ok(names) = async {
                match cfg_watcher.as_ref() {
                    Some(w) => w.next_names().await,
                    None => std::future::pending().await,
                }
            } => {
                if names.iter().any(|n| n == "charge-limit") {
                    charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                }
                if names.iter().any(|n| n == "adaptive-vrr") && !adaptive_vrr_enabled(&root) {
                    write_vrr_fps(&root, 120, &mut last_vrr_fps);
                }
            }
            Some(sig) = sig_rx.recv() => {
                match sig {
                    SessionSignal::PrepareForSleep(going) => {
                        if going {
                            st.sleeping = true;
                            st.sleep_asleep = asleep_secs();
                            idle_suspend_deadline = None;
                        } else {
                            let now_mono = monotonic_secs();
                            st.sleeping = false;
                            st.resumed_at = Some(now_mono);
                            st.reset_inhibit_backoff();
                            if !st.bypass_active(&root)
                                && (root.read_i64(USB_ONLINE_NODE) == Some(1)
                                    || woke_by_pd_irq(&root))
                                && root
                                    .read_i64(BAT_CAP_NODE)
                                    .map(|c| c < st.pps_threshold(&root))
                                    .unwrap_or(true)
                            {
                                st.nopps_ac = false;
                                st.wake_grace_until = Some(now_mono + WAKE_GRACE_S);
                                if inhibit_fd.is_none() && st.can_attempt_inhibit(now_mono) {
                                    if let Ok(fd) = acquire_inhibit(
                                        &sys_conn,
                                        "Keep PPS direct charging alive with screen off",
                                    )
                                    .await
                                    {
                                        inhibit_fd = Some(fd);
                                    }
                                }
                                set_fast_charge(&sys_conn, &root, true).await;
                                set_charge_hold(&sys_conn, &root, true).await;
                            }
                            charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                        }
                    }
                    SessionSignal::ScreenSaverActive(locked) => {
                        st.screen_locked = locked;
                        if locked && lock_poll_deadline.is_some() {
                            lock_poll_deadline = None;
                            lock_wait_started = None;
                            blank_deadline = Some(
                                tokio::time::Instant::now()
                                    + Duration::from_millis(BLANK_AFTER_LOCK_MS),
                            );
                        }
                        if st.screen_locked && st.display_off && !st.sleeping {
                            idle_suspend_deadline = Some(
                                tokio::time::Instant::now()
                                    + Duration::from_secs(LOCK_IDLE_SUSPEND_S),
                            );
                        } else {
                            idle_suspend_deadline = None;
                        }
                        charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                    }
                    SessionSignal::DisplayPowerSave(mode) => {
                        let was_off = st.display_off;
                        st.display_off = mode != 0;
                        if was_off && !st.display_off {
                            st.display_on_at = Some(monotonic_secs());
                            write_vrr_fps(&root, 120, &mut last_vrr_fps);
                        }
                        if st.screen_locked && st.display_off && !st.sleeping {
                            idle_suspend_deadline = Some(
                                tokio::time::Instant::now()
                                    + Duration::from_secs(LOCK_IDLE_SUSPEND_S),
                            );
                        } else {
                            idle_suspend_deadline = None;
                        }
                        charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                    }
                    SessionSignal::MonitorsChanged => {
                        if let Some(orient) = query_dsi_orientation(&sess_conn).await {
                            apply_speaker_orientation(orient, &mut last_speaker_orient);
                        }
                    }
                    SessionSignal::IdleWatchFired(id) => {
                        if Some(id) == vrr_idle_watch_id {
                            if !st.display_off && !st.sleeping && adaptive_vrr_enabled(&root) {
                                write_vrr_fps(&root, 60, &mut last_vrr_fps);
                                vrr_active_watch_id = add_user_active_watch(&sess_conn).await;
                            }
                        } else if Some(id) == vrr_active_watch_id {
                            vrr_active_watch_id = None;
                            write_vrr_fps(&root, 120, &mut last_vrr_fps);
                        }
                    }
                }
            }
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            } => break,
            _ = async {
                match sigint.as_mut() {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            } => break,
        }
    }

    release_charge_mode(&sys_conn, &root, &mut st, &mut ppd_cookie).await;
    0
}
