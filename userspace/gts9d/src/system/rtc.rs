use crate::sys::fs::SysRoot;
use crate::sys::time::{realtime_secs, set_realtime_secs};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::process::Command;
use std::thread;
use std::time::Duration;

pub const ANCHOR_PATH: &str = "/var/lib/gts9wifi/rtc-anchor.json";
pub const RESTORED_MARK: &str = "/run/gts9wifi-rtc-restored";
pub const MIN_UTC: f64 = 1_735_689_600.0; // 2025-01-01T00:00:00Z
pub const MAX_DELTA: f64 = 10.0 * 366.0 * 86_400.0;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RtcAnchor {
    pub counter: i64,
    pub utc: f64,
}

pub fn find_rtc_counter_node(root: &SysRoot) -> Option<String> {
    let dir = root.path("/sys/class/rtc");
    let mut entries: Vec<_> = fs::read_dir(dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("rtc") {
            continue;
        }
        let abs = format!("/sys/class/rtc/{name}/since_epoch");
        if root.exists(&abs) {
            return Some(abs);
        }
    }
    None
}

pub fn wait_for_rtc_counter(root: &SysRoot, timeout_ms: u64) -> Option<i64> {
    let steps = (timeout_ms / 100).max(1);
    for i in 0..steps {
        if let Some(node) = find_rtc_counter_node(root) {
            if let Some(val) = root.read_i64(&node) {
                return Some(val);
            }
        }
        if i + 1 < steps {
            thread::sleep(Duration::from_millis(100));
        }
    }
    None
}

pub fn compute_restored_utc(anchor: &RtcAnchor, counter: i64) -> io::Result<f64> {
    let delta = counter - anchor.counter;
    if delta < 0 || (delta as f64) > MAX_DELTA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("rtc counter delta out of range: {delta}"),
        ));
    }
    let target = anchor.utc + delta as f64;
    if target < MIN_UTC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("computed utc before MIN_UTC: {target}"),
        ));
    }
    Ok(target)
}

pub fn save_anchor_at(root: &SysRoot, counter: i64, utc: f64) -> io::Result<()> {
    if utc < MIN_UTC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "current UTC is before MIN_UTC",
        ));
    }
    let _ = root.ensure_dir("/var/lib/gts9wifi", 0o700, None);
    let data = serde_json::to_string(&RtcAnchor { counter, utc })
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    root.atomic_write(ANCHOR_PATH, &format!("{data}\n"), 0o600, None)
}

pub fn load_anchor(root: &SysRoot) -> Option<RtcAnchor> {
    let text = root.read_trimmed(ANCHOR_PATH)?;
    serde_json::from_str(&text).ok()
}

pub fn is_ntp_synchronized() -> bool {
    if let Ok(out) = Command::new("timedatectl")
        .args(["show", "-p", "NTPSynchronized", "--value"])
        .output()
    {
        if String::from_utf8_lossy(&out.stdout).trim() == "yes" {
            return true;
        }
    }
    if let Ok(out) = Command::new("chronyc").args(["-n", "tracking"]).output() {
        let s = String::from_utf8_lossy(&out.stdout);
        for line in s.lines() {
            if line.starts_with("Leap status") && line.contains("Normal") {
                return true;
            }
        }
    }
    false
}

pub fn run_restore(root: &SysRoot) -> io::Result<()> {
    let Some(anchor) = load_anchor(root) else {
        return Ok(());
    };
    let Some(counter) = wait_for_rtc_counter(root, 10_000) else {
        return Ok(());
    };
    let target = compute_restored_utc(&anchor, counter)?;
    let now = realtime_secs();
    if now >= MIN_UTC && (now - target).abs() < 2.0 {
        let _ = root.touch(RESTORED_MARK, 0o644);
        return Ok(());
    }
    set_realtime_secs(target)?;
    let _ = root.touch(RESTORED_MARK, 0o644);
    Ok(())
}

pub fn run_save(root: &SysRoot, force_trusted: bool) -> io::Result<()> {
    if !force_trusted && !is_ntp_synchronized() && !root.exists(RESTORED_MARK) {
        return Ok(());
    }
    let now = realtime_secs();
    if now < MIN_UTC {
        return Ok(());
    }
    let Some(counter) = wait_for_rtc_counter(root, 10_000) else {
        return Ok(());
    };
    save_anchor_at(root, counter, now)
}

pub fn run_cli(root: &SysRoot, args: &[String]) -> i32 {
    match args.first().map(|s| s.as_str()) {
        Some("--restore") => match run_restore(root) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("gts9wifi-rtc-time --restore: {e}");
                1
            }
        },
        Some("--save") => match run_save(root, false) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("gts9wifi-rtc-time --save: {e}");
                1
            }
        },
        _ => {
            eprintln!("usage: gts9wifi-rtc-time <--restore|--save>");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtc_anchor_roundtrip_and_bounds() {
        let dir = std::env::temp_dir().join(format!("gts9d-rtc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = SysRoot::new(&dir);
        save_anchor_at(&root, 1000, MIN_UTC + 100.0).unwrap();
        let a = load_anchor(&root).unwrap();
        assert_eq!(a.counter, 1000);
        assert_eq!(compute_restored_utc(&a, 1050).unwrap(), MIN_UTC + 150.0);
        assert!(compute_restored_utc(&a, 999).is_err());
        assert!(compute_restored_utc(&a, 1000 + (MAX_DELTA as i64) + 1).is_err());
        assert!(save_anchor_at(&root, 1000, MIN_UTC - 1.0).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
