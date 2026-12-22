use crate::sys::fs::SysRoot;
use std::io;

pub const SPEN_BUTTON_DIR: &str = "/etc/gts9wifi";
pub const SPEN_BUTTON_CONF: &str = "/etc/gts9wifi/spen-button";
pub const DEFAULT_BUTTON: &[u16] = &[109]; // KEY_PAGEDOWN

pub fn key_name_to_code(name: &str) -> Option<u16> {
    let code = match name {
        "KEY_ESC" => 1,
        "KEY_ENTER" => 28,
        "KEY_SPACE" => 57,
        "KEY_BACKSPACE" => 14,
        "KEY_TAB" => 15,
        "KEY_DELETE" => 111,
        "KEY_INSERT" => 110,
        "KEY_HOME" => 102,
        "KEY_END" => 107,
        "KEY_PAGEUP" => 104,
        "KEY_PAGEDOWN" => 109,
        "KEY_LEFT" => 105,
        "KEY_RIGHT" => 106,
        "KEY_UP" => 103,
        "KEY_DOWN" => 108,
        "KEY_LEFTCTRL" => 29,
        "KEY_RIGHTCTRL" => 97,
        "KEY_LEFTSHIFT" => 42,
        "KEY_RIGHTSHIFT" => 54,
        "KEY_LEFTALT" => 56,
        "KEY_RIGHTALT" => 100,
        "KEY_LEFTMETA" => 125,
        "KEY_RIGHTMETA" => 126,
        "KEY_0" => 11,
        "KEY_1" => 2,
        "KEY_2" => 3,
        "KEY_3" => 4,
        "KEY_4" => 5,
        "KEY_5" => 6,
        "KEY_6" => 7,
        "KEY_7" => 8,
        "KEY_8" => 9,
        "KEY_9" => 10,
        "KEY_A" => 30,
        "KEY_B" => 48,
        "KEY_C" => 46,
        "KEY_D" => 32,
        "KEY_E" => 18,
        "KEY_F" => 33,
        "KEY_G" => 34,
        "KEY_H" => 35,
        "KEY_I" => 23,
        "KEY_J" => 36,
        "KEY_K" => 37,
        "KEY_L" => 38,
        "KEY_M" => 50,
        "KEY_N" => 49,
        "KEY_O" => 24,
        "KEY_P" => 25,
        "KEY_Q" => 16,
        "KEY_R" => 19,
        "KEY_S" => 31,
        "KEY_T" => 20,
        "KEY_U" => 22,
        "KEY_V" => 47,
        "KEY_W" => 17,
        "KEY_X" => 45,
        "KEY_Y" => 21,
        "KEY_Z" => 44,
        "KEY_F1" => 59,
        "KEY_F2" => 60,
        "KEY_F3" => 61,
        "KEY_F4" => 62,
        "KEY_F5" => 63,
        "KEY_F6" => 64,
        "KEY_F7" => 65,
        "KEY_F8" => 66,
        "KEY_F9" => 67,
        "KEY_F10" => 68,
        "KEY_F11" => 87,
        "KEY_F12" => 88,
        "KEY_MUTE" => 113,
        "KEY_VOLUMEDOWN" => 114,
        "KEY_VOLUMEUP" => 115,
        "KEY_PLAYPAUSE" => 164,
        "KEY_NEXTSONG" => 163,
        "KEY_PREVIOUSSONG" => 165,
        "KEY_STOPCD" => 166,
        "KEY_PLAY" => 207,
        "KEY_PAUSECD" => 201,
        "KEY_FASTFORWARD" => 208,
        "KEY_REWIND" => 168,
        "KEY_SYSRQ" => 99,
        "KEY_CALC" => 140,
        "KEY_MAIL" => 155,
        "KEY_HOMEPAGE" => 172,
        "KEY_REFRESH" => 173,
        "KEY_BACK" => 158,
        "KEY_FORWARD" => 159,
        "KEY_SEARCH" => 217,
        "KEY_WWW" => 150,
        "KEY_FILE" => 144,
        "KEY_MENU" => 139,
        "KEY_POWER" => 116,
        "KEY_SLEEP" => 142,
        "KEY_WAKEUP" => 143,
        "KEY_BRIGHTNESSDOWN" => 224,
        "KEY_BRIGHTNESSUP" => 225,
        "KEY_MICMUTE" => 248,
        "KEY_KBDILLUMTOGGLE" => 228,
        _ => return None,
    };
    Some(code)
}

pub fn parse_button_mapping(text: &str) -> Option<Vec<u16>> {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.is_empty() || lower == "none" || lower == "off" {
        return None;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    let mut codes = Vec::new();
    for part in compact.split('+') {
        if part.is_empty() {
            continue;
        }
        let code = if part.chars().all(|c| c.is_ascii_digit()) {
            part.parse::<u16>().ok()?
        } else {
            let upper = part.to_ascii_uppercase();
            let normalized = if upper.starts_with("KEY_") {
                upper
            } else {
                format!("KEY_{upper}")
            };
            key_name_to_code(&normalized)?
        };
        if !(1..=0x2ff).contains(&code) || (0x100..=0x15f).contains(&code) {
            return None;
        }
        codes.push(code);
    }
    if codes.is_empty() {
        None
    } else {
        Some(codes)
    }
}

pub fn load_button_keys(root: &SysRoot) -> Option<Vec<u16>> {
    match std::fs::read_to_string(root.path(SPEN_BUTTON_CONF)) {
        Ok(text) => parse_button_mapping(&text),
        Err(_) => Some(DEFAULT_BUTTON.to_vec()),
    }
}

pub fn get_button_raw(root: &SysRoot) -> String {
    root.read_trimmed(SPEN_BUTTON_CONF).unwrap_or_default()
}

pub fn set_button_raw(root: &SysRoot, mapping: &str) -> io::Result<()> {
    let clean = mapping.trim();
    if clean.is_empty() || clean.contains('\n') || clean.contains('\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid mapping",
        ));
    }
    let _ = root.ensure_dir(SPEN_BUTTON_DIR, 0o755, None);
    root.atomic_write(SPEN_BUTTON_CONF, &format!("{clean}\n"), 0o644, None)
}

pub fn run_cli(root: &SysRoot, args: &[String]) -> i32 {
    match args.first().map(|s| s.as_str()) {
        Some("get") => {
            let val = get_button_raw(root);
            if !val.is_empty() {
                println!("{val}");
            }
            0
        }
        Some("set") => {
            let Some(val) = args.get(1) else {
                eprintln!("usage: gts9wifi-spen-button set <mapping>");
                return 2;
            };
            match set_button_raw(root, val) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("failed to write spen-button: {e}");
                    2
                }
            }
        }
        _ => {
            eprintln!("usage: gts9wifi-spen-button <get|set <mapping>>");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_spen_button_mappings() {
        assert_eq!(parse_button_mapping("KEY_PAGEDOWN"), Some(vec![109]));
        assert_eq!(parse_button_mapping("pagedown"), Some(vec![109]));
        assert_eq!(parse_button_mapping("KEY_LEFTCTRL+KEY_S"), Some(vec![29, 31]));
        assert_eq!(parse_button_mapping("104"), Some(vec![104]));
        assert_eq!(parse_button_mapping("none"), None);
        assert_eq!(parse_button_mapping("off"), None);
        assert_eq!(parse_button_mapping(""), None);
        assert_eq!(parse_button_mapping("0x100"), None);
        assert_eq!(parse_button_mapping("256"), None); // BTN_MISC range rejected
        assert_eq!(parse_button_mapping("UNKNOWN_KEY"), None);
    }
}
