use crate::sys::fs::{is_root, SysRoot};
use crate::system::charge_guard::USB_ONLINE_NODE;
use std::fs;
use std::io;
use std::process::Command;

pub const POWER_PROFILE_FILE: &str = "/var/lib/gts9wifi/power-profile";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerProfile {
    Powersave,
    Balanced,
    Performance,
}

impl PowerProfile {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "powersave" => Some(Self::Powersave),
            "balanced" | "sticky" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Powersave => "powersave",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }
}

struct ProfileParams {
    rate_limit: [u64; 3],
    max_freq: [Option<u64>; 3],
    boost: u8,
    uclamp_max: u64,
    uclamp_min_rt: u64,
    gpu_max: u64,
    gpu_poll_ms: u64,
    wifi_powersave: bool,
    cpuidle_teo: bool,
}

fn params_for(p: PowerProfile) -> ProfileParams {
    match p {
        PowerProfile::Powersave => ProfileParams {
            rate_limit: [2000, 6000, 10000],
            max_freq: [Some(1_344_000), Some(1_401_600), Some(1_363_200)],
            boost: 0,
            uclamp_max: 384,
            uclamp_min_rt: 0,
            gpu_max: 295_000_000,
            gpu_poll_ms: 50,
            wifi_powersave: true,
            cpuidle_teo: true,
        },
        PowerProfile::Balanced => ProfileParams {
            rate_limit: [2000, 4000, 6000],
            max_freq: [Some(1_555_200), Some(2_054_400), Some(1_977_600)],
            boost: 0,
            uclamp_max: 1024,
            uclamp_min_rt: 0,
            gpu_max: 401_000_000,
            gpu_poll_ms: 50,
            wifi_powersave: true,
            cpuidle_teo: true,
        },
        PowerProfile::Performance => ProfileParams {
            rate_limit: [500, 500, 1000],
            max_freq: [None, None, None],
            boost: 1,
            uclamp_max: 1024,
            uclamp_min_rt: 128,
            gpu_max: 719_000_000,
            gpu_poll_ms: 50,
            wifi_powersave: false,
            cpuidle_teo: false,
        },
    }
}

pub fn get_saved_profile(root: &SysRoot) -> String {
    root.read_trimmed(POWER_PROFILE_FILE)
        .and_then(|s| PowerProfile::parse(&s).map(|p| p.as_str().to_string()))
        .unwrap_or_else(|| "balanced".to_string())
}

pub fn apply_profile(root: &SysRoot, profile: PowerProfile) -> io::Result<()> {
    let params = params_for(profile);
    let policies = [0, 3, 7];

    // 1. CPU policies (0, 3, 7)
    for (idx, pol) in policies.iter().enumerate() {
        let base = format!("/sys/devices/system/cpu/cpufreq/policy{pol}");
        if !root.exists(&base) {
            continue;
        }
        let _ = root.write_line(&format!("{base}/scaling_governor"), "schedutil");
        let _ = root.write_line(
            &format!("{base}/schedutil/rate_limit_us"),
            &params.rate_limit[idx].to_string(),
        );
        let cpuinfo_min = root.read_i64(&format!("{base}/cpuinfo_min_freq"));
        let cpuinfo_max = root.read_i64(&format!("{base}/cpuinfo_max_freq"));
        let target_max = params.max_freq[idx]
            .map(|v| v as i64)
            .or(cpuinfo_max);
        if let (Some(cmin), Some(tmax)) = (cpuinfo_min, target_max) {
            let cur_min = root.read_i64(&format!("{base}/scaling_min_freq")).unwrap_or(cmin);
            if cur_min > tmax {
                let _ = root.write_line(&format!("{base}/scaling_min_freq"), &cmin.to_string());
            }
            let _ = root.write_line(&format!("{base}/scaling_max_freq"), &tmax.to_string());
            let _ = root.write_line(&format!("{base}/scaling_min_freq"), &cmin.to_string());
        }
    }

    // 2. Boost
    let boost_node = "/sys/devices/system/cpu/cpufreq/boost";
    if root.exists(boost_node) {
        let _ = root.write_line(boost_node, &params.boost.to_string());
    }

    // 3. uclamp (lower min before max, raise max before min)
    let umin = "/proc/sys/kernel/sched_util_clamp_min";
    let umax = "/proc/sys/kernel/sched_util_clamp_max";
    let urt = "/proc/sys/kernel/sched_util_clamp_min_rt_default";
    if root.exists(umax) {
        let cur_max = root.read_i64(umax).unwrap_or(1024) as u64;
        if params.uclamp_max < cur_max {
            let _ = root.write_line(umin, "0");
            let _ = root.write_line(umax, &params.uclamp_max.to_string());
        } else {
            let _ = root.write_line(umax, &params.uclamp_max.to_string());
            let _ = root.write_line(umin, "0");
        }
    }
    if root.exists(urt) {
        let _ = root.write_line(urt, &params.uclamp_min_rt.to_string());
    }

    // 3b. Per-slice cgroup v2 uclamp tiers (background/system caps + session floor)
    apply_cgroup_uclamp(root, profile);

    // 4. cpuidle governor
    if params.cpuidle_teo {
        let gov = "/sys/devices/system/cpu/cpuidle/current_governor";
        let avail = "/sys/devices/system/cpu/cpuidle/available_governors";
        if root.exists(gov) {
            if let Some(a) = root.read_trimmed(avail) {
                if a.split_whitespace().any(|g| g == "teo") {
                    let _ = root.write_line(gov, "teo");
                }
            }
        }
    }

    // 5. GPU devfreq
    let devfreq_dir = root.path("/sys/class/devfreq");
    if let Ok(entries) = fs::read_dir(devfreq_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !(name.contains("gpu") || name.contains("gfx") || name.contains("3d")) {
                continue;
            }
            let base = format!("/sys/class/devfreq/{}", entry.file_name().to_string_lossy());
            let _ = root.write_line(&format!("{base}/governor"), "simple_ondemand");
            let _ = root.write_line(&format!("{base}/timer"), "deferrable");
            let _ = root.write_line(&format!("{base}/max_freq"), &params.gpu_max.to_string());
            let _ = root.write_line(&format!("{base}/min_freq"), "220000000");
            let _ = root.write_line(
                &format!("{base}/polling_interval"),
                &params.gpu_poll_ms.to_string(),
            );
        }
    }

    // 6. Wi-Fi power_save via `iw` (battery-only for balanced/powersave, off on AC or performance)
    if root.root() == std::path::Path::new("/") {
        set_wifi_powersave(desired_wifi_powersave(root, profile));
    }

    // 7. Persist profile
    let _ = root.ensure_dir("/var/lib/gts9wifi", 0o775, Some("video"));
    root.atomic_write(
        POWER_PROFILE_FILE,
        &format!("{}\n", profile.as_str()),
        0o644,
        None,
    )?;
    Ok(())
}

