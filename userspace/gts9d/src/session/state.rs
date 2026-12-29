use crate::sys::fs::SysRoot;
use crate::system::charge_guard::{BAT_CAP_NODE, BAT_STATUS_NODE, USB_ONLINE_NODE};
use crate::system::controls::{charge_bypass_node, fast_charge_node, END_THR_NODE};
use crate::system::suspend_guard::{charge_hold_node, charge_limit_node};

pub const LONG_MS: u64 = 700;
pub const LOCK_WAIT_MS: u64 = 2000;
pub const LOCK_POLL_MS: u64 = 100;
pub const BLANK_AFTER_LOCK_MS: u64 = 250;
pub const WAKE_GRACE_MS: u64 = 1000;
pub const LOCK_IDLE_SUSPEND_S: u64 = 300;
pub const LOCK_IDLE_RETRY_S: u64 = 60;

pub const POLL_MS: u64 = 2000;
pub const PPS_MAX_THRESHOLD: i64 = 90;
pub const LIMIT_SETTLE_TIMEOUT_S: f64 = 15.0;
pub const INHIBIT_BACKOFF_S: f64 = 2.0;
pub const IDLE_MS: u64 = 5000;
pub const POWER_KEY_GRACE_S: f64 = 5.0;
pub const WAKE_GRACE_S: f64 = 15.0;

pub fn hold_status_node(root: &SysRoot) -> Option<String> {
    root.find_i2c_attr(
        "sm5440-direct",
        "-0063",
        Some("sm5440"),
        "charge_hold_status",
    )
}
pub const DPMS_NODE: &str = "/sys/class/drm/card0-DSI-1/dpms";
pub const GSD_RESTORE_FILE: &str = "/var/lib/gts9wifi/charge-mode-gsd";

#[derive(Default, Debug)]
pub struct SessionState {
    // Power key state
    pub sleeping: bool,
    pub display_off: bool,
    pub screen_locked: bool,
    pub resumed_at: Option<f64>,
    pub display_on_at: Option<f64>,
    pub last_asleep: f64,
    pub ignore_release: bool,
    pub power_key_wake_at: Option<f64>,

    // Charge mode state
    pub engaged: bool,
    pub nopps_ac: bool,
    pub limit_settle_since: Option<f64>,
    pub wake_grace_until: Option<f64>,
    pub inhibit_backoff_until: Option<f64>,
    pub inhibit_err_logged: bool,
    pub guard_err_logged: bool,
    pub sleep_asleep: f64,
    pub saved_fast_charge: Option<String>,
    pub saved_gsd_ac_type: Option<String>,
}

impl SessionState {
    pub fn end_threshold(&self, root: &SysRoot) -> i64 {
        if let Some(thr) = root.read_i64(END_THR_NODE) {
            return thr.clamp(50, 100);
        }
        if charge_limit_node(root).and_then(|n| root.read_i64(&n)) == Some(1) {
            90
        } else {
            100
        }
    }

    pub fn pps_threshold(&self, root: &SysRoot) -> i64 {
        self.end_threshold(root).min(PPS_MAX_THRESHOLD)
    }

    pub fn limit_on(&self, root: &SysRoot) -> bool {
        self.end_threshold(root) < 100
    }

    pub fn bypass_active(&self, root: &SysRoot) -> bool {
        charge_bypass_node(root).and_then(|n| root.read_i64(&n)) == Some(1)
    }

    pub fn charge_hold_eligible(&self, root: &SysRoot) -> bool {
        if self.bypass_active(root) {
            return false;
        }
        if root.read_i64(USB_ONLINE_NODE) != Some(1) {
            return false;
        }
        if let Some(status) = hold_status_node(root).and_then(|n| root.read_trimmed(&n)) {
            if status.contains("cleared=nopps") {
                return false;
            }
        }
        let cap = root.read_i64(BAT_CAP_NODE).unwrap_or(100);
        cap < self.pps_threshold(root) && charge_hold_node(root).is_some()
    }

    /// Exact port of `guard_reason()` from `gts9wifi-charge-mode`.
    pub fn guard_reason(&mut self, root: &SysRoot, now: f64) -> Option<String> {
        let online = root.read_i64(USB_ONLINE_NODE).unwrap_or(0);
        if online != 1 || self.bypass_active(root) {
            self.limit_settle_since = None;
            return None;
        }
        let cap = root.read_i64(BAT_CAP_NODE)?;
        let status = root.read_trimmed(BAT_STATUS_NODE).unwrap_or_default();
        let thr = self.end_threshold(root);

        if thr < 100 {
            if cap < thr {
                self.limit_settle_since = None;
                return Some(format!("charge-limit cap={cap}% < {thr}%"));
            }
            if status == "Charging" {
                let since = *self.limit_settle_since.get_or_insert(now);
                let elapsed = now - since;
                if elapsed < LIMIT_SETTLE_TIMEOUT_S {
                    return Some(format!("charge-limit settling {elapsed:.1}s"));
                }
                return None;
            }
            self.limit_settle_since = None;
            None
        } else if cap < 100 && status != "Full" {
            self.limit_settle_since = None;
            Some(format!("full-bypass cap={cap}% status={status}"))
        } else {
            self.limit_settle_since = None;
            None
        }
    }

