use crate::sys::fs::{woke_by_irq, SysRoot};
use crate::system::charge_guard::{BAT_CAP_NODE, BAT_STATUS_NODE, USB_ONLINE_NODE};
use crate::system::controls::{CHARGE_BYPASS_NODE, END_THR_NODE, FAST_CHARGE_NODE};

pub const CHARGE_HOLD_NODE: &str = "/sys/bus/i2c/devices/4-0063/charge_hold";
pub const CHARGE_LIMIT_NODE: &str = "/sys/bus/i2c/devices/6-0049/charge_limit";

fn read_end_threshold(root: &SysRoot) -> i64 {
    if let Some(thr) = root.read_i64(END_THR_NODE) {
        return thr.clamp(50, 100);
    }
    if root.read_i64(CHARGE_LIMIT_NODE) == Some(1) {
        90
    } else {
        100
    }
}

/// Returns `0` to allow suspend, `1` to abort suspend before freezing user.slice.
pub fn run_suspend_charge_guard(root: &SysRoot) -> i32 {
    let online = root.read_i64(USB_ONLINE_NODE).unwrap_or(0);
    let bypass = root.read_i64(CHARGE_BYPASS_NODE).unwrap_or(0);
    if online != 1 || bypass == 1 {
        return 0;
    }

    let Some(cap) = root.read_i64(BAT_CAP_NODE) else {
        return 0;
    };
    let status = root.read_trimmed(BAT_STATUS_NODE).unwrap_or_default();
    let end_thr = read_end_threshold(root);
    let pps_thr = end_thr.min(90);
    let hold = root.read_i64(CHARGE_HOLD_NODE).unwrap_or(0);

    if hold == 1 && cap < pps_thr {
        return 1;
    }
    if end_thr < 100 && cap < end_thr {
        return 1;
    }
    if end_thr >= 100 && cap < 100 && status != "Full" {
        return 1;
    }
    0
}

/// Synchronous post-resume re-arm for `system-sleep` hook.
pub fn run_charge_resume(root: &SysRoot, phase: &str) -> i32 {
    if phase != "post" {
        return 0;
    }
    if root.read_i64(CHARGE_BYPASS_NODE) == Some(1) {
        return 0;
    }
    let online = root.read_i64(USB_ONLINE_NODE).unwrap_or(0);
    let woke_pd = woke_by_irq(root, "7-0033");
    if online != 1 && !woke_pd {
        return 0;
    }
    let cap_str = root.read_trimmed(BAT_CAP_NODE).unwrap_or_default();
    if !cap_str.is_empty() {
        let Ok(cap) = cap_str.parse::<i64>() else {
            return 0;
        };
        let pps_thr = read_end_threshold(root).min(90);
        if cap >= pps_thr {
            return 0;
        }
    }
    if root.exists(FAST_CHARGE_NODE) {
        let _ = root.write_line(FAST_CHARGE_NODE, "1");
    }
    if root.exists(CHARGE_HOLD_NODE) {
        let _ = root.write_line(CHARGE_HOLD_NODE, "1");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(name: &str) -> SysRoot {
        let dir = std::env::temp_dir().join(format!("gts9d-sg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-battery")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-usb")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/devices/6-0049")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/devices/4-0063")).unwrap();
        let root = SysRoot::new(dir);
        root.write_str(USB_ONLINE_NODE, "1\n").unwrap();
        root.write_str(CHARGE_BYPASS_NODE, "0\n").unwrap();
        root.write_str(CHARGE_HOLD_NODE, "0\n").unwrap();
        root.write_str(BAT_STATUS_NODE, "Charging\n").unwrap();
        root
    }

    #[test]
    fn suspend_guard_boundaries() {
        let root = temp_root("bounds");
        root.write_str(USB_ONLINE_NODE, "0\n").unwrap();
        root.write_str(BAT_CAP_NODE, "40\n").unwrap();
        assert_eq!(run_suspend_charge_guard(&root), 0);

        root.write_str(USB_ONLINE_NODE, "1\n").unwrap();
        root.write_str(CHARGE_BYPASS_NODE, "1\n").unwrap();
        assert_eq!(run_suspend_charge_guard(&root), 0);

        root.write_str(CHARGE_BYPASS_NODE, "0\n").unwrap();
        for thr in [50, 80, 90] {
            root.write_str(END_THR_NODE, &format!("{thr}\n")).unwrap();
            root.write_str(BAT_CAP_NODE, &format!("{}\n", thr - 1)).unwrap();
            assert_eq!(run_suspend_charge_guard(&root), 1);
            root.write_str(BAT_CAP_NODE, &format!("{thr}\n")).unwrap();
            assert_eq!(run_suspend_charge_guard(&root), 0);
        }

        root.write_str(END_THR_NODE, "100\n").unwrap();
        root.write_str(BAT_CAP_NODE, "99\n").unwrap();
        assert_eq!(run_suspend_charge_guard(&root), 1);
        root.write_str(BAT_CAP_NODE, "100\n").unwrap();
        root.write_str(BAT_STATUS_NODE, "Full\n").unwrap();
        assert_eq!(run_suspend_charge_guard(&root), 0);

        root.write_str(END_THR_NODE, "50\n").unwrap();
        root.write_str(CHARGE_HOLD_NODE, "1\n").unwrap();
        root.write_str(BAT_CAP_NODE, "49\n").unwrap();
        assert_eq!(run_suspend_charge_guard(&root), 1);
        root.write_str(BAT_CAP_NODE, "50\n").unwrap();
        assert_eq!(run_suspend_charge_guard(&root), 0);
        let _ = fs::remove_dir_all(root.root());
    }
}
