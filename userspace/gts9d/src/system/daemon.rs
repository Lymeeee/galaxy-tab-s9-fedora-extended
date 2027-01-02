use crate::sys::fs::SysRoot;
use crate::sys::inotify::DirWatcher;
use crate::sys::netlink::NetlinkSocket;
use crate::system::charge_guard::evaluate_charge_guard;
use crate::system::controls::STATE_DIR;
use crate::system::dbus_api::{Gts9wifiService, BUS_NAME, OBJECT_PATH};
use crate::system::hbm_guard::{is_screen_dark, HbmGuardState, HBM_NITS_NODE};
use crate::system::power::{
    apply_cgroup_uclamp, get_saved_profile, sync_wifi_powersave, PowerProfile,
};
use crate::system::rtc;
use crate::system::spen_remote::run_spen_remote;
use crate::system::thermal_guard::{apply_thermal_ipa_policy, ThermalGuardState};
use crate::system::wifi_regdom::run_wifi_regdom_guard;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::broadcast;
use zbus::connection;

pub async fn run_daemon(root: SysRoot) -> i32 {
    // Ensure state dir exists with video group access.
    let _ = root.ensure_dir(STATE_DIR, 0o775, Some("video"));
    evaluate_charge_guard(&root);
    let saved_prof =
        PowerProfile::parse(&get_saved_profile(&root)).unwrap_or(PowerProfile::Balanced);
    apply_cgroup_uclamp(&root, saved_prof);
    apply_thermal_ipa_policy(&root);
    sync_wifi_powersave(&root);

    let (uevent_tx, _) = broadcast::channel::<String>(32);
    let (wifi_tx, _) = broadcast::channel::<()>(16);

    // Netlink uevent listener (shared by charge_guard, hbm_guard, and wifi_regdom_guard).
    let tx_nl = uevent_tx.clone();
    let tx_wifi = wifi_tx.clone();
    tokio::spawn(async move {
        let Ok(sock) = NetlinkSocket::open() else {
            return;
        };
        loop {
            match sock.next_event().await {
                Ok(ev) => {
                    if ev.subsystem == "power_supply" && ev.devname.starts_with("sm5714") {
                        let _ = tx_nl.send(ev.devname);
                    } else if ev.subsystem == "ieee80211"
                        || (ev.subsystem == "net"
                            && ev.action == "add"
                            && ev.devname.starts_with("wl"))
                    {
                        let _ = tx_wifi.send(());
                    }
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });

    // Charge guard task (purely event-driven: power_supply uevents + charge-limit file changes).
    let cg_root = root.clone();
    let mut cg_rx = uevent_tx.subscribe();
    tokio::spawn(async move {
        let watcher = DirWatcher::watch(&[STATE_DIR]).ok();
        loop {
            tokio::select! {
                Ok(_) = cg_rx.recv() => {
                    evaluate_charge_guard(&cg_root);
                    sync_wifi_powersave(&cg_root);
                }
                Ok(names) = async {
                    match watcher.as_ref() {
                        Some(w) => w.next_names().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if names.iter().any(|n| n == "charge-limit") {
                        evaluate_charge_guard(&cg_root);
                    }
                }
            }
        }
    });

    // HBM guard task (0 wakeups when screen is off, 5s when HBM active/derating, 30s fallback).
    let hbm_root = root.clone();
    let mut hbm_rx = uevent_tx.subscribe();
    tokio::spawn(async move {
        let mut guard = HbmGuardState::default();
        guard.apply(&hbm_root);
        loop {
            let interval = if is_screen_dark(&hbm_root) {
                None
            } else {
                let hbm_active = hbm_root.read_i64(HBM_NITS_NODE).unwrap_or(0) > 0;
                if hbm_active || guard.is_locked() {
                    Some(Duration::from_secs(5))
                } else {
                    Some(Duration::from_secs(30))
                }
            };
            let timer = async {
                match interval {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = timer => {
                    guard.apply(&hbm_root);
                }
                Ok(_) = hbm_rx.recv() => {
                    guard.apply(&hbm_root);
                }
            }
        }
    });

    // Skin-temperature thermal guard (0 wakeups when screen is dark and cool;
    // 10s awake / 5s throttling, wakes on power_supply uevents & power-profile changes).
    let tg_root = root.clone();
    let mut tg_rx = uevent_tx.subscribe();
    tokio::spawn(async move {
        let mut guard = ThermalGuardState::default();
        let watcher = DirWatcher::watch(&[STATE_DIR]).ok();
        guard.apply(&tg_root, false);
        loop {
            let interval = if is_screen_dark(&tg_root) && guard.tier() == 0 {
                None
            } else if guard.tier() > 0 {
                Some(Duration::from_secs(5))
            } else {
                Some(Duration::from_secs(10))
            };
            let timer = async {
                match interval {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = timer => {
                    guard.apply(&tg_root, false);
                }
                Ok(_) = tg_rx.recv() => {
                    guard.apply(&tg_root, false);
                }
                Ok(names) = async {
                    match watcher.as_ref() {
                        Some(w) => w.next_names().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if names.iter().any(|n| n == "power-profile") {
                        guard.apply(&tg_root, true);
                    }
                }
            }
        }
    });

    // RTC anchor periodic saver (every 30 min instead of 5 min timer).
    let rtc_root = root.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1800));
        ticker.tick().await; // skip immediate first tick
        loop {
            ticker.tick().await;
            let _ = rtc::run_save(&rtc_root, false);
        }
    });

    // Connect to System D-Bus and export io.github.lymeeee.Gts9wifi + S Pen remote.
    let conn = match connection::Builder::system() {
        Ok(b) => match b.name(BUS_NAME) {
            Ok(b) => match b.build().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("gts9d: failed to connect system bus: {e}");
                    return 1;
                }
            },
            Err(e) => {
                eprintln!("gts9d: invalid bus name: {e}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("gts9d: dbus builder error: {e}");
            return 1;
        }
    };

    let svc = Gts9wifiService::new(root.clone(), conn.clone());
    if let Err(e) = conn.object_server().at(OBJECT_PATH, svc).await {
        eprintln!("gts9d: failed to export {OBJECT_PATH}: {e}");
        return 1;
    }

    let spen_conn = conn.clone();
    let spen_root = root.clone();
    tokio::spawn(async move {
        run_spen_remote(spen_conn, spen_root).await;
    });

    let reg_conn = conn.clone();
    let reg_root = root.clone();
    let reg_rx = wifi_tx.subscribe();
    tokio::spawn(async move {
        run_wifi_regdom_guard(reg_conn, reg_root, reg_rx).await;
    });

    // Wait for SIGTERM / SIGINT.
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sigint = signal(SignalKind::interrupt()).ok();
    tokio::select! {
        _ = async {
            match sigterm.as_mut() {
                Some(s) => s.recv().await,
                None => std::future::pending().await,
            }
        } => {}
        _ = async {
            match sigint.as_mut() {
                Some(s) => s.recv().await,
                None => std::future::pending().await,
            }
        } => {}
    }

    let _ = rtc::run_save(&root, false);
    0
}