    pub fn power_key_mark_fresh(&self, now: f64) -> bool {
        self.power_key_wake_at
            .map(|t| now - t < POWER_KEY_GRACE_S)
            .unwrap_or(false)
    }

    pub fn in_wake_grace(&self, now: f64) -> bool {
        self.wake_grace_until.map(|t| now < t).unwrap_or(false)
    }

    pub fn woke_by_power_key(
        &mut self,
        now: f64,
        asleep: f64,
        dpms_off: bool,
        wake_irq_matches: bool,
    ) -> bool {
        if self.sleeping || self.display_off || dpms_off {
            return true;
        }
        if let Some(r) = self.resumed_at {
            if now - r < (WAKE_GRACE_MS as f64 / 1000.0) {
                return true;
            }
        }
        if let Some(d) = self.display_on_at {
            if now - d < (WAKE_GRACE_MS as f64 / 1000.0) {
                return true;
            }
        }
        if asleep - self.last_asleep >= 0.05 {
            self.last_asleep = asleep;
            if wake_irq_matches {
                return true;
            }
        }
        false
    }

    pub fn want_poll(&mut self, root: &SysRoot, now: f64, has_guard_inhibit: bool) -> bool {
        let online = root.read_i64(USB_ONLINE_NODE) == Some(1);
        let pps_poll =
            charge_hold_node(root).is_some() && (online || self.engaged || self.in_wake_grace(now));
        let guard_poll = has_guard_inhibit || self.guard_reason(root, now).is_some();
        pps_poll || guard_poll
    }

    pub fn can_attempt_inhibit(&self, now: f64) -> bool {
        self.inhibit_backoff_until
            .map(|t| now >= t)
            .unwrap_or(true)
    }

    pub fn note_inhibit_in_progress(&mut self, now: f64) {
        self.inhibit_backoff_until = Some(now + INHIBIT_BACKOFF_S);
    }

    pub fn reset_inhibit_backoff(&mut self) {
        self.inhibit_backoff_until = None;
        self.inhibit_err_logged = false;
        self.guard_err_logged = false;
    }

    pub fn restore_state_files(&mut self, root: &SysRoot) {
        if let Some(node) = charge_hold_node(root) {
            let _ = root.write_line(&node, "0");
        }
        if let Some(prev) = self.saved_fast_charge.take() {
            if !prev.is_empty() {
                if let Some(node) = fast_charge_node(root) {
                    let _ = root.write_line(&node, &prev);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(name: &str) -> SysRoot {
        let dir = std::env::temp_dir().join(format!("gts9d-sess-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-battery")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-usb")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/drivers/sm5714-battery/2-0049")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/drivers/sm5440-direct/0-0063")).unwrap();
        let root = SysRoot::new(dir);
        root.write_str(USB_ONLINE_NODE, "1\n").unwrap();
        root.write_str(
            "/sys/bus/i2c/drivers/sm5714-battery/2-0049/charge_bypass",
            "0\n",
        )
        .unwrap();
        root.write_str(
            "/sys/bus/i2c/drivers/sm5440-direct/0-0063/charge_hold",
            "0\n",
        )
        .unwrap();
        root.write_str(BAT_STATUS_NODE, "Charging\n").unwrap();
        root
    }

    #[test]
    fn charge_mode_guard_reason_and_settling() {
        let root = temp_root("guard");
        let mut st = SessionState::default();
        for thr in [50, 80, 90] {
            root.write_str(END_THR_NODE, &format!("{thr}\n")).unwrap();
            root.write_str(BAT_CAP_NODE, &format!("{}\n", thr - 1)).unwrap();
            let r = st.guard_reason(&root, 10.0).unwrap();
            assert!(r.contains(&format!("< {thr}%")));

            root.write_str(BAT_CAP_NODE, &format!("{thr}\n")).unwrap();
            root.write_str(BAT_STATUS_NODE, "Charging\n").unwrap();
            let s1 = st.guard_reason(&root, 20.0).unwrap();
            assert!(s1.contains("settling"));
            assert!(st.guard_reason(&root, 36.0).is_none());

            root.write_str(BAT_STATUS_NODE, "Not charging\n").unwrap();
            assert!(st.guard_reason(&root, 40.0).is_none());
            assert!(st.limit_settle_since.is_none());
        }

        // 100 (off) mode -> full-bypass at 90% Charging, pps_threshold stays 90
        root.write_str(END_THR_NODE, "100\n").unwrap();
        root.write_str(BAT_CAP_NODE, "90\n").unwrap();
        root.write_str(BAT_STATUS_NODE, "Charging\n").unwrap();
        assert_eq!(st.pps_threshold(&root), 90);
        assert!(st.guard_reason(&root, 50.0).unwrap().contains("full-bypass"));
        let _ = fs::remove_dir_all(root.root());
    }

    #[test]
    fn power_key_wake_discard() {
        let mut st = SessionState::default();
        st.display_off = true;
        assert!(st.woke_by_power_key(10.0, 0.0, false, false));

        st.display_off = false;
        st.resumed_at = Some(9.5);
        assert!(st.woke_by_power_key(10.0, 0.0, false, false));

        st.resumed_at = Some(5.0);
        st.last_asleep = 1.0;
        assert!(st.woke_by_power_key(10.0, 1.2, false, true));
        assert!(!st.woke_by_power_key(10.0, 1.2, false, false));
    }
}