/// Enable Wi-Fi power save only on battery in balanced/powersave profiles.
/// On AC power or in performance profile, disable PS for zero-jitter streaming.
pub fn desired_wifi_powersave(root: &SysRoot, profile: PowerProfile) -> bool {
    let on_ac = root.read_i64(USB_ONLINE_NODE) == Some(1);
    params_for(profile).wifi_powersave && !on_ac
}

/// Synchronize live Wi-Fi `power_save` state with the active power profile and
/// AC attachment (called on boot, charger uevents, wlan hot-add, and resume).
pub fn sync_wifi_powersave(root: &SysRoot) {
    if root.root() != std::path::Path::new("/") {
        return;
    }
    let profile = PowerProfile::parse(&get_saved_profile(root)).unwrap_or(PowerProfile::Balanced);
    set_wifi_powersave(desired_wifi_powersave(root, profile));
}

fn set_wifi_powersave(on: bool) {
    let Ok(out) = Command::new("iw").arg("dev").output() else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mode = if on { "on" } else { "off" };
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(iface) = trimmed.strip_prefix("Interface ") {
            let _ = Command::new("iw")
                .args(["dev", iface.trim(), "set", "power_save", mode])
                .status();
        }
    }
}

/// Apply OEM-inspired cgroup v2 uclamp buckets across system.slice and active
/// user session/background slices (requires CONFIG_UCLAMP_TASK_GROUP=y).
pub fn apply_cgroup_uclamp(root: &SysRoot, profile: PowerProfile) {
    let (sys_max, bg_max, sess_min) = match profile {
        PowerProfile::Powersave => ("35.00", "20.00", "0.00"),
        PowerProfile::Balanced => ("50.00", "30.00", "15.00"),
        PowerProfile::Performance => ("max", "60.00", "20.00"),
    };

    let sys_node = "/sys/fs/cgroup/system.slice/cpu.uclamp.max";
    if root.exists(sys_node) {
        let _ = root.write_line(sys_node, sys_max);
    }

    let user_slice = root.path("/sys/fs/cgroup/user.slice");
    let Ok(users) = fs::read_dir(user_slice) else {
        return;
    };
    for u in users.flatten() {
        let uname = u.file_name().to_string_lossy().to_string();
        if !uname.starts_with("user-") || !uname.ends_with(".slice") {
            continue;
        }
        let uid = &uname["user-".len()..uname.len() - ".slice".len()];
        let svc_base = format!("/sys/fs/cgroup/user.slice/{uname}/user@{uid}.service");

        let bg_node = format!("{svc_base}/background.slice/cpu.uclamp.max");
        if root.exists(&bg_node) {
            let _ = root.write_line(&bg_node, bg_max);
        }

        let sess_min_node = format!("{svc_base}/session.slice/cpu.uclamp.min");
        let sess_max_node = format!("{svc_base}/session.slice/cpu.uclamp.max");
        if root.exists(&sess_min_node) {
            if root.exists(&sess_max_node) {
                let _ = root.write_line(&sess_max_node, "max");
            }
            let _ = root.write_line(&sess_min_node, sess_min);
        }
    }
}

