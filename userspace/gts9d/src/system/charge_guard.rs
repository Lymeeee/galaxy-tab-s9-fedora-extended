use crate::sys::fs::SysRoot;
use crate::system::controls::{
    charge_bypass_node, CHARGE_BYPASS_LATCH, END_THR_NODE, STATE_DIR, THERMAL_BYPASS_LATCH,
};
use std::fs;

pub const BOOT_ID_NODE: &str = "/proc/sys/kernel/random/boot_id";
pub const USB_ONLINE_NODE: &str = "/sys/class/power_supply/sm5714-usb/online";
pub const BAT_CAP_NODE: &str = "/sys/class/power_supply/sm5714-battery/capacity";
pub const BAT_STATUS_NODE: &str = "/sys/class/power_supply/sm5714-battery/status";

/// Keep the ST FTS1BA90A touchscreen's EMI charger-mode filter synchronized
/// with AC/USB charger attachment so high-wattage adapters do not cause touch
/// jitter or ghost contacts.
fn sync_touchscreen_charger_mode(root: &SysRoot, online: bool) {
    let want = if online { 1 } else { 0 };
    let drv_dir = root.path("/sys/bus/i2c/drivers/fts1ba90a");
    let Ok(entries) = fs::read_dir(drv_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let node = format!("/sys/bus/i2c/drivers/fts1ba90a/{name}/charger_mode");
        if root.exists(&node) && root.read_i64(&node) != Some(want) {
            let _ = root.write_line(&node, &want.to_string());
        }
    }
}

/// Event-driven equivalent of `gts9wifi-charge-guard`.
pub fn evaluate_charge_guard(root: &SysRoot) {
    let online = root.read_i64(USB_ONLINE_NODE).unwrap_or(0);
    sync_touchscreen_charger_mode(root, online == 1);

    let boot_id = root.read_trimmed(BOOT_ID_NODE).unwrap_or_default();

    // Clear stale latches from a previous boot.
    if let Some(latched_id) = root.read_trimmed(CHARGE_BYPASS_LATCH) {
        if !boot_id.is_empty() && latched_id != boot_id {
            let _ = root.remove_file(CHARGE_BYPASS_LATCH);
        }
    }
    if let Some(latched_id) = root.read_trimmed(THERMAL_BYPASS_LATCH) {
        if !boot_id.is_empty() && latched_id != boot_id {
            let _ = root.remove_file(THERMAL_BYPASS_LATCH);
        }
    }

    let end_thr = root.read_i64(END_THR_NODE).unwrap_or(100);
    let bypass_node = charge_bypass_node(root);
    let bypass = bypass_node
        .as_deref()
        .and_then(|n| root.read_i64(n))
        .unwrap_or(0);
    let has_latch = root.exists(CHARGE_BYPASS_LATCH);
    let thermal_bypass = root.exists(THERMAL_BYPASS_LATCH);

    if end_thr < 100 {
        if has_latch || (bypass == 1 && !(thermal_bypass && online == 1)) {
            if !(thermal_bypass && online == 1) {
                if let Some(ref node) = bypass_node {
                    let _ = root.write_line(node, "0");
                }
            }
            let _ = root.remove_file(CHARGE_BYPASS_LATCH);
        }
        if online != 1 && thermal_bypass {
            let _ = root.remove_file(THERMAL_BYPASS_LATCH);
        }
        return;
    }

    let cap = root.read_i64(BAT_CAP_NODE).unwrap_or(100);
    let status = root.read_trimmed(BAT_STATUS_NODE).unwrap_or_default();

    if online != 1 {
        if thermal_bypass {
            let _ = root.remove_file(THERMAL_BYPASS_LATCH);
            if !has_latch {
                if let Some(ref node) = bypass_node {
                    let _ = root.write_line(node, "0");
                }
            }
        }
        if has_latch && cap <= 95 {
            if let Some(ref node) = bypass_node {
                let _ = root.write_line(node, "0");
            }
            let _ = root.remove_file(CHARGE_BYPASS_LATCH);
        }
        return;
    }

    if cap >= 100 || (status == "Full" && cap >= 95) {
        if bypass != 1 {
            if let Some(ref node) = bypass_node {
                let _ = root.write_line(node, "1");
            }
        }
        let _ = root.ensure_dir(STATE_DIR, 0o775, Some("video"));
        let _ = root.atomic_write(CHARGE_BYPASS_LATCH, &format!("{boot_id}\n"), 0o664, Some("video"));
    } else if cap <= 95 && has_latch {
        if !thermal_bypass {
            if let Some(ref node) = bypass_node {
                let _ = root.write_line(node, "0");
            }
        }
        let _ = root.remove_file(CHARGE_BYPASS_LATCH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const TEST_BYPASS: &str = "/sys/bus/i2c/drivers/sm5714-battery/2-0049/charge_bypass";

    fn temp_root(name: &str) -> SysRoot {
        let dir = std::env::temp_dir().join(format!("gts9d-cg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proc/sys/kernel/random")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-battery")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-usb")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/drivers/sm5714-battery/2-0049")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/drivers/fts1ba90a/7-0049")).unwrap();
        fs::create_dir_all(dir.join("var/lib/gts9wifi")).unwrap();
        let root = SysRoot::new(dir);
        root.write_str(BOOT_ID_NODE, "boot-a\n").unwrap();
        root.write_str(END_THR_NODE, "100\n").unwrap();
        root.write_str(USB_ONLINE_NODE, "1\n").unwrap();
        root.write_str(TEST_BYPASS, "0\n").unwrap();
        root.write_str("/sys/bus/i2c/drivers/fts1ba90a/7-0049/charger_mode", "0\n")
            .unwrap();
        root
    }

    #[test]
    fn charge_guard_full_bypass_and_limit_clear() {
        let root = temp_root("main");
        root.write_str(BAT_CAP_NODE, "100\n").unwrap();
        root.write_str(BAT_STATUS_NODE, "Full\n").unwrap();
        evaluate_charge_guard(&root);
        assert_eq!(root.read_trimmed(TEST_BYPASS).as_deref(), Some("1"));
        assert_eq!(
            root.read_trimmed("/sys/bus/i2c/drivers/fts1ba90a/7-0049/charger_mode")
                .as_deref(),
            Some("1")
        );
        assert!(root.exists(CHARGE_BYPASS_LATCH));

        root.write_str(BAT_CAP_NODE, "95\n").unwrap();
        root.write_str(BAT_STATUS_NODE, "Charging\n").unwrap();
        evaluate_charge_guard(&root);
        assert_eq!(root.read_trimmed(TEST_BYPASS).as_deref(), Some("0"));
        assert!(!root.exists(CHARGE_BYPASS_LATCH));

        // Re-latch and verify switching to 80% forces clear.
        root.write_str(BAT_CAP_NODE, "100\n").unwrap();
        root.write_str(BAT_STATUS_NODE, "Full\n").unwrap();
        evaluate_charge_guard(&root);
        assert_eq!(root.read_trimmed(TEST_BYPASS).as_deref(), Some("1"));

        root.write_str(END_THR_NODE, "80\n").unwrap();
        evaluate_charge_guard(&root);
        assert_eq!(root.read_trimmed(TEST_BYPASS).as_deref(), Some("0"));
        assert!(!root.exists(CHARGE_BYPASS_LATCH));
        let _ = fs::remove_dir_all(root.root());
    }
}
