use crate::sys::fs::SysRoot;
use crate::sys::inotify::DirWatcher;
use crate::system::controls::STATE_DIR;
use crate::system::power::sync_wifi_powersave;
use futures_util::StreamExt;
use std::io;
use std::process::Command;
use std::time::Duration;
use tokio::sync::broadcast;
use zbus::{Connection, MatchRule, MessageStream};

pub const WIFI_REGDOM_FILE: &str = "/var/lib/gts9wifi/wifi-regdom";
const PHY0_SYSFS: &str = "/sys/class/ieee80211/phy0";

/// Normalize a Wi-Fi regulatory domain value:
/// - `"auto"`, `""`, `"00"` -> `"auto"` (let 802.11d auto-detect)
/// - Two ASCII letters (e.g. `"us"`, `"TW"`) -> uppercase ISO 3166-1 alpha-2 (e.g. `"US"`, `"TW"`)
pub fn normalize_regdom(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed == "00"
    {
        return Some("auto".to_string());
    }
    if trimmed.len() == 2 && trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Some(trimmed.to_ascii_uppercase());
    }
    None
}

/// Extract the `country XX:` alpha2 from the `phy#0` section of `iw reg get` output.
pub fn parse_phy0_country(iw_output: &str) -> Option<String> {
    let mut in_phy0 = false;
    for raw_line in iw_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !raw_line.starts_with(char::is_whitespace) {
            if line == "phy#0" || line.starts_with("phy#0 ") {
                in_phy0 = true;
                continue;
            }
            if line.starts_with("phy#") || line == "global" {
                in_phy0 = false;
                continue;
            }
        }
        if in_phy0 {
            if let Some(rest) = line.strip_prefix("country ") {
                if let Some(code) = rest.split(':').next() {
                    let code = code.trim();
                    if code.len() == 2
                        && code.bytes().all(|b| b.is_ascii_alphanumeric())
                    {
                        return Some(code.to_ascii_uppercase());
                    }
                }
            }
        }
    }
    None
}

pub fn get_saved_regdom(root: &SysRoot) -> String {
    if let Some(saved) = root.read_trimmed(WIFI_REGDOM_FILE) {
        if let Some(canon) = normalize_regdom(&saved) {
            return canon;
        }
    }
    "auto".to_string()
}

pub fn save_regdom(root: &SysRoot, raw: &str) -> io::Result<String> {
    let canon = normalize_regdom(raw).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid wifi-regdom value (expected 'auto' or 2-letter ISO country code)",
        )
    })?;
    let _ = root.ensure_dir(STATE_DIR, 0o775, Some("video"));
    root.atomic_write(WIFI_REGDOM_FILE, &format!("{canon}\n"), 0o664, Some("video"))?;
    Ok(canon)
}

