use std::collections::HashMap;
use std::io;
use std::mem;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use tokio::io::unix::AsyncFd;

#[derive(Clone, Debug, Default)]
pub struct Uevent {
    pub action: String,
    pub subsystem: String,
    pub devname: String,
    pub devpath: String,
    pub props: HashMap<String, String>,
}

pub struct NetlinkSocket {
    fd: AsyncFd<OwnedFdWrapper>,
}

struct OwnedFdWrapper(OwnedFd);

impl AsRawFd for OwnedFdWrapper {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl NetlinkSocket {
    pub fn open() -> io::Result<Self> {
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };

        let mut addr: libc::sockaddr_nl = unsafe { mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_pid = 0;
        addr.nl_groups = 1; // kernel uevents

        let rc = unsafe {
            libc::bind(
                owned.as_raw_fd(),
                &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            fd: AsyncFd::new(OwnedFdWrapper(owned))?,
        })
    }

    pub async fn next_event(&self) -> io::Result<Uevent> {
        let mut buf = [0u8; 8192];
        loop {
            let mut guard = self.fd.readable().await?;
            let n = unsafe {
                libc::recv(
                    self.fd.get_ref().as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    0,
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
            if n == 0 {
                continue;
            }
            return Ok(parse_uevent(&buf[..n as usize]));
        }
    }
}

pub fn parse_uevent(data: &[u8]) -> Uevent {
    let mut ev = Uevent::default();
    for part in data.split(|&b| b == 0) {
        if part.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(part);
        if let Some((k, v)) = s.split_once('=') {
            match k {
                "ACTION" => ev.action = v.to_string(),
                "SUBSYSTEM" => ev.subsystem = v.to_string(),
                "DEVNAME" => ev.devname = v.to_string(),
                "DEVPATH" => ev.devpath = v.to_string(),
                _ => {}
            }
            ev.props.insert(k.to_string(), v.to_string());
        }
    }
    if ev.devname.is_empty() {
        if let Some(last) = ev.devpath.rsplit('/').next() {
            ev.devname = last.to_string();
        }
    }
    ev
}
