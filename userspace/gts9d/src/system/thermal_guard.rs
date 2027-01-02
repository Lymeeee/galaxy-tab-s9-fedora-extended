use crate::sys::fs::SysRoot;
use crate::system::charge_guard::{evaluate_charge_guard, BOOT_ID_NODE, USB_ONLINE_NODE};
use crate::system::controls::{
    charge_bypass_node, fast_charge_node, CHARGE_BYPASS_LATCH, STATE_DIR, THERMAL_BYPASS_LATCH,
};
use crate::system::power::{apply_cpu_thermal_cap, get_saved_profile, PowerProfile};
use std::fs;

/// Skin-temperature thermal guard reading board NTC thermistors (`ap_therm`
/// and `blkt_thm`) from the PMK8550 `board_sensors` hwmon device.
///
/// Caps CPU cluster `scaling_max_freq` and disables boost progressively when
/// chassis skin temperature rises, with 3 C hysteresis per tier, and restores
/// the active power profile's CPU caps cleanly once cooled.
const TIER1_ENTER_AP_C: f64 = 43.0;
const TIER1_EXIT_AP_C: f64 = 40.0;
const TIER2_ENTER_AP_C: f64 = 46.0;
const TIER2_EXIT_AP_C: f64 = 43.0;
const TIER3_ENTER_AP_C: f64 = 49.0;
const TIER3_EXIT_AP_C: f64 = 46.0;

// Back-cover thermistor (`blkt_thm`) typically runs ~1 C cooler than `ap_therm`.
const BLKT_OFFSET_C: f64 = 1.0;

/// Switch SoC CPU and GPU thermal zones that have attached frequency cooling
/// devices from `step_wise` to the kernel's PID-based `power_allocator` (IPA)
/// governor for smoother sustained thermal throttling.
pub fn apply_thermal_ipa_policy(root: &SysRoot) {
    let tz_dir = root.path("/sys/class/thermal");
    let Ok(entries) = fs::read_dir(tz_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.starts_with("thermal_zone") {
            continue;
        }
        let base = format!("/sys/class/thermal/{fname}");
        if !root.exists(&format!("{base}/cdev0")) {
            continue;
        }
        let Some(tz_type) = root.read_trimmed(&format!("{base}/type")) else {
            continue;
        };
        let sustainable_mw = if tz_type.starts_with("cpu") && !tz_type.starts_with("cpuss") {
            4500
        } else if tz_type.starts_with("gpuss") {
            3500
        } else {
            continue;
        };
        let Some(avail) = root.read_trimmed(&format!("{base}/available_policies")) else {
            continue;
        };
        if !avail.split_whitespace().any(|p| p == "power_allocator") {
            continue;
        }
        let sp_node = format!("{base}/sustainable_power");
        if root.exists(&sp_node) && root.read_i64(&sp_node).unwrap_or(0) <= 0 {
            let _ = root.write_line(&sp_node, &sustainable_mw.to_string());
        }
        let pol_node = format!("{base}/policy");
        if root.read_trimmed(&pol_node).as_deref() != Some("power_allocator") {
            let _ = root.write_line(&pol_node, "power_allocator");
        }
    }
}

#[derive(Default, Debug)]
pub struct ThermalGuardState {
    tier: u8,
    ap_input_path: Option<String>,
    blkt_input_path: Option<String>,
    sensors_probed: bool,
    last_applied: Option<(PowerProfile, u8)>,
    last_online: Option<bool>,
    charge_throttled: bool,
    thermal_bypass_active: bool,
}

impl ThermalGuardState {
    pub fn tier(&self) -> u8 {
        self.tier
    }

    pub fn evaluate(&mut self, ap_c: Option<f64>, blkt_c: Option<f64>) -> u8 {
        let eff_c = match (ap_c, blkt_c) {
            (Some(a), Some(b)) => a.max(b + BLKT_OFFSET_C),
            (Some(a), None) => a,
            (None, Some(b)) => b + BLKT_OFFSET_C,
            (None, None) => return self.tier,
        };

        // Escalate immediately if crossing higher thresholds.
        if eff_c >= TIER3_ENTER_AP_C {
            self.tier = 3;
        } else if eff_c >= TIER2_ENTER_AP_C && self.tier < 2 {
            self.tier = 2;
        } else if eff_c >= TIER1_ENTER_AP_C && self.tier < 1 {
            self.tier = 1;
        }

        // Step down only with 3 C hysteresis.
        match self.tier {
            3 if eff_c <= TIER3_EXIT_AP_C => {
                self.tier = if eff_c <= TIER1_EXIT_AP_C {
                    0
                } else if eff_c <= TIER2_EXIT_AP_C {
                    1
                } else {
                    2
                };
            }
            2 if eff_c <= TIER2_EXIT_AP_C => {
                self.tier = if eff_c <= TIER1_EXIT_AP_C { 0 } else { 1 };
            }
            1 if eff_c <= TIER1_EXIT_AP_C => {
                self.tier = 0;
            }
            _ => {}
        }

        self.tier
    }

