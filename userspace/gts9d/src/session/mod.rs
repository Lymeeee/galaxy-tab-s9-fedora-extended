pub mod state;

use crate::sys::fs::{find_irq_by_suffix, woke_by_irq, SysRoot};
use crate::sys::input::{find_event_device, AsyncInputDevice, EV_KEY, KEY_POWER};
use crate::sys::netlink::NetlinkSocket;
use crate::sys::time::{asleep_secs, monotonic_secs};
use crate::system::charge_guard::{BAT_CAP_NODE, USB_ONLINE_NODE};
use crate::system::controls::FAST_CHARGE_NODE;
use crate::system::dbus_api::{BUS_NAME, OBJECT_PATH};
use crate::system::suspend_guard::CHARGE_HOLD_NODE;
use futures_util::StreamExt;
use state::{
    SessionState, BLANK_AFTER_LOCK_MS, DPMS_NODE, GSD_RESTORE_FILE, IDLE_MS,
    LOCK_IDLE_RETRY_S, LOCK_IDLE_SUSPEND_S, LOCK_POLL_MS, LOCK_WAIT_MS, LONG_MS, POLL_MS,
    WAKE_GRACE_S,
};
use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use zbus::zvariant::{OwnedFd, OwnedValue, Value};
use zbus::{connection, Connection, Proxy};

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
    if let Ok(p) = Proxy::new(sys_conn, BUS_NAME, OBJECT_PATH, BUS_NAME).await {
        if p.call::<_, _, ()>("SetChargeHold", &(enabled,)).await.is_ok() {
            return;
        }
    }
    if root.exists(CHARGE_HOLD_NODE) {
        let _ = root.write_line(CHARGE_HOLD_NODE, if enabled { "1" } else { "0" });
    }
}

async fn set_fast_charge(sys_conn: &Connection, root: &SysRoot, enabled: bool) {
    if let Ok(p) = Proxy::new(sys_conn, BUS_NAME, OBJECT_PATH, BUS_NAME).await {
        if p.call::<_, _, ()>("SetFastCharge", &(enabled,)).await.is_ok() {
            return;
        }
    }
    if root.exists(FAST_CHARGE_NODE) {
        let _ = root.write_line(FAST_CHARGE_NODE, if enabled { "1" } else { "0" });
    }
}

