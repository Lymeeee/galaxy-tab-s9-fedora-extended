use crate::sys::fs::SysRoot;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

pub const SPEAKER_DISABLED_DIR: &str = "/etc/gts9wifi";
pub const SPEAKER_DISABLED_FILE: &str = "/etc/gts9wifi/speaker-disabled";

pub const PIPEWIRE_DISABLED_DIR: &str = "/etc/pipewire/pipewire.conf.d";
pub const PIPEWIRE_DISABLED_CONF: &str =
    "/etc/pipewire/pipewire.conf.d/95-gts9wifi-speaker-disabled.conf";

pub const WIREPLUMBER_DISABLED_DIR: &str = "/etc/wireplumber/wireplumber.conf.d";
pub const WIREPLUMBER_DISABLED_CONF: &str =
    "/etc/wireplumber/wireplumber.conf.d/95-gts9wifi-speaker-disabled.conf";

const AMPS: [&str; 4] = ["Front Left", "Front Right", "Rear Left", "Rear Right"];

const PIPEWIRE_CONF_BODY: &str = "\
# Managed by gts9d: disable built-in speaker EQ virtual sink
context.properties = {
    gts9wifi.speaker.disabled = true
}
";

const WIREPLUMBER_CONF_BODY: &str = "\
# Managed by gts9d: disable built-in ALSA speaker sink node
monitor.alsa.rules = [
  {
    matches = [
      {
        node.name = \"alsa_output.platform-sound.HiFi__Speaker__sink\"
      }
    ]
    actions = {
      update-props = {
        node.disabled = true
      }
    }
  }
]
";

pub fn is_speaker_disabled(root: &SysRoot) -> bool {
    root.exists(SPEAKER_DISABLED_FILE)
}

pub fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "disabled" => Some(true),
        "0" | "false" | "off" | "no" | "enabled" => Some(false),
        _ => None,
    }
}

pub fn write_speaker_disabled_state(root: &SysRoot, disabled: bool) -> io::Result<()> {
    if disabled {
        root.ensure_dir(SPEAKER_DISABLED_DIR, 0o755, None)?;
        root.ensure_dir(PIPEWIRE_DISABLED_DIR, 0o755, None)?;
        root.ensure_dir(WIREPLUMBER_DISABLED_DIR, 0o755, None)?;
        root.atomic_write(SPEAKER_DISABLED_FILE, "1\n", 0o644, None)?;
        root.atomic_write(PIPEWIRE_DISABLED_CONF, PIPEWIRE_CONF_BODY, 0o644, None)?;
        root.atomic_write(
            WIREPLUMBER_DISABLED_CONF,
            WIREPLUMBER_CONF_BODY,
            0o644,
            None,
        )?;
    } else {
        root.remove_file(SPEAKER_DISABLED_FILE)?;
        root.remove_file(PIPEWIRE_DISABLED_CONF)?;
        root.remove_file(WIREPLUMBER_DISABLED_CONF)?;
    }
    Ok(())
}

fn find_sound_card(root: &SysRoot) -> Option<String> {
    let asound = root.path("/proc/asound");
    let entries = fs::read_dir(asound).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(idx) = name.strip_prefix("card") else {
            continue;
        };
        if idx.is_empty() || !idx.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(id) = fs::read_to_string(entry.path().join("id")) else {
            continue;
        };
        if matches!(
            id.trim(),
            "sound" | "Samsung-Galaxy-Tab-S9" | "SamsungGalaxyTa"
        ) {
            return Some(idx.to_string());
        }
    }
    None
}

fn amixer_cset(card: &str, control: &str, val: &str) {
    let _ = Command::new("amixer")
        .args(["-c", card, "cset", &format!("name='{control}'"), val])
        .status();
}

pub fn apply_hardware_state(root: &SysRoot, disabled: bool) {
    if root.root() != Path::new("/") {
        return;
    }
    let card = find_sound_card(root);
    if disabled {
        if let Some(ref c) = card {
            amixer_cset(c, "PRIMARY_MI2S_RX Audio Mixer MultiMedia1", "0");
            for amp in AMPS {
                amixer_cset(c, &format!("{amp} AMP Enable Switch"), "0");
            }
        }
    } else {
        if let Some(ref c) = card {
            amixer_cset(c, "PRIMARY_MI2S_RX Audio Mixer MultiMedia1", "1");
        }
        if Path::new("/usr/libexec/gts9wifi-speaker-routing").is_file() {
            let _ = Command::new("/usr/libexec/gts9wifi-speaker-routing").status();
        }
        if Path::new("/usr/libexec/gts9wifi-speaker-protection").is_file() {
            let _ = Command::new("/usr/libexec/gts9wifi-speaker-protection").status();
        }
        if let Some(ref c) = card {
            for amp in AMPS {
                amixer_cset(c, &format!("{amp} AMP Enable Switch"), "1");
            }
        }
    }
}

pub fn set_speaker_disabled(root: &SysRoot, disabled: bool) -> io::Result<bool> {
    write_speaker_disabled_state(root, disabled)?;
    apply_hardware_state(root, disabled);
    Ok(disabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn speaker_disabled_state_roundtrip() {
        let dir = std::env::temp_dir().join(format!("gts9d-spklock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = SysRoot::new(dir);

        assert!(!is_speaker_disabled(&root));
        assert!(set_speaker_disabled(&root, true).unwrap());
        assert!(is_speaker_disabled(&root));
        assert!(root.exists(PIPEWIRE_DISABLED_CONF));
        assert!(root.exists(WIREPLUMBER_DISABLED_CONF));

        let mode = fs::metadata(root.path(SPEAKER_DISABLED_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
        assert!(root
            .read_trimmed(PIPEWIRE_DISABLED_CONF)
            .unwrap()
            .contains("gts9wifi.speaker.disabled = true"));
        assert!(root
            .read_trimmed(WIREPLUMBER_DISABLED_CONF)
            .unwrap()
            .contains("node.disabled = true"));

        assert!(!set_speaker_disabled(&root, false).unwrap());
        assert!(!is_speaker_disabled(&root));
        assert!(!root.exists(PIPEWIRE_DISABLED_CONF));
        assert!(!root.exists(WIREPLUMBER_DISABLED_CONF));

        // Idempotent when already enabled.
        assert!(!set_speaker_disabled(&root, false).unwrap());
        let _ = fs::remove_dir_all(root.root());
    }

    #[test]
    fn parse_bool_flag_variants() {
        assert_eq!(parse_bool_flag("1"), Some(true));
        assert_eq!(parse_bool_flag("true"), Some(true));
        assert_eq!(parse_bool_flag("ON"), Some(true));
        assert_eq!(parse_bool_flag("0"), Some(false));
        assert_eq!(parse_bool_flag("false"), Some(false));
        assert_eq!(parse_bool_flag("off"), Some(false));
        assert_eq!(parse_bool_flag("maybe"), None);
    }
}