    fn discover_sensors(&mut self, root: &SysRoot) {
        if self.sensors_probed {
            return;
        }
        self.sensors_probed = true;
        let hwmon_dir = root.path("/sys/class/hwmon");
        let Ok(entries) = fs::read_dir(hwmon_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            let base = format!("/sys/class/hwmon/{fname}");
            if root.read_trimmed(&format!("{base}/name")).as_deref() != Some("board_sensors") {
                continue;
            }
            if let Ok(files) = fs::read_dir(entry.path()) {
                for f in files.flatten() {
                    let n = f.file_name().to_string_lossy().to_string();
                    if let Some(stem) = n.strip_suffix("_label") {
                        let label = root.read_trimmed(&format!("{base}/{n}"));
                        match label.as_deref() {
                            Some("ap_therm") => {
                                self.ap_input_path = Some(format!("{base}/{stem}_input"));
                            }
                            Some("blkt_thm") => {
                                self.blkt_input_path = Some(format!("{base}/{stem}_input"));
                            }
                            _ => {}
                        }
                    }
                }
            }
            break;
        }
    }

    /// Coordinate charging heat with skin temperature while plugged in:
    /// - Tier 1 (43 C): drop 45 W PPS fast-charge to cool standard charging first
    /// - Tier 2+ (46 C+): engage `charge_bypass` so adapter powers the system
    ///   directly without heating the battery
    /// - Tier 0 or unplug: cleanly restore fast-charge and hand bypass back to
    ///   `charge_guard`.
    fn apply_charge_coordination(&mut self, root: &SysRoot, tier: u8, online: bool) {
        if online && tier >= 2 {
            if let Some(node) = fast_charge_node(root) {
                if root.read_i64(&node) != Some(0) {
                    let _ = root.write_line(&node, "0");
                }
            }
            if let Some(node) = charge_bypass_node(root) {
                if root.read_i64(&node) != Some(1) {
                    let _ = root.write_line(&node, "1");
                }
            }
            let boot_id = root.read_trimmed(BOOT_ID_NODE).unwrap_or_default();
            let _ = root.ensure_dir(STATE_DIR, 0o775, Some("video"));
            let _ = root.atomic_write(
                THERMAL_BYPASS_LATCH,
                &format!("{boot_id}\n"),
                0o664,
                Some("video"),
            );
            self.charge_throttled = true;
            self.thermal_bypass_active = true;
        } else if online && tier == 1 {
            if let Some(node) = fast_charge_node(root) {
                if root.read_i64(&node) != Some(0) {
                    let _ = root.write_line(&node, "0");
                }
            }
            self.charge_throttled = true;
            if self.thermal_bypass_active || root.exists(THERMAL_BYPASS_LATCH) {
                let _ = root.remove_file(THERMAL_BYPASS_LATCH);
                self.thermal_bypass_active = false;
                if !root.exists(CHARGE_BYPASS_LATCH) {
                    if let Some(node) = charge_bypass_node(root) {
                        let _ = root.write_line(&node, "0");
                    }
                }
                evaluate_charge_guard(root);
            }
        } else {
            let mut released_bypass = false;
            if self.thermal_bypass_active || root.exists(THERMAL_BYPASS_LATCH) {
                let _ = root.remove_file(THERMAL_BYPASS_LATCH);
                self.thermal_bypass_active = false;
                released_bypass = true;
                if !root.exists(CHARGE_BYPASS_LATCH) {
                    if let Some(node) = charge_bypass_node(root) {
                        let _ = root.write_line(&node, "0");
                    }
                }
            }
            if self.charge_throttled {
                if let Some(node) = fast_charge_node(root) {
                    let _ = root.write_line(&node, "1");
                }
                self.charge_throttled = false;
            }
            if released_bypass {
                evaluate_charge_guard(root);
            }
        }
    }

