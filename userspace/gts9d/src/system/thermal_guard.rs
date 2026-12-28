use crate::sys::fs::SysRoot;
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

#[derive(Default, Debug)]
pub struct ThermalGuardState {
    tier: u8,
    ap_input_path: Option<String>,
    blkt_input_path: Option<String>,
    sensors_probed: bool,
    last_applied: Option<(PowerProfile, u8)>,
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

        // Only write cpufreq sysfs when throttling is active or recovering back to tier 0.
        let need_write = match self.last_applied {
            None => tier > 0,
            Some((last_prof, last_tier)) => {
                tier != last_tier || (tier > 0 && (force_reapply || profile != last_prof))
            }
        };

        if need_write {
            if tier != prev_tier {
                eprintln!(
                    "gts9d: skin thermal tier {} -> {} (ap={:.1}C blkt={:.1}C profile={})",
                    prev_tier,
                    tier,
                    ap_c.unwrap_or(-1.0),
                    blkt_c.unwrap_or(-1.0),
                    profile.as_str()
                );
            }
            apply_cpu_thermal_cap(root, profile, tier);
            self.last_applied = Some((profile, tier));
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
}