pub fn live_phy0_country() -> Option<String> {
    let out = Command::new("iw").args(["reg", "get"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_phy0_country(&text)
}

/// Apply the persisted regulatory domain to `phy#0` via `iw reg set <CC>`.
/// Returns `true` if `iw reg set` was invoked and succeeded (or already matched when `!force`).
pub fn apply_regdom_if_needed(root: &SysRoot, force: bool) -> bool {
    let target = get_saved_regdom(root);
    if target == "auto" {
        return true;
    }
    if !root.exists(PHY0_SYSFS) {
        return false;
    }
    if !force {
        if let Some(live) = live_phy0_country() {
            if live == target {
                return true;
            }
        }
    }
    match Command::new("iw").args(["reg", "set", &target]).status() {
        Ok(st) => st.success(),
        Err(_) => false,
    }
}

pub fn set_regdom(root: &SysRoot, raw: &str) -> io::Result<String> {
    let canon = save_regdom(root, raw)?;
    if canon != "auto" {
        let _ = apply_regdom_if_needed(root, true);
    }
    Ok(canon)
}

/// Purely event-driven Wi-Fi regulatory domain guard inside `gts9d`:
/// - Applies once at daemon startup (with a short bounded wait if `phy0` is still probing)
/// - Re-applies on `ieee80211`/`wl*` netlink uevents (module load / reload)
/// - Re-applies when `/var/lib/gts9wifi/wifi-regdom` changes
/// - Re-applies after `org.freedesktop.login1.Manager.PrepareForSleep(false)` (resume)
/// Zero periodic polling and zero wakeups when idle or suspended.
pub async fn run_wifi_regdom_guard(
    conn: Connection,
    root: SysRoot,
    mut wifi_rx: broadcast::Receiver<()>,
) {
    // Subscribe to logind PrepareForSleep(false) so post-resume WCN6855 cold reloads
    // get re-locked to the user's chosen country code if firmware reset to 11d/CN.
    let (resume_tx, mut resume_rx) = broadcast::channel::<()>(8);
    if let Some(sleep_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")
        .ok()
        .and_then(|b| b.interface("org.freedesktop.login1.Manager").ok())
        .and_then(|b| b.member("PrepareForSleep").ok())
        .and_then(|b| b.path("/org/freedesktop/login1").ok())
        .map(|b| b.build())
    {
        if let Ok(mut sleep_stream) =
            MessageStream::for_match_rule(sleep_rule, &conn, Some(32)).await
        {
            let tx = resume_tx.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = sleep_stream.next().await {
                    if let Ok(going_to_sleep) = msg.body().deserialize::<bool>() {
                        if !going_to_sleep {
                            let _ = tx.send(());
                        }
                    }
                }
            });
        }
    }

    // Initial boot/start apply (handle ath11k_pci probing slightly after gts9d starts).
    sync_wifi_powersave(&root);
    if get_saved_regdom(&root) != "auto" {
        for _ in 0..8 {
            if apply_regdom_if_needed(&root, false) {
                if live_phy0_country().as_deref() == Some(get_saved_regdom(&root).as_str()) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
        sync_wifi_powersave(&root);
    }

    let watcher = DirWatcher::watch(&[STATE_DIR]).ok();

    loop {
        tokio::select! {
            res = wifi_rx.recv() => {
                match res {
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        if get_saved_regdom(&root) != "auto" {
                            let _ = apply_regdom_if_needed(&root, false);
                        }
                        sync_wifi_powersave(&root);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            res = resume_rx.recv() => {
                match res {
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Wait for WCN6855 cold-boot firmware reload after deep suspend.
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        let target = get_saved_regdom(&root);
                        if target != "auto" {
                            let _ = apply_regdom_if_needed(&root, false);
                            if live_phy0_country().as_deref() != Some(target.as_str()) {
                                tokio::time::sleep(Duration::from_millis(2500)).await;
                                let _ = apply_regdom_if_needed(&root, true);
                            }
                        }
                        sync_wifi_powersave(&root);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            Ok(names) = async {
                match watcher.as_ref() {
                    Some(w) => w.next_names().await,
                    None => std::future::pending().await,
                }
            } => {
                if names.iter().any(|n| n == "wifi-regdom") {
                    let _ = apply_regdom_if_needed(&root, true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn normalize_regdom_values() {
        assert_eq!(normalize_regdom(""), Some("auto".to_string()));
        assert_eq!(normalize_regdom("auto"), Some("auto".to_string()));
        assert_eq!(normalize_regdom("AUTO\n"), Some("auto".to_string()));
        assert_eq!(normalize_regdom("00"), Some("auto".to_string()));
        assert_eq!(normalize_regdom("us"), Some("US".to_string()));
        assert_eq!(normalize_regdom(" TW "), Some("TW".to_string()));
        assert_eq!(normalize_regdom("jp"), Some("JP".to_string()));
        assert_eq!(normalize_regdom("USA"), None);
        assert_eq!(normalize_regdom("U"), None);
        assert_eq!(normalize_regdom("U1"), None);
        assert_eq!(normalize_regdom("12"), None);
        assert_eq!(normalize_regdom("U!"), None);
    }

    #[test]
    fn parse_phy0_self_managed_output() {
        let sample = "\
global
country TW: DFS-FCC
\t(2400 - 2483 @ 40), (N/A, 30), (N/A)

phy#0 (self-managed)
country CN: DFS-FCC
\t(2402 - 2472 @ 40), (N/A, 20), (N/A)
\t(5170 - 5250 @ 80), (N/A, 23), (N/A), NO-OUTDOOR, AUTO-BW
";
        assert_eq!(parse_phy0_country(sample).as_deref(), Some("CN"));

        let sample_us = "\
global
country US: DFS-FCC

phy#0 (self-managed)
country US: DFS-FCC

phy#1
country DE: DFS-ETSI
";
        assert_eq!(parse_phy0_country(sample_us).as_deref(), Some("US"));

        let no_phy0 = "global\ncountry US: DFS-FCC\n";
        assert_eq!(parse_phy0_country(no_phy0), None);
    }

    #[test]
    fn save_and_load_regdom_persists() {
        let dir = std::env::temp_dir().join(format!("gts9d-regdom-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("var/lib/gts9wifi")).unwrap();
        let root = SysRoot::new(dir);

        assert_eq!(get_saved_regdom(&root), "auto");
        assert_eq!(save_regdom(&root, "us").unwrap(), "US");
        assert_eq!(get_saved_regdom(&root), "US");
        assert_eq!(save_regdom(&root, "00").unwrap(), "auto");
        assert_eq!(get_saved_regdom(&root), "auto");
        assert!(save_regdom(&root, "INVALID").is_err());

        let _ = fs::remove_dir_all(root.root());
    }
}
