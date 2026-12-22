use crate::sys::fs::SysRoot;
use crate::sys::input::{
    find_all_event_devices, open_readonly_nonblock, read_events_sync, EV_KEY, EV_SW, KEY_POWER,
    SW_LID,
};
use crate::system::hbm_guard::BL_POWER_NODE;
use std::os::unix::io::AsRawFd;
use std::thread;
use std::time::{Duration, Instant};

const POGO_DIAG_NODE: &str = "/sys/bus/i2c/devices/9-002a/diagnostics";
const SETTLE_S: f64 = 3.0;

fn is_lpcharge(root: &SysRoot) -> bool {
    root.read_trimmed("/proc/cmdline")
        .map(|s| s.split_whitespace().any(|t| t == "lpcharge=1"))
        .unwrap_or(false)
}

fn read_pogo_connected(root: &SysRoot) -> Option<bool> {
    let text = root.read_trimmed(POGO_DIAG_NODE)?;
    for tok in text.split_whitespace() {
        if let Some(val) = tok.strip_prefix("connected=") {
            return Some(val == "1");
        }
    }
    None
}

pub fn run_cover_boot_guard(root: &SysRoot) -> i32 {
    if !is_lpcharge(root) {
        return 0;
    }

    // Wait up to 30s for pogo diagnostics.
    let deadline = Instant::now() + Duration::from_secs(30);
    let connected = loop {
        if let Some(c) = read_pogo_connected(root) {
            break Some(c);
        }
        if Instant::now() >= deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(200));
    };

    if connected != Some(false) {
        return 0;
    }

    let _ = root.write_line(BL_POWER_NODE, "4");
    let start = Instant::now();
    let mut files: Vec<_> = find_all_event_devices(root)
        .iter()
        .filter_map(open_readonly_nonblock)
        .collect();

    loop {
        if read_pogo_connected(root) == Some(true) {
            break;
        }
        let mut pollfds: Vec<libc::pollfd> = files
            .iter()
            .map(|f| libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        if !pollfds.is_empty() {
            unsafe {
                libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 100);
            }
            let settled = start.elapsed().as_secs_f64() >= SETTLE_S;
            let mut wake = false;
            for (idx, pfd) in pollfds.iter().enumerate() {
                if (pfd.revents & libc::POLLIN) != 0 {
                    for ev in read_events_sync(&mut files[idx]) {
                        if !settled {
                            continue;
                        }
                        if (ev.type_ == EV_KEY && ev.code == KEY_POWER && ev.value == 1)
                            || (ev.type_ == EV_SW && ev.code == SW_LID && ev.value == 0)
                        {
                            wake = true;
                        }
                    }
                }
            }
            if wake {
                break;
            }
        } else {
            thread::sleep(Duration::from_millis(100));
        }
        let _ = root.write_line(BL_POWER_NODE, "4");
    }

    let _ = root.write_line(BL_POWER_NODE, "0");
    0
}