/// Apply CPU/GPU frequency caps and boost for a skin thermal tier without
/// persisting profile changes.
/// Tier 0 restores the active profile's normal CPU/GPU caps and boost.
pub fn apply_cpu_thermal_cap(root: &SysRoot, profile: PowerProfile, tier: u8) {
    let params = params_for(profile);
    let tier_caps: [Option<u64>; 3] = match tier {
        0 => [None, None, None],
        1 => [None, Some(1_785_600), Some(1_708_800)],
        2 => [Some(1_344_000), Some(1_401_600), Some(1_363_200)],
        _ => [Some(1_113_600), Some(1_056_000), Some(998_400)],
    };
    let boost = if tier == 0 { params.boost } else { 0 };
    let policies = [0, 3, 7];

    for (idx, pol) in policies.iter().enumerate() {
        let base = format!("/sys/devices/system/cpu/cpufreq/policy{pol}");
        if !root.exists(&base) {
            continue;
        }
        let cpuinfo_min = root.read_i64(&format!("{base}/cpuinfo_min_freq"));
        let cpuinfo_max = root.read_i64(&format!("{base}/cpuinfo_max_freq"));
        let profile_max = params.max_freq[idx].map(|v| v as i64).or(cpuinfo_max);
        let target_max = match (profile_max, tier_caps[idx]) {
            (Some(pm), Some(tc)) => Some(pm.min(tc as i64)),
            (Some(pm), None) => Some(pm),
            (None, Some(tc)) => Some(tc as i64),
            (None, None) => None,
        };
        if let (Some(cmin), Some(tmax)) = (cpuinfo_min, target_max) {
            let cur_min = root
                .read_i64(&format!("{base}/scaling_min_freq"))
                .unwrap_or(cmin);
            if cur_min > tmax {
                let _ = root.write_line(&format!("{base}/scaling_min_freq"), &cmin.to_string());
            }
            let _ = root.write_line(&format!("{base}/scaling_max_freq"), &tmax.to_string());
        }
    }

    let boost_node = "/sys/devices/system/cpu/cpufreq/boost";
    if root.exists(boost_node) {
        let _ = root.write_line(boost_node, &boost.to_string());
    }

    // Also cap GPU devfreq ceiling at Tier 2/3 and restore cleanly at Tier 0/1.
    let gpu_cap = match tier {
        0 | 1 => params.gpu_max,
        2 => params.gpu_max.min(401_000_000),
        _ => params.gpu_max.min(295_000_000),
    };
    let devfreq_dir = root.path("/sys/class/devfreq");
    if let Ok(entries) = fs::read_dir(devfreq_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !(name.contains("gpu") || name.contains("gfx") || name.contains("3d")) {
                continue;
            }
            let node = format!(
                "/sys/class/devfreq/{}/max_freq",
                entry.file_name().to_string_lossy()
            );
            if root.exists(&node) {
                let _ = root.write_line(&node, &gpu_cap.to_string());
            }
        }
    }
}

pub fn run_cli(root: &SysRoot, args: &[String]) -> i32 {
    let arg = args.first().map(|s| s.as_str()).unwrap_or("status");
    if arg == "status" {
        println!("{}", get_saved_profile(root));
        return 0;
    }
    if root.root() == std::path::Path::new("/") && !is_root() {
        eprintln!("gts9wifi-power: must be run as root");
        return 1;
    }
    let profile = if arg == "apply" {
        PowerProfile::parse(&get_saved_profile(root)).unwrap_or(PowerProfile::Balanced)
    } else if let Some(p) = PowerProfile::parse(arg) {
        p
    } else {
        eprintln!("usage: gts9wifi-power [powersave|sticky|balanced|performance|apply|status]");
        return 2;
    };
    match apply_profile(root, profile) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("gts9wifi-power: failed to apply {}: {e}", profile.as_str());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_powersave_respects_ac_and_profile() {
        let dir = std::env::temp_dir().join(format!("gts9d-pwr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sys/class/power_supply/sm5714-usb")).unwrap();
        let root = SysRoot::new(dir);

        // On battery: balanced & powersave enable Wi-Fi PS; performance disables it.
        root.write_str(USB_ONLINE_NODE, "0\n").unwrap();
        assert!(desired_wifi_powersave(&root, PowerProfile::Powersave));
        assert!(desired_wifi_powersave(&root, PowerProfile::Balanced));
        assert!(!desired_wifi_powersave(&root, PowerProfile::Performance));

        // On AC: always disable Wi-Fi PS for zero-jitter streaming.
        root.write_str(USB_ONLINE_NODE, "1\n").unwrap();
        assert!(!desired_wifi_powersave(&root, PowerProfile::Powersave));
        assert!(!desired_wifi_powersave(&root, PowerProfile::Balanced));
        assert!(!desired_wifi_powersave(&root, PowerProfile::Performance));

        let _ = fs::remove_dir_all(root.root());
    }
}
