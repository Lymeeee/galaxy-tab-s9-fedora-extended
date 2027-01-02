use crate::sys::fs::SysRoot;
use crate::system::speaker_lock::{
    apply_hardware_state, is_speaker_disabled, parse_bool_flag, set_speaker_disabled,
    write_speaker_disabled_state,
};
use crate::system::wifi_regdom::{
    apply_regdom_if_needed, get_saved_regdom, normalize_regdom, set_regdom,
};
use std::io;
use std::thread;
use std::time::Duration;

pub const STATE_DIR: &str = "/var/lib/gts9wifi";
pub const CHARGE_LIMIT_FILE: &str = "/var/lib/gts9wifi/charge-limit";
pub const CHARGE_BYPASS_LATCH: &str = "/var/lib/gts9wifi/charge-full-bypass.latched";
pub const THERMAL_BYPASS_LATCH: &str = "/var/lib/gts9wifi/thermal-bypass.latched";
pub const END_THR_NODE: &str = "/sys/class/power_supply/sm5714-battery/charge_control_end_threshold";
pub const START_THR_NODE: &str =
    "/sys/class/power_supply/sm5714-battery/charge_control_start_threshold";

pub fn sm5714_attr(root: &SysRoot, attr: &str) -> Option<String> {
    root.find_i2c_attr("sm5714-battery", "-0049", Some("sm5714"), attr)
}

pub fn fast_charge_node(root: &SysRoot) -> Option<String> {
    sm5714_attr(root, "fast_charge")
}

pub fn charge_bypass_node(root: &SysRoot) -> Option<String> {
    sm5714_attr(root, "charge_bypass")
}

pub fn fast_poll_node(root: &SysRoot) -> Option<String> {
    sm5714_attr(root, "fast_poll")
}
pub const SPEN_SUPPRESSION_FILE: &str = "/var/lib/gts9wifi/spen-touch-suppression";
pub const SPEN_TIMEOUT_FILE: &str = "/var/lib/gts9wifi/spen-proximity-timeout-ms";
pub const SPEN_PARALLAX_FILE: &str = "/var/lib/gts9wifi/spen-tilt-parallax";
pub const SPEN_SUPPRESSION_NODE: &str = "/sys/module/wacom_wez01/parameters/touch_suppression";
pub const SPEN_TIMEOUT_NODE: &str = "/sys/module/wacom_wez01/parameters/proximity_timeout_ms";
pub const SPEN_PARALLAX_X_NODE: &str = "/sys/module/wacom_wez01/parameters/tilt_parallax_x";
pub const SPEN_PARALLAX_Y_NODE: &str = "/sys/module/wacom_wez01/parameters/tilt_parallax_y";
pub const PANEL_ACL_FILE: &str = "/var/lib/gts9wifi/panel-acl-mode";
pub const PANEL_ACL_NODE: &str = "/sys/class/backlight/ae94000.dsi.0/acl_mode";

pub const CONTROL_GROUP: &str = "电源";
pub const CONTROL_LABEL: &str = "电池保护";
pub const CONTROL_DESC: &str =
    "限制最高充电电量以减缓电池老化（关闭时充满自动开启旁路供电，开启保护则达到阈值即停止充电并切入旁路供电；释放PPS协议守护进程以允许休眠）";

/// Normalize a charge-limit string into `(canonical_name, end_pct, start_pct)`.
pub fn normalize_charge_limit(raw: &str) -> Option<(&'static str, i64, i64)> {
    match raw.trim() {
        "off" | "0" | "100" => Some(("off", 100, 85)),
        "90" | "1" => Some(("90", 90, 85)),
        "80" => Some(("80", 80, 75)),
        "50" | "60" => Some(("50", 50, 45)),
        _ => None,
    }
}

pub fn live_charge_limit(root: &SysRoot) -> String {
    if let Some(end) = root.read_i64(END_THR_NODE) {
        return if end >= 100 {
            "off"
        } else if end <= 65 {
            "50"
        } else if end <= 85 {
            "80"
        } else {
            "90"
        }
        .to_string();
    }
    if let Some(saved) = root.read_trimmed(CHARGE_LIMIT_FILE) {
        if let Some((canon, _, _)) = normalize_charge_limit(&saved) {
            return canon.to_string();
        }
    }
    "off".to_string()
}

