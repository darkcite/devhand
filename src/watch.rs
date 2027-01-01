//! Waits for a directory to change. On macOS the kernel reports it (kqueue);
//! elsewhere, where devhand is only tested, it polls.

use std::path::Path;
use std::time::Duration;

#[cfg(target_os = "macos")]
pub struct Watch {
    queue: std::os::fd::OwnedFd,
    _dir: std::fs::File,
}

#[cfg(target_os = "macos")]
impl Watch {
    /// Start watching. Changes from here on are not missed, so look at the
    /// directory once after this and then after every `wait`.
    pub fn new(dir: &Path) -> std::io::Result<Watch> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_EVTONLY).open(dir)?;
        // SAFETY: `kqueue` returns a new descriptor, owned from here on.
        let queue = unsafe {
            let fd = libc::kqueue();
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            OwnedFd::from_raw_fd(fd)
        };
        let event = libc::kevent {
            ident: usize::try_from(file.as_raw_fd()).unwrap_or_default(),
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_DELETE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change, no room for events requested.
        let rc = unsafe {
            libc::kevent(queue.as_raw_fd(), &raw const event, 1, std::ptr::null_mut(), 0, std::ptr::null())
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Watch { queue, _dir: file })
    }

    /// Returns after a change or when the time is up.
    pub fn wait(&self, limit: Duration) {
        use std::os::fd::AsRawFd;
        let limit = libc::timespec {
            tv_sec: libc::time_t::try_from(limit.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(limit.subsec_nanos().cast_signed()),
        };
        // SAFETY: room for one event, which is plain old data.
        unsafe {
            let mut event: libc::kevent = std::mem::zeroed();
            libc::kevent(self.queue.as_raw_fd(), std::ptr::null(), 0, &raw mut event, 1, &raw const limit);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub struct Watch;

#[cfg(not(target_os = "macos"))]
impl Watch {
    #[allow(clippy::unnecessary_wraps)]
    pub fn new(_: &Path) -> std::io::Result<Watch> {
        Ok(Watch)
    }

    #[allow(clippy::unused_self)]
    pub fn wait(&self, limit: Duration) {
        std::thread::sleep(limit.min(Duration::from_millis(5)));
    }
}
