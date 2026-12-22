use crate::sys::fs::SysRoot;

pub const BAT_DIR: &str = "/sys/class/power_supply/sm5714-battery";
pub const HBM_MAX_NITS_NODE: &str = "/sys/class/backlight/ae94000.dsi.0/hbm_max_nits";
pub const HBM_NITS_NODE: &str = "/sys/class/backlight/ae94000.dsi.0/hbm_nits";
pub const BL_POWER_NODE: &str = "/sys/class/backlight/ae94000.dsi.0/bl_power";
pub const DPMS_NODE: &str = "/sys/class/drm/card0-DSI-1/dpms";

const MAX_HBM_NITS: i64 = 900;
const DERATE_START_C: f64 = 38.0;
const DERATE_END_C: f64 = 42.0;
const DERATE_FLOOR_NITS: i64 = 620;
const SHUTOFF_TEMP_C: f64 = 42.0;
const RECOVER_TEMP_C: f64 = 39.0;
const LOW_BAT_PCT: i64 = 15;
const RECOVER_BAT_PCT: i64 = 18;

#[derive(Default, Debug)]
pub struct HbmGuardState {
    temp_locked: bool,
    bat_locked: bool,
    last_written: Option<i64>,
}

impl HbmGuardState {
    pub fn evaluate(&mut self, temp_c: Option<f64>, capacity: Option<i64>, status: Option<&str>) -> i64 {
        let discharging = status
            .map(|s| s.eq_ignore_ascii_case("discharging"))
            .unwrap_or(false);

        if discharging {
            if let Some(cap) = capacity {
                if cap < LOW_BAT_PCT {
                    self.bat_locked = true;
                } else if cap >= RECOVER_BAT_PCT {
                    self.bat_locked = false;
                }
            }
        } else {
            self.bat_locked = false;
        }

        if let Some(t) = temp_c {
            if t >= SHUTOFF_TEMP_C {
                self.temp_locked = true;
            } else if t <= RECOVER_TEMP_C {
                self.temp_locked = false;
            }
        }

        if self.bat_locked || self.temp_locked {
            return 0;
        }

        match temp_c {
            Some(t) if t > DERATE_START_C => {
                let frac = ((t - DERATE_START_C) / (DERATE_END_C - DERATE_START_C)).clamp(0.0, 1.0);
                let raw = MAX_HBM_NITS as f64 - frac * (MAX_HBM_NITS - DERATE_FLOOR_NITS) as f64;
                ((raw / 10.0).round() as i64) * 10
            }
            _ => MAX_HBM_NITS,
        }
    }

    pub fn apply(&mut self, root: &SysRoot) -> i64 {
        let temp_c = root
            .read_i64(&format!("{BAT_DIR}/temp"))
            .map(|t| t as f64 / 10.0);
        let cap = root.read_i64(&format!("{BAT_DIR}/capacity"));
        let status = root.read_trimmed(&format!("{BAT_DIR}/status"));
        let target = self.evaluate(temp_c, cap, status.as_deref());

        if self.last_written != Some(target) && root.exists(HBM_MAX_NITS_NODE) {
            if root.write_line(HBM_MAX_NITS_NODE, &target.to_string()).is_ok() {
                self.last_written = Some(target);
            }
        }
        target
    }

    pub fn is_locked(&self) -> bool {
        self.temp_locked || self.bat_locked
    }
}

pub fn is_screen_dark(root: &SysRoot) -> bool {
    if let Some(dpms) = root.read_trimmed(DPMS_NODE) {
        if dpms.eq_ignore_ascii_case("off") {
            return true;
        }
    }
    if let Some(bl) = root.read_i64(BL_POWER_NODE) {
        if bl == 4 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hbm_thermal_and_battery_hysteresis() {
        let mut g = HbmGuardState::default();
        assert_eq!(g.evaluate(Some(35.0), Some(80), Some("Discharging")), 900);
        assert_eq!(g.evaluate(Some(40.0), Some(80), Some("Discharging")), 760);
        assert_eq!(g.evaluate(Some(42.0), Some(80), Some("Discharging")), 0);
        assert_eq!(g.evaluate(Some(40.0), Some(80), Some("Discharging")), 0);
        assert_eq!(g.evaluate(Some(39.0), Some(80), Some("Discharging")), 830);

        assert_eq!(g.evaluate(Some(30.0), Some(14), Some("Discharging")), 0);
        assert_eq!(g.evaluate(Some(30.0), Some(17), Some("Discharging")), 0);
        assert_eq!(g.evaluate(Some(30.0), Some(18), Some("Discharging")), 900);
        assert_eq!(g.evaluate(Some(30.0), Some(10), Some("Discharging")), 0);
        assert_eq!(g.evaluate(Some(30.0), Some(10), Some("Charging")), 900);
    }
}
