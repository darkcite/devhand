//! Paths, configuration, locks and small file helpers.

use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::{Doc, Val};

pub fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from))
}

/// State directory: `$DEVHAND_HOME`, or `~/.devhand`.
pub fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = std::env::var_os("DEVHAND_HOME")
            .map_or_else(|| home().join(".devhand"), PathBuf::from);
        let _ = make_dir(&dir.join("jobs"));
        dir
    })
}

/// A path built on the stack. The standard library opens paths this short
/// without allocating either.
pub struct StackPath {
    buf: [u8; 1024],
    len: usize,
}

impl StackPath {
    pub fn new(base: &Path) -> StackPath {
        let mut p = StackPath { buf: [0; 1024], len: 0 };
        p.push(base.as_os_str().as_bytes());
        p
    }

    fn push(&mut self, part: &[u8]) {
        // A path that does not fit becomes one that cannot exist.
        let part = if self.len + part.len() > self.buf.len() { b"\0" } else { part };
        let end = (self.len + part.len()).min(self.buf.len());
        self.buf[self.len..end].copy_from_slice(&part[..end - self.len]);
        self.len = end;
    }

    pub fn join(&self, name: &str) -> StackPath {
        let mut p = StackPath { buf: self.buf, len: self.len };
        p.push(b"/");
        p.push(name.as_bytes());
        p
    }
}

impl std::ops::Deref for StackPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.buf[..self.len]))
    }
}

impl AsRef<Path> for StackPath {
    fn as_ref(&self) -> &Path {
        self
    }
}

/// Optional `config.json`, read once.
pub struct Config {
    pub shell: String,
    pub deny: Vec<String>,
    pub log_cap: u64,
    pub keep_ms: u64,
    pub keep_bytes: u64,
}

pub fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let mut bytes = fs::read(root().join("config.json")).unwrap_or_else(|_| b"{}".to_vec());
        let mut doc = Doc::new(64);
        let doc = doc.parse(&mut bytes).inspect_err(|at| {
            eprintln!("devhand: config.json ignored: invalid JSON at byte {at}");
        });
        let get = |key| doc.as_ref().ok().and_then(|d: &Val| d.get(key));
        let number = |key, default| get(key).and_then(Val::u64).unwrap_or(default);
        Config {
            shell: get("shell").and_then(Val::str).map_or_else(default_shell, str::to_owned),
            deny: get("deny")
                .map(|l| l.items().filter_map(Val::str).map(str::to_owned).collect())
                .unwrap_or_default(),
            log_cap: number("log_cap_mb", 256) << 20,
            keep_ms: number("keep_days", 7) * 86_400_000,
            keep_bytes: number("keep_mb", 1024) << 20,
        }
    })
}

fn default_shell() -> String {
    match std::env::var("SHELL") {
        Ok(s) if s.ends_with("/zsh") || s.ends_with("/bash") => s,
        _ if Path::new("/bin/zsh").exists() => "/bin/zsh".into(),
        _ => "/bin/bash".into(),
    }
}

/// Expands a leading `~` and insists on an absolute path.
pub fn absolute(path: &str) -> Result<StackPath, String> {
    let p = match path.strip_prefix('~') {
        Some("") => StackPath::new(home()),
        Some(rest) if rest.starts_with('/') => StackPath::new(home()).join(&rest[1..]),
        _ => StackPath::new(Path::new(path)),
    };
    if p.is_absolute() {
        Ok(p)
    } else {
        Err(format!("path must be absolute or start with ~/: {path}"))
    }
}

pub fn make_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Creates a file readable only by the user.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<File> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    Ok(f)
}

/// Reads a small `key=value` file into `buf`.
pub fn read_small<'a>(path: &Path, buf: &'a mut [u8]) -> Option<&'a str> {
    let mut f = File::open(path).ok()?;
    let mut n = 0;
    loop {
        match f.read(buf.get_mut(n..)?).ok()? {
            0 => break,
            got => n += got,
        }
    }
    std::str::from_utf8(&buf[..n]).ok()
}

pub fn value<'a>(file: &'a str, key: &str) -> Option<&'a str> {
    file.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

pub fn number<T: std::str::FromStr>(file: &str, key: &str) -> Option<T> {
    value(file, key)?.parse().ok()
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn free_gib() -> f64 {
    static ROOT: OnceLock<CString> = OnceLock::new();
    let path = ROOT.get_or_init(|| CString::new(root().as_os_str().as_bytes()).unwrap_or_default());
    // SAFETY: `statvfs` is plain old data and `path` is a valid C string.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &raw mut st) != 0 {
            return f64::MAX;
        }
        st
    };
    #[allow(clippy::cast_precision_loss, clippy::unnecessary_cast)]
    let free = st.f_bavail as f64 * st.f_frsize as f64;
    free / f64::from(1 << 30)
}

/// An advisory lock, held until the file is closed.
pub fn flock(file: &File, op: libc::c_int) -> bool {
    loop {
        // SAFETY: the descriptor is valid for the lifetime of `file`.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return true;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// True if another process holds the lock.
pub fn is_locked(file: &File) -> bool {
    !flock(file, libc::LOCK_SH | libc::LOCK_NB)
}

/// Serialises work across all running server instances.
pub fn global_lock(name: &str) -> Result<File, String> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root().join(name))
        .map_err(|e| format!("lock {name}: {e}"))?;
    if flock(&f, libc::LOCK_EX) {
        Ok(f)
    } else {
        Err(format!("lock {name}: {}", io::Error::last_os_error()))
    }
}
