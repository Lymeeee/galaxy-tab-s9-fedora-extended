use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::thread;
use tokio::sync::mpsc;

/// Dedicated polling thread for sysfs attributes that use `sysfs_notify()`
/// (such as `pen_docked`). Never wrap those fds in epoll/AsyncFd because
/// EPOLLIN fires continuously on sysfs files.
pub struct SysfsNotifyWatcher {
    stop_fd: libc::c_int,
    handle: Option<thread::JoinHandle<()>>,
}

impl SysfsNotifyWatcher {
    pub fn spawn(path: PathBuf) -> Option<(Self, mpsc::UnboundedReceiver<bool>)> {
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let sys_fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if sys_fd < 0 {
            return None;
        }
        let stop_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if stop_fd < 0 {
            unsafe { libc::close(sys_fd) };
            return None;
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let handle = thread::spawn(move || {
            let read_bool = |fd: libc::c_int| -> Option<bool> {
                let mut buf = [0u8; 64];
                let n = unsafe {
                    libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0)
                };
                if n <= 0 {
                    return None;
                }
                let s = String::from_utf8_lossy(&buf[..n as usize]);
                Some(s.trim() == "1")
            };

            if let Some(val) = read_bool(sys_fd) {
                let _ = tx.send(val);
            }

            let mut fds = [
                libc::pollfd {
                    fd: sys_fd,
                    events: libc::POLLPRI | libc::POLLERR,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            loop {
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if (fds[1].revents & libc::POLLIN) != 0 {
                    break;
                }
                if (fds[0].revents & (libc::POLLPRI | libc::POLLERR)) != 0 {
                    if let Some(val) = read_bool(sys_fd) {
                        if tx.send(val).is_err() {
                            break;
                        }
                    }
                }
            }
            unsafe {
                libc::close(sys_fd);
                libc::close(stop_fd);
            }
        });

        Some((
            Self {
                stop_fd,
                handle: Some(handle),
            },
            rx,
        ))
    }
}

impl Drop for SysfsNotifyWatcher {
    fn drop(&mut self) {
        let one: u64 = 1;
        unsafe {
            libc::write(
                self.stop_fd,
                &one as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            );
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
