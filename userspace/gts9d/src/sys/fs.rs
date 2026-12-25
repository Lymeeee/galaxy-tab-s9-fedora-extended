use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct SysRoot {
    root: PathBuf,
}

impl Default for SysRoot {
    fn default() -> Self {
        Self::new("/")
    }
}

impl SysRoot {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, abs: &str) -> PathBuf {
        let rel = abs.trim_start_matches('/');
        if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        }
    }

    pub fn exists(&self, abs: &str) -> bool {
        self.path(abs).exists()
    }

    pub fn read_trimmed(&self, abs: &str) -> Option<String> {
        fs::read_to_string(self.path(abs))
            .ok()
            .map(|s| s.trim().to_string())
    }

    pub fn read_i64(&self, abs: &str) -> Option<i64> {
        self.read_trimmed(abs)?.parse::<i64>().ok()
    }

    pub fn write_str(&self, abs: &str, content: &str) -> io::Result<()> {
        fs::write(self.path(abs), content)
    }

    pub fn write_line(&self, abs: &str, content: &str) -> io::Result<()> {
        let p = self.path(abs);
        let mut f = OpenOptions::new().write(true).open(p)?;
        // sysfs store callbacks parse each write() syscall independently, so
        // send the value and trailing newline in a single buffer/write().
        if content.ends_with('\n') {
            f.write_all(content.as_bytes())
        } else {
            let mut buf = String::with_capacity(content.len() + 1);
            buf.push_str(content);
            buf.push('\n');
            f.write_all(buf.as_bytes())
        }
    }

    pub fn remove_file(&self, abs: &str) -> io::Result<()> {
        match fs::remove_file(self.path(abs)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn touch(&self, abs: &str, mode: u32) -> io::Result<()> {
        let p = self.path(abs);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)?;
        unsafe {
            libc::fchmod(f.as_raw_fd(), mode);
        }
        Ok(())
    }

    pub fn ensure_dir(&self, abs: &str, mode: u32, group_name: Option<&str>) -> io::Result<()> {
        let p = self.path(abs);
        fs::create_dir_all(&p)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(mode))?;
        if let Some(name) = group_name {
            if let Some(gid) = lookup_gid(name) {
                let cpath = CString::new(p.as_os_str().as_bytes())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad path"))?;
                unsafe {
                    libc::chown(cpath.as_ptr(), u32::MAX, gid);
                }
            }
        }
        Ok(())
    }

    pub fn atomic_write(
        &self,
        abs: &str,
        content: &str,
        mode: u32,
        group_name: Option<&str>,
    ) -> io::Result<()> {
        let p = self.path(abs);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = p.with_extension("new");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        let fd = f.as_raw_fd();
        if unsafe { libc::fchmod(fd, mode) } != 0 {
            let err = io::Error::last_os_error();
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Some(name) = group_name {
            if let Some(gid) = lookup_gid(name) {
                unsafe {
                    libc::fchown(fd, u32::MAX, gid);
                }
            }
        }
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &p)?;
        Ok(())
    }
}

pub fn lookup_gid(group_name: &str) -> Option<u32> {
    let c = CString::new(group_name).ok()?;
    unsafe {
        let gr = libc::getgrnam(c.as_ptr());
        if gr.is_null() {
            None
        } else {
            Some((*gr).gr_gid)
        }
    }
}

pub fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Find the IRQ number in `/proc/interrupts` whose line ends with `suffix`.
pub fn find_irq_by_suffix(root: &SysRoot, suffix: &str) -> Option<String> {
    let content = fs::read_to_string(root.path("/proc/interrupts")).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with(suffix) {
            let first = trimmed.split(':').next()?.trim();
            if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) {
                return Some(first.to_string());
            }
        }
    }
    None
}

pub fn woke_by_irq(root: &SysRoot, suffix: &str) -> bool {
    let Some(target) = find_irq_by_suffix(root, suffix) else {
        return false;
    };
    root.read_trimmed("/sys/power/pm_wakeup_irq")
        .map(|w| w == target)
        .unwrap_or(false)
}
