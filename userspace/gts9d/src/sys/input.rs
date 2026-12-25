use crate::sys::fs::SysRoot;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::mem;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use tokio::io::unix::AsyncFd;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_SW: u16 = 0x05;
pub const SYN_REPORT: u16 = 0;
pub const SW_LID: u16 = 0;
pub const KEY_POWER: u16 = 116;
pub const BTN_TOOL_PEN: u16 = 320;
pub const BUS_VIRTUAL: u16 = 0x06;

const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct InputEvent {
    pub tv_sec: i64,
    pub tv_usec: i64,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

pub fn find_event_device<F>(root: &SysRoot, predicate: F) -> Option<PathBuf>
where
    F: Fn(&str) -> bool,
{
    let dir = root.path("/sys/class/input");
    let mut entries: Vec<_> = fs::read_dir(dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if !name_str.starts_with("event") {
            continue;
        }
        let dev_name_path = entry.path().join("device/name");
        if let Ok(dev_name) = fs::read_to_string(dev_name_path) {
            if predicate(dev_name.trim()) {
                return Some(root.path(&format!("/dev/input/{name_str}")));
            }
        }
    }
    None
}

pub fn find_all_event_devices(root: &SysRoot) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let dir = root.path("/sys/class/input");
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let fname = entry.file_name();
        if let Some(name_str) = fname.to_str() {
            if name_str.starts_with("event") {
                out.push(root.path(&format!("/dev/input/{name_str}")));
            }
        }
    }
    out
}

pub fn query_key_bit(fd: RawFd, code: u16) -> Option<bool> {
    // 0x2ff / 8 + 1 = 96 bytes covers all KEY_*/BTN_* codes up to 0x2ff.
    let mut buf = [0u8; 96];
    let req: libc::c_ulong = 0x8000_4518 | ((buf.len() as libc::c_ulong) << 16);
    let rc = unsafe { libc::ioctl(fd, req, buf.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let idx = (code / 8) as usize;
    let bit = code % 8;
    if idx >= buf.len() {
        return None;
    }
    Some((buf[idx] & (1 << bit)) != 0)
}

struct OwnedFdWrapper(OwnedFd);

impl AsRawFd for OwnedFdWrapper {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

pub struct AsyncInputDevice {
    inner: AsyncFd<OwnedFdWrapper>,
}

impl AsyncInputDevice {
    pub fn open(path: &PathBuf) -> io::Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let owned: OwnedFd = f.into();
        Ok(Self {
            inner: AsyncFd::new(OwnedFdWrapper(owned))?,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.inner.get_ref().as_raw_fd()
    }

    pub async fn read_events(&self) -> io::Result<Vec<InputEvent>> {
        let ev_size = mem::size_of::<InputEvent>();
        let mut buf = [0u8; 24 * 32];
        loop {
            let mut guard = self.inner.readable().await?;
            let n = unsafe {
                libc::read(
                    self.raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    continue;
                }
                return Err(err);
            }
            let count = (n as usize) / ev_size;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let ptr = unsafe { buf.as_ptr().add(i * ev_size) as *const InputEvent };
                out.push(unsafe { ptr.read_unaligned() });
            }
            return Ok(out);
        }
    }
}

pub struct UinputKeyboard {
    file: fs::File,
}

impl UinputKeyboard {
    pub fn create(name: &str) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")?;
        let fd = file.as_raw_fd();

        if unsafe { libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as libc::c_int) } < 0 {
            return Err(io::Error::last_os_error());
        }
        for code in 1..=0x2ffu16 {
            if (0x100..=0x15f).contains(&code) {
                continue;
            }
            let _ = unsafe { libc::ioctl(fd, UI_SET_KEYBIT, code as libc::c_int) };
        }

        let mut setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x04E8,
                product: 0xA037,
                version: 1,
            },
            name: [0u8; 80],
            ff_effects_max: 0,
        };
        let bytes = name.as_bytes();
        let copy_len = bytes.len().min(79);
        setup.name[..copy_len].copy_from_slice(&bytes[..copy_len]);

        if unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }

    fn emit(&mut self, type_: u16, code: u16, value: i32) -> io::Result<()> {
        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &ev as *const InputEvent as *const u8,
                mem::size_of::<InputEvent>(),
            )
        };
        self.file.write_all(bytes)
    }

    pub fn chord(&mut self, codes: &[u16]) -> io::Result<()> {
        for &code in codes {
            self.emit(EV_KEY, code, 1)?;
        }
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        for &code in codes.iter().rev() {
            self.emit(EV_KEY, code, 0)?;
        }
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        Ok(())
    }
}

impl Drop for UinputKeyboard {
    fn drop(&mut self) {
        let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
    }
}

/// Helper for synchronous input fd opening (used by offline charger UI).
pub fn open_readonly_nonblock(path: &PathBuf) -> Option<fs::File> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        use std::os::unix::io::FromRawFd;
        Some(unsafe { fs::File::from_raw_fd(fd) })
    }
}

pub fn read_events_sync(file: &mut fs::File) -> Vec<InputEvent> {
    let ev_size = mem::size_of::<InputEvent>();
    let mut buf = [0u8; 24 * 16];
    let mut out = Vec::new();
    if let Ok(n) = file.read(&mut buf) {
        let count = n / ev_size;
        for i in 0..count {
            let ptr = unsafe { buf.as_ptr().add(i * ev_size) as *const InputEvent };
            out.push(unsafe { ptr.read_unaligned() });
        }
    }
    out
}