async fn acquire_inhibit(sys_conn: &Connection, reason: &str) -> Result<OwnedFd, String> {
    let p = Proxy::new(
        sys_conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .map_err(|e| e.to_string())?;
    p.call(
        "Inhibit",
        &("sleep:handle-lid-switch", "gts9d-session", reason, "block"),
    )
    .await
    .map_err(|e| e.to_string())
}

async fn get_screen_locked(sess_conn: &Connection) -> bool {
    let Ok(p) = Proxy::new(
        sess_conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    else {
        return false;
    };
    p.call("GetActive", &()).await.unwrap_or(false)
}

async fn set_screen_locked(sess_conn: &Connection, active: bool) {
    if let Ok(p) = Proxy::new(
        sess_conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    {
        let _ = p.call::<_, _, ()>("SetActive", &(active,)).await;
    }
}

async fn get_display_off(sess_conn: &Connection, root: &SysRoot) -> bool {
    if let Ok(p) = Proxy::new(
        sess_conn,
        "org.gnome.Mutter.DisplayConfig",
        "/org/gnome/Mutter/DisplayConfig",
        "org.freedesktop.DBus.Properties",
    )
    .await
    {
        if let Ok(v) = p
            .call::<_, _, OwnedValue>("Get", &("org.gnome.Mutter.DisplayConfig", "PowerSaveMode"))
            .await
        {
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
    if let Ok(p) = Proxy::new(
        sess_conn,
        "org.gnome.Mutter.DisplayConfig",
        "/org/gnome/Mutter/DisplayConfig",
        "org.freedesktop.DBus.Properties",
    )
    .await
    {
        let _ = p
            .call::<_, _, ()>(
                "Set",
                &("org.gnome.Mutter.DisplayConfig", "PowerSaveMode", Value::from(mode)),
            )
            .await;
    }
}

async fn get_idle_ms(sess_conn: &Connection) -> Option<u64> {
    let p = Proxy::new(
        sess_conn,
        "org.gnome.Mutter.IdleMonitor",
        "/org/gnome/Mutter/IdleMonitor/Core",
        "org.gnome.Mutter.IdleMonitor",
    )
    .await
    .ok()?;
    p.call("GetIdletime", &()).await.ok()
}

async fn is_suspend_inhibited(sys_conn: &Connection, sess_conn: &Connection) -> bool {
    if let Ok(p) = Proxy::new(
        sess_conn,
        "org.gnome.SessionManager",
        "/org/gnome/SessionManager",
        "org.gnome.SessionManager",
    )
    .await
    {
        if let Ok(true) = p.call::<_, _, bool>("IsInhibited", &(4u32,)).await {
            return true;
        }
    }
    if let Ok(p) = Proxy::new(
        sys_conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.DBus.Properties",
    )
    .await
    {
        if let Ok(v) = p
            .call::<_, _, OwnedValue>("Get", &("org.freedesktop.login1.Manager", "BlockInhibited"))
            .await
        {
            if let Ok(s) = String::try_from(v) {
                return s.split(':').any(|t| t == "sleep");
            }
        }
    }
    false
}

async fn trigger_suspend(sys_conn: &Connection) {
    if let Ok(p) = Proxy::new(
        sys_conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    {
        let _ = p.call::<_, _, ()>("Suspend", &(false,)).await;
    }
}

async fn trigger_shutdown_dialog(sess_conn: &Connection) {
    if let Ok(p) = Proxy::new(
        sess_conn,
        "org.gnome.SessionManager",
        "/org/gnome/SessionManager",
        "org.gnome.SessionManager",
    )
    .await
    {
        let _ = p.call::<_, _, ()>("Shutdown", &()).await;
    }
}

pub fn run_restore(root: &SysRoot) -> i32 {
    if root.exists(CHARGE_HOLD_NODE) {
        let _ = root.write_line(CHARGE_HOLD_NODE, "0");
    }
    let sf = state_file_path();
    if let Ok(text) = fs::read_to_string(&sf) {
        for line in text.lines() {
            if let Some(val) = line.strip_prefix("fast_charge=") {
                if !val.is_empty() && root.exists(FAST_CHARGE_NODE) {
                    let _ = root.write_line(FAST_CHARGE_NODE, val);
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
    sess_conn: &Connection,
    root: &SysRoot,
    st: &mut SessionState,
    ppd_cookie: &mut Option<u32>,
) {
    if st.engaged {
        return;
    }
    let prev_fast = root.read_trimmed(FAST_CHARGE_NODE);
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
        if let Ok(p) = Proxy::new(
            sys_conn,
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        )
        .await
        {
            if let Ok(cookie) = p
                .call::<_, _, u32>(
                    "HoldProfile",
                    &(
                        "power-saver",
                        "Reduce AP draw during screen-off PPS direct charging",
                        "gts9d-session",
                    ),
                )
                .await
            {
                *ppd_cookie = Some(cookie);
            }
        }
    }
    let _ = sess_conn;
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
        if let Ok(p) = Proxy::new(
            sys_conn,
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        )
        .await
        {
            let _ = p.call::<_, _, ()>("ReleaseProfile", &(cookie,)).await;
        }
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
    if guard_needed && guard_inhibit_fd.is_none() && st.can_attempt_inhibit(now) {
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
    if !root.exists(CHARGE_HOLD_NODE) {
        if st.engaged {
            release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        }
        *inhibit_fd = None;
        return;
    }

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

    if !st.engaged {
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
        } else if root.read_i64(CHARGE_HOLD_NODE) != Some(1) {
            if let Some(status) = root.read_trimmed(state::HOLD_STATUS_NODE) {
                if status.contains("cleared=nopps") {
                    st.nopps_ac = true;
                }
            }
            release_charge_mode(sys_conn, root, st, ppd_cookie).await;
        } else if root.read_i64(FAST_CHARGE_NODE) != Some(1) {
            set_fast_charge(sys_conn, root, true).await;
        }
    } else {
        if !st.in_wake_grace(now) && inhibit_fd.is_some() {
            *inhibit_fd = None;
        }
        if display_off {
            if inhibit_fd.is_none() && st.can_attempt_inhibit(now) {
                if let Ok(fd) =
                    acquire_inhibit(sys_conn, "Keep PPS direct charging alive with screen off").await
                {
                    *inhibit_fd = Some(fd);
                }
            }
            engage_charge_mode(sys_conn, sess_conn, root, st, ppd_cookie).await;
        } else if locked && !st.power_key_mark_fresh(now) && idle.map(|v| v >= IDLE_MS).unwrap_or(false) {
            set_power_save_mode(sess_conn, 1).await;
            if inhibit_fd.is_none() && st.can_attempt_inhibit(now) {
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

    let login1_proxy = Proxy::new(
        &sys_conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok();
    let mut prepare_sleep = match login1_proxy.as_ref() {
        Some(p) => p.receive_signal("PrepareForSleep").await.ok(),
        None => None,
    };

    let ss_proxy = Proxy::new(
        &sess_conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    .ok();
    let mut ss_changed = match ss_proxy.as_ref() {
        Some(p) => p.receive_signal("ActiveChanged").await.ok(),
        None => None,
    };

    let mut disp_stream = zbus::MessageStream::from(&sess_conn);
    let mut inhibit_fd: Option<OwnedFd> = None;
    let mut guard_inhibit_fd: Option<OwnedFd> = None;
    let mut ppd_cookie: Option<u32> = None;
    let mut long_press_deadline: Option<tokio::time::Instant> = None;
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
                        let dpms_off = root.read_trimmed(DPMS_NODE).map(|s| s.eq_ignore_ascii_case("off")).unwrap_or(false);
                        let wake_irq_matches = pwrkey_irq.as_deref().map(|irq| {
                            root.read_trimmed("/sys/power/pm_wakeup_irq").as_deref() == Some(irq)
                        }).unwrap_or(false);
                        if st.woke_by_power_key(ev_now, asleep_secs(), dpms_off, wake_irq_matches) {
                            st.power_key_wake_at = Some(ev_now);
                            st.ignore_release = true;
                            if st.display_off || dpms_off {
                                set_power_save_mode(&sess_conn, 0).await;
                            }
                        } else {
                            st.ignore_release = false;
                            long_press_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(LONG_MS));
                        }
                    } else if ev.value == 0 {
                        long_press_deadline = None;
                        if st.ignore_release {
                            st.ignore_release = false;
                            continue;
                        }
                        let lock_enabled = gsettings_get("org.gnome.desktop.screensaver", "lock-enabled")
                            .map(|s| s == "true")
                            .unwrap_or(true);
                        if lock_enabled && !get_screen_locked(&sess_conn).await {
                            set_screen_locked(&sess_conn, true).await;
                            let waited = tokio::time::Instant::now();
                            while waited.elapsed().as_millis() < LOCK_WAIT_MS as u128 {
                                tokio::time::sleep(Duration::from_millis(LOCK_POLL_MS)).await;
                                if get_screen_locked(&sess_conn).await {
                                    break;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(BLANK_AFTER_LOCK_MS)).await;
                        }
                        set_power_save_mode(&sess_conn, 1).await;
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
            Some(msg) = async {
                match prepare_sleep.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(going) = msg.body().deserialize::<bool>() {
                    if going {
                        st.sleeping = true;
                        st.sleep_asleep = asleep_secs();
                        idle_suspend_deadline = None;
                    } else {
                        st.sleeping = false;
                        st.resumed_at = Some(monotonic_secs());
                        st.reset_inhibit_backoff();
                        if !st.bypass_active(&root)
                            && (root.read_i64(USB_ONLINE_NODE) == Some(1) || woke_by_irq(&root, "7-0033"))
                            && root.read_i64(BAT_CAP_NODE).map(|c| c < st.pps_threshold(&root)).unwrap_or(true)
                        {
                            st.nopps_ac = false;
                            st.wake_grace_until = Some(monotonic_secs() + WAKE_GRACE_S);
                            set_fast_charge(&sys_conn, &root, true).await;
                            set_charge_hold(&sys_conn, &root, true).await;
                        }
                        charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                    }
                }
            }
            Some(msg) = async {
                match ss_changed.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(locked) = msg.body().deserialize::<bool>() {
                    st.screen_locked = locked;
                    if st.screen_locked && st.display_off && !st.sleeping {
                        idle_suspend_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(LOCK_IDLE_SUSPEND_S));
                    } else {
                        idle_suspend_deadline = None;
                    }
                    charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                }
            }
            Some(Ok(msg)) = disp_stream.next() => {
                let hdr = msg.header();
                if hdr.interface().map(|i| i.as_str()) == Some("org.freedesktop.DBus.Properties")
                    && hdr.member().map(|m| m.as_str()) == Some("PropertiesChanged")
                {
                    if let Ok((iface, changed, _)) =
                        msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                    {
                        if iface == "org.gnome.Mutter.DisplayConfig" {
                            if let Some(mode_val) = changed.get("PowerSaveMode") {
                                if let Ok(mode) = i32::try_from(mode_val.clone()) {
                                    let was_off = st.display_off;
                                    st.display_off = mode != 0;
                                    if was_off && !st.display_off {
                                        st.display_on_at = Some(monotonic_secs());
                                    }
                                    if st.screen_locked && st.display_off && !st.sleeping {
                                        idle_suspend_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(LOCK_IDLE_SUSPEND_S));
                                    } else {
                                        idle_suspend_deadline = None;
                                    }
                                    charge_tick(&sys_conn, &sess_conn, &root, &mut st, &mut inhibit_fd, &mut guard_inhibit_fd, &mut ppd_cookie).await;
                                }
                            }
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