    pub fn apply(&mut self, root: &SysRoot, force_reapply: bool) -> u8 {
        self.discover_sensors(root);
        let ap_c = self
            .ap_input_path
            .as_deref()
            .and_then(|p| root.read_i64(p))
            .map(|mc| mc as f64 / 1000.0);
        let blkt_c = self
            .blkt_input_path
            .as_deref()
            .and_then(|p| root.read_i64(p))
            .map(|mc| mc as f64 / 1000.0);

        let prev_tier = self.tier;
        let tier = self.evaluate(ap_c, blkt_c);
        let profile =
            PowerProfile::parse(&get_saved_profile(root)).unwrap_or(PowerProfile::Balanced);
        let online = root.read_i64(USB_ONLINE_NODE) == Some(1);

        // Only write cpufreq/gpu sysfs when throttling is active or recovering back to tier 0.
        let need_write = match self.last_applied {
            None => tier > 0,
            Some((last_prof, last_tier)) => {
                tier != last_tier || (tier > 0 && (force_reapply || profile != last_prof))
            }
        };

        if need_write {
            if tier != prev_tier {
                eprintln!(
                    "gts9d: skin thermal tier {} -> {} (ap={:.1}C blkt={:.1}C online={} profile={})",
                    prev_tier,
                    tier,
                    ap_c.unwrap_or(-1.0),
                    blkt_c.unwrap_or(-1.0),
                    online,
                    profile.as_str()
                );
            }
            apply_cpu_thermal_cap(root, profile, tier);
            self.last_applied = Some((profile, tier));
        }

        let need_charge_sync = tier != prev_tier
            || self.last_online != Some(online)
            || force_reapply
            || (tier == 0 && (self.charge_throttled || self.thermal_bypass_active));
        if need_charge_sync {
            self.apply_charge_coordination(root, tier, online);
            self.last_online = Some(online);
        }

        tier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skin_thermal_hysteresis_tiers() {
        let mut g = ThermalGuardState::default();
        assert_eq!(g.evaluate(Some(35.0), Some(33.0)), 0);
        assert_eq!(g.evaluate(Some(42.9), Some(40.0)), 0);
        // Enter tier 1 at 43C
        assert_eq!(g.evaluate(Some(43.0), Some(40.0)), 1);
        // Hysteresis holds tier 1 above 40C
        assert_eq!(g.evaluate(Some(41.5), Some(39.0)), 1);
        // Back-cover sensor at 42C (+1C offset = 43C) also holds tier 1
        assert_eq!(g.evaluate(Some(39.0), Some(42.0)), 1);
        // Recover to tier 0 at <= 40C
        assert_eq!(g.evaluate(Some(40.0), Some(38.0)), 0);
        // Escalate to tier 2 at 46C and tier 3 at 49C
        assert_eq!(g.evaluate(Some(46.0), Some(42.0)), 2);
        assert_eq!(g.evaluate(Some(44.0), Some(41.0)), 2);
        assert_eq!(g.evaluate(Some(49.2), Some(45.0)), 3);
        assert_eq!(g.evaluate(Some(47.0), Some(44.0)), 3);
        // Step down cleanly
        assert_eq!(g.evaluate(Some(46.0), Some(44.0)), 2);
        assert_eq!(g.evaluate(Some(43.0), Some(40.0)), 1);
        assert_eq!(g.evaluate(Some(39.5), Some(37.0)), 0);
    }

    #[test]
    fn skin_thermal_charge_coordination_and_unplug() {
        let dir = std::env::temp_dir().join(format!("gts9d-tg-chg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proc/sys/kernel/random")).unwrap();
        fs::create_dir_all(dir.join("sys/class/hwmon/hwmon0")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-battery")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-usb")).unwrap();
        fs::create_dir_all(dir.join("sys/bus/i2c/drivers/sm5714-battery/2-0049")).unwrap();
        fs::create_dir_all(dir.join("var/lib/gts9wifi")).unwrap();

        let root = SysRoot::new(dir);
        let fast = "/sys/bus/i2c/drivers/sm5714-battery/2-0049/fast_charge";
        let bypass = "/sys/bus/i2c/drivers/sm5714-battery/2-0049/charge_bypass";
        let ap_temp = "/sys/class/hwmon/hwmon0/temp1_input";

        root.write_str(BOOT_ID_NODE, "boot-t1\n").unwrap();
        root.write_str("/sys/class/hwmon/hwmon0/name", "board_sensors\n").unwrap();
        root.write_str("/sys/class/hwmon/hwmon0/temp1_label", "ap_therm\n").unwrap();
        root.write_str(ap_temp, "38000\n").unwrap();
        root.write_str(USB_ONLINE_NODE, "1\n").unwrap();
        root.write_str("/sys/class/power_supply/sm5714-battery/capacity", "60\n").unwrap();
        root.write_str("/sys/class/power_supply/sm5714-battery/status", "Charging\n").unwrap();
        root.write_str("/sys/class/power_supply/sm5714-battery/charge_control_end_threshold", "100\n").unwrap();
        root.write_str(fast, "1\n").unwrap();
        root.write_str(bypass, "0\n").unwrap();

        let mut g = ThermalGuardState::default();
        assert_eq!(g.apply(&root, false), 0);
        assert_eq!(root.read_trimmed(fast).as_deref(), Some("1"));
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("0"));

