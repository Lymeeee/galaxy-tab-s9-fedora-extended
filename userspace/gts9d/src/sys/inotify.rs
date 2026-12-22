use std::ffi::{CStr, CString};
use std::io;
use std::mem;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use tokio::io::unix::AsyncFd;

struct OwnedFdWrapper(OwnedFd);

impl AsRawFd for OwnedFdWrapper {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

pub struct DirWatcher {
    fd: AsyncFd<OwnedFdWrapper>,
}

impl DirWatcher {
    pub fn watch(dirs: &[&str]) -> io::Result<Self> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let mask =
            libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_DELETE | libc::IN_MODIFY;
        for dir in dirs {
            let _ = std::fs::create_dir_all(dir);
            if let Ok(c) = CString::new(*dir) {
                unsafe {
                    libc::inotify_add_watch(owned.as_raw_fd(), c.as_ptr(), mask);
                }
            }
        }
        Ok(Self {
            fd: AsyncFd::new(OwnedFdWrapper(owned))?,
        })
    }

    pub async fn next_names(&self) -> io::Result<Vec<String>> {
        let mut buf = [0u8; 4096];
        loop {
            let mut guard = self.fd.readable().await?;
            let n = unsafe {
                libc::read(
                    self.fd.get_ref().as_raw_fd(),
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
            let mut names = Vec::new();
            let mut offset = 0usize;
            let total = n as usize;
            let hdr_size = mem::size_of::<libc::inotify_event>();
            while offset + hdr_size <= total {
                let ev = unsafe { &*(buf.as_ptr().add(offset) as *const libc::inotify_event) };
                let name_start = offset + hdr_size;
                let name_len = ev.len as usize;
                if name_len > 0 && name_start + name_len <= total {
                    let slice = &buf[name_start..name_start + name_len];
                    if let Ok(c) = CStr::from_bytes_until_nul(slice) {
                        if let Ok(s) = c.to_str() {
                            names.push(s.to_string());
                        }
                    }
                }
                offset += hdr_size + name_len;
            }
            if !names.is_empty() {
                return Ok(names);
            }
        }
    }
}
