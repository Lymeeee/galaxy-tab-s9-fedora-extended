use std::io;

pub fn clock_secs(clock: libc::clockid_t) -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(clock, &mut ts);
    }
    ts.tv_sec as f64 + (ts.tv_nsec as f64 / 1_000_000_000.0)
}

pub fn monotonic_secs() -> f64 {
    clock_secs(libc::CLOCK_MONOTONIC)
}

pub fn boottime_secs() -> f64 {
    clock_secs(libc::CLOCK_BOOTTIME)
}

pub fn asleep_secs() -> f64 {
    boottime_secs() - monotonic_secs()
}

pub fn realtime_secs() -> f64 {
    clock_secs(libc::CLOCK_REALTIME)
}

pub fn set_realtime_secs(utc: f64) -> io::Result<()> {
    let mut sec = utc.floor() as libc::time_t;
    let mut nsec = ((utc - utc.floor()) * 1_000_000_000.0).round() as libc::c_long;
    if nsec >= 1_000_000_000 {
        sec += 1;
        nsec -= 1_000_000_000;
    }
    let ts = libc::timespec {
        tv_sec: sec,
        tv_nsec: nsec,
    };
    let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