pub fn list_controls(root: &SysRoot) -> Vec<(String, String, String, String, String)> {
    vec![(
        "charge-limit".to_string(),
        CONTROL_GROUP.to_string(),
        CONTROL_LABEL.to_string(),
        CONTROL_DESC.to_string(),
        live_charge_limit(root),
    )]
}

pub fn write_charge_limit_nodes(root: &SysRoot, raw: &str) -> io::Result<&'static str> {
    let (canon, end_pct, start_pct) = normalize_charge_limit(raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid charge-limit value"))?;

    // Always write end threshold BEFORE start threshold so the kernel does not clamp start.
    root.write_line(END_THR_NODE, &end_pct.to_string())?;
    root.write_line(START_THR_NODE, &start_pct.to_string())?;

    if canon != "off" {
        if !root.exists(THERMAL_BYPASS_LATCH) {
            if let Some(node) = charge_bypass_node(root) {
                let _ = root.write_line(&node, "0");
            }
        }
        let _ = root.remove_file(CHARGE_BYPASS_LATCH);
    }

    let _ = root.ensure_dir(STATE_DIR, 0o775, Some("video"));
    root.atomic_write(CHARGE_LIMIT_FILE, &format!("{canon}\n"), 0o664, Some("video"))?;
    Ok(canon)
}