        // Tier 1: drop fast_charge first without engaging bypass.
        root.write_str(ap_temp, "43500\n").unwrap();
        assert_eq!(g.apply(&root, false), 1);
        assert_eq!(root.read_trimmed(fast).as_deref(), Some("0"));
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("0"));
        assert!(!root.exists(THERMAL_BYPASS_LATCH));

        // Tier 2: engage thermal charge_bypass + latch, charge_guard must respect it.
        root.write_str(ap_temp, "46500\n").unwrap();
        assert_eq!(g.apply(&root, false), 2);
        assert_eq!(root.read_trimmed(fast).as_deref(), Some("0"));
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("1"));
        assert!(root.exists(THERMAL_BYPASS_LATCH));
        evaluate_charge_guard(&root);
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("1"));

        // Step down to Tier 1: release bypass, keep fast_charge off.
        root.write_str(ap_temp, "42500\n").unwrap();
        assert_eq!(g.apply(&root, false), 1);
        assert_eq!(root.read_trimmed(fast).as_deref(), Some("0"));
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("0"));
        assert!(!root.exists(THERMAL_BYPASS_LATCH));

        // Re-enter Tier 2 then unplug: bypass & fast_charge cleanly restore.
        root.write_str(ap_temp, "46500\n").unwrap();
        assert_eq!(g.apply(&root, false), 2);
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("1"));
        root.write_str(USB_ONLINE_NODE, "0\n").unwrap();
        assert_eq!(g.apply(&root, false), 2);
        assert_eq!(root.read_trimmed(bypass).as_deref(), Some("0"));
        assert_eq!(root.read_trimmed(fast).as_deref(), Some("1"));
        assert!(!root.exists(THERMAL_BYPASS_LATCH));

        let _ = fs::remove_dir_all(root.root());
    }

    #[test]
    fn thermal_ipa_policy_sets_cpu_and_gpu_zones_only() {
        let dir = std::env::temp_dir().join(format!("gts9d-tg-ipa-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (tz, ty, has_cdev) in [
            ("thermal_zone0", "cpu0-thermal", true),
            ("thermal_zone1", "gpuss-0-thermal", true),
            ("thermal_zone2", "cpuss0-thermal", false),
            ("thermal_zone3", "modem0-thermal", true),
        ] {
            let p = dir.join("sys/class/thermal").join(tz);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("type"), format!("{ty}\n")).unwrap();
            fs::write(p.join("available_policies"), "power_allocator step_wise\n").unwrap();
            fs::write(p.join("policy"), "step_wise\n").unwrap();
            fs::write(p.join("sustainable_power"), "0\n").unwrap();
            if has_cdev {
                fs::create_dir_all(p.join("cdev0")).unwrap();
            }
        }
        let root = SysRoot::new(dir);
        apply_thermal_ipa_policy(&root);

        assert_eq!(
            root.read_trimmed("/sys/class/thermal/thermal_zone0/policy").as_deref(),
            Some("power_allocator")
        );
        assert_eq!(
            root.read_trimmed("/sys/class/thermal/thermal_zone0/sustainable_power").as_deref(),
            Some("4500")
        );
        assert_eq!(
            root.read_trimmed("/sys/class/thermal/thermal_zone1/policy").as_deref(),
            Some("power_allocator")
        );
        assert_eq!(
            root.read_trimmed("/sys/class/thermal/thermal_zone1/sustainable_power").as_deref(),
            Some("3500")
        );
        assert_eq!(
            root.read_trimmed("/sys/class/thermal/thermal_zone2/policy").as_deref(),
            Some("step_wise")
        );
        assert_eq!(
            root.read_trimmed("/sys/class/thermal/thermal_zone3/policy").as_deref(),
            Some("step_wise")
        );

        let _ = fs::remove_dir_all(root.root());
    }
}
