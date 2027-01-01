//! Paths, configuration, locks and small file helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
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

/// Optional `config.json`: `shell`, `deny`, `log_cap_mb`, `keep_days`, `keep_mb`.
pub fn config() -> &'static Value {
    static CONFIG: OnceLock<Value> = OnceLock::new();
    CONFIG.get_or_init(|| match fs::read(root().join("config.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            eprintln!("devhand: config.json ignored: {e}");
            Value::Null
        }),
        Err(_) => Value::Null,
    })
}

pub fn config_u64(key: &str, default: u64) -> u64 {
    config()[key].as_u64().unwrap_or(default)
}

pub fn shell() -> String {
    if let Some(s) = config()["shell"].as_str() {
        return s.to_owned();
    }
    match std::env::var("SHELL") {
        Ok(s) if s.ends_with("/zsh") || s.ends_with("/bash") => s,
        _ if Path::new("/bin/zsh").exists() => "/bin/zsh".into(),
        _ => "/bin/bash".into(),
    }
}

/// Expands a leading `~` and insists on an absolute path.
pub fn absolute(path: &str) -> Result<PathBuf, String> {
    let p = match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') => home().join(&rest[1..]),
        _ => PathBuf::from(path),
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
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn random_id() -> io::Result<String> {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut raw = [0u8; 6];
    File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(raw.iter().map(|b| char::from(ALPHABET[usize::from(b % 32)])).collect())
}

pub fn free_gib() -> f64 {
    let Ok(path) = std::ffi::CString::new(root().as_os_str().as_encoded_bytes()) else {
        return f64::MAX;
    };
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