pub fn apply_saved_controls(root: &SysRoot) -> io::Result<()> {
    let _ = root.ensure_dir(STATE_DIR, 0o775, Some("video"));
    for _ in 0..20 {
        if root.exists(END_THR_NODE) && root.exists(START_THR_NODE) {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    if let Some(node) = fast_charge_node(root) {
        let _ = root.write_line(&node, "1");
    }
    let saved = root
        .read_trimmed(CHARGE_LIMIT_FILE)
        .unwrap_or_else(|| "off".to_string());
    let (canon, _, _) = normalize_charge_limit(&saved).unwrap_or(("off", 100, 85));
    write_charge_limit_nodes(root, canon)?;

    // Restore persisted S Pen palm-rejection parameters (wacom_wez01 is built-in).
    if let Some(sup) = root.read_trimmed(SPEN_SUPPRESSION_FILE) {
        if root.exists(SPEN_SUPPRESSION_NODE) {
            let val = match sup.as_str() {
                "0" | "N" | "n" | "false" => Some("0"),
                "1" | "Y" | "y" | "true" => Some("1"),
                _ => None,
            };
            if let Some(v) = val {
                let _ = root.write_line(SPEN_SUPPRESSION_NODE, v);
            }
        }
    }
    if let Some(ms) = root.read_i64(SPEN_TIMEOUT_FILE) {
        if root.exists(SPEN_TIMEOUT_NODE) {
            let clamped = ms.clamp(20, 2000);
            let _ = root.write_line(SPEN_TIMEOUT_NODE, &clamped.to_string());
        }
    }
    if let Some(px) = root.read_i64(SPEN_PARALLAX_FILE) {
        let clamped = px.clamp(-250, 250).to_string();
        if root.exists(SPEN_PARALLAX_X_NODE) {
            let _ = root.write_line(SPEN_PARALLAX_X_NODE, &clamped);
        }
        if root.exists(SPEN_PARALLAX_Y_NODE) {
            let _ = root.write_line(SPEN_PARALLAX_Y_NODE, &clamped);
        }
    }
    if let Some(acl) = root.read_i64(PANEL_ACL_FILE) {
        if root.exists(PANEL_ACL_NODE) {
            let clamped = acl.clamp(0, 3);
            let _ = root.write_line(PANEL_ACL_NODE, &clamped.to_string());
        }
    }

    // Best-effort restore of persisted Wi-Fi regulatory domain (gts9d also guards late phy0/resume).
    let _ = apply_regdom_if_needed(root, false);

    // Ensure PipeWire/WirePlumber drop-ins and hardware amp lockout stay in sync when disabled.
    if is_speaker_disabled(root) {
        let _ = write_speaker_disabled_state(root, true);
        apply_hardware_state(root, true);
    }
    Ok(())
}

pub fn run_cli(root: &SysRoot, args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        eprintln!("usage: gts9wifi-device-control <list|apply|get NAME|set NAME VALUE>");
        return 2;
    };
    match cmd {
        "list" => {
            for (name, group, label, desc, val) in list_controls(root) {
                println!("{name}\t{group}\t{label}\t{desc}\t{val}");
            }
            0
        }
        "apply" => match apply_saved_controls(root) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("apply failed: {e}");
                1
            }
        },
        "get" => {
            let Some(name) = args.get(1).map(|s| s.as_str()) else {
                eprintln!("missing control name");
                return 2;
            };
            if name == "charge-limit" {
                println!("{}", live_charge_limit(root));
                0
            } else if name == "wifi-regdom" {
                println!("{}", get_saved_regdom(root));
                0
            } else if name == "speaker-disabled" {
                println!("{}", if is_speaker_disabled(root) { "1" } else { "0" });
                0
            } else {
                eprintln!("unknown control: {name}");
                2
            }
        }
        "set" => {
            let (Some(name), Some(val)) = (args.get(1).map(|s| s.as_str()), args.get(2)) else {
                eprintln!("usage: gts9wifi-device-control set NAME VALUE");
                return 2;
            };
            if name == "wifi-regdom" {
                if normalize_regdom(val).is_none() {
                    eprintln!("invalid value for wifi-regdom: {val}");
                    return 2;
                }
                return match set_regdom(root, val) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("failed to set wifi-regdom: {e}");
                        1
                    }
                };
            }
            if name == "speaker-disabled" {
                let Some(disabled) = parse_bool_flag(val) else {
                    eprintln!("invalid value for speaker-disabled: {val}");
                    return 2;
                };
                return match set_speaker_disabled(root, disabled) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("failed to set speaker-disabled: {e}");
                        1
                    }
                };
            }
            if name != "charge-limit" {
                eprintln!("unknown control: {name}");
                return 2;
            }
            if normalize_charge_limit(val).is_none() {
                eprintln!("invalid value for charge-limit: {val}");
                return 2;
            }
            match write_charge_limit_nodes(root, val) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("failed to set charge-limit: {e}");
                    1
                }
            }
        }
        _ => {
            eprintln!("unknown command: {cmd}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(name: &str) -> SysRoot {
        let dir = std::env::temp_dir().join(format!("gts9d-ctl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-battery")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/drivers/sm5714-battery/2-0049")).unwrap();
        fs::create_dir_all(dir.join("var/lib/gts9wifi")).unwrap();
        let root = SysRoot::new(dir);
        root.write_str(END_THR_NODE, "100\n").unwrap();
        root.write_str(START_THR_NODE, "85\n").unwrap();
        root.write_str("/sys/bus/i2c/drivers/sm5714-battery/2-0049/fast_charge", "0\n")
            .unwrap();
        root.write_str(
            "/sys/bus/i2c/drivers/sm5714-battery/2-0049/charge_bypass",
            "0\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn device_control_list_and_legacy_migration() {
        let root = temp_root("migrate");
        let list = list_controls(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, "charge-limit");

        root.write_str(CHARGE_LIMIT_FILE, "1\n").unwrap();
        apply_saved_controls(&root).unwrap();
        assert_eq!(
            root.read_trimmed(&fast_charge_node(&root).unwrap()).as_deref(),
            Some("1")
        );
        assert_eq!(root.read_trimmed(END_THR_NODE).as_deref(), Some("90"));
        assert_eq!(root.read_trimmed(START_THR_NODE).as_deref(), Some("85"));
        assert_eq!(
            root.read_trimmed(&charge_bypass_node(&root).unwrap()).as_deref(),
            Some("0")
        );
        assert_eq!(root.read_trimmed(CHARGE_LIMIT_FILE).as_deref(), Some("90"));

        for (input, canon, end, start) in [
            ("1", "90", "90", "85"),
            ("80", "80", "80", "75"),
            ("60", "50", "50", "45"),
            ("50", "50", "50", "45"),
            ("0", "off", "100", "85"),
        ] {
            assert_eq!(write_charge_limit_nodes(&root, input).unwrap(), canon);
            assert_eq!(root.read_trimmed(END_THR_NODE).as_deref(), Some(end));
            assert_eq!(root.read_trimmed(START_THR_NODE).as_deref(), Some(start));
            assert_eq!(root.read_trimmed(CHARGE_LIMIT_FILE).as_deref(), Some(canon));
        }
        let _ = fs::remove_dir_all(root.root());
    }
}
