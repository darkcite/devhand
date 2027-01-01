//! `read` and `edit`. Both refuse paths that usually hold secrets. That keeps
//! secrets out of the conversation by accident; `run` is a full shell and can
//! still reach them.
//!
//! `read` does not allocate. `edit` does: it builds new file contents and
//! waits for the disk.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::json::{self, Val};
use crate::util::{self, StackPath};

const MAX_FILE: u64 = 64 << 20;
const MAX_REPLY: usize = 200 << 10;
const DEFAULT_LINES: usize = 2000;
const MIN_REV: usize = 12;

const DENY: &[&str] = &[
    ".env",
    ".env.*",
    ".ssh",
    ".aws",
    ".gnupg",
    ".netrc",
    "id_rsa*",
    "id_ed25519*",
    "*.pem",
    "*.p12",
    "*.key",
    "*backup-codes*",
];
const ALLOW: &[&str] = &[".env.example", ".env.sample", ".env.template"];

/// The SHA-256 of `bytes` in hex, on the stack.
struct Rev([u8; 64]);

impl Rev {
    fn of(bytes: &[u8]) -> Rev {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; 64];
        for (pair, b) in out.as_chunks_mut::<2>().0.iter_mut().zip(Sha256::digest(bytes)) {
            pair[0] = HEX[usize::from(b >> 4)];
            pair[1] = HEX[usize::from(b & 15)];
        }
        Rev(out)
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or_default()
    }

    fn matches(&self, given: &str) -> bool {
        given.len() >= MIN_REV
            && given.len() <= self.0.len()
            && self.0[..given.len()].eq_ignore_ascii_case(given.as_bytes())
    }
}

/// Case-insensitive match where `*` stands for any run of characters.
fn glob(p: &[u8], n: &[u8]) -> bool {
    match p.split_first() {
        None => n.is_empty(),
        Some((b'*', rest)) => (0..=n.len()).any(|i| glob(rest, &n[i..])),
        Some((c, rest)) => n.first().is_some_and(|x| x.eq_ignore_ascii_case(c)) && glob(rest, &n[1..]),
    }
}

fn check(path: &Path) -> Result<(), String> {
    for part in path.as_os_str().as_bytes().split(|b| *b == b'/') {
        if ALLOW.iter().any(|p| glob(p.as_bytes(), part)) {
            continue;
        }
        if DENY.iter().any(|p| glob(p.as_bytes(), part))
            || util::config().deny.iter().any(|p| glob(p.as_bytes(), part))
        {
            return Err(format!("refused, this path may hold secrets: {}", path.display()));
        }
    }
    Ok(())
}

/// Resolves symlinks without allocating. `None` if the file does not exist.
fn real_path(path: &Path) -> Result<Option<StackPath>, std::io::Error> {
    let bytes = path.as_os_str().as_bytes();
    let mut name = [0u8; 1025];
    if bytes.len() > 1024 || bytes.contains(&0) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    name[..bytes.len()].copy_from_slice(bytes);
    #[allow(clippy::cast_sign_loss)]
    let mut real = [0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: `name` ends with a zero byte and `real` has room for PATH_MAX.
    let found = unsafe { !libc::realpath(name.as_ptr().cast(), real.as_mut_ptr().cast()).is_null() };
    if !found {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(e) };
    }
    let len = real.iter().position(|b| *b == 0).unwrap_or(0);
    Ok(Some(StackPath::new(Path::new(std::ffi::OsStr::from_bytes(&real[..len])))))
}

/// The real path of an existing file, if it may be used.
fn resolve(path: &str) -> Result<Option<StackPath>, String> {
    let given = util::absolute(path)?;
    check(&given)?;
    let real = real_path(&given).map_err(|e| e.to_string())?;
    if let Some(p) = &real {
        check(p)?;
    }
    Ok(real)
}

/// For a file that does not exist yet: resolves the closest existing parent.
fn resolve_new(path: &str) -> Result<PathBuf, String> {
    let given = util::absolute(path)?;
    if given.components().any(|c| c == std::path::Component::ParentDir) {
        return Err("no such file, and a new path may not contain ..".into());
    }
    let mut real = given.to_path_buf();
    for parent in given.ancestors().skip(1) {
        if let (Ok(Some(p)), Ok(rest)) = (real_path(parent), given.strip_prefix(parent)) {
            real = p.to_path_buf().join(rest);
            break;
        }
    }
    check(&real)?;
    Ok(real)
}

/// COPY: kernel to `buf`, once per file. Mapping the file instead would crash
/// the server if another program truncates it meanwhile.
fn load(path: &Path, buf: &mut Vec<u8>) -> Result<(), String> {
    let fail = |e: std::io::Error| e.to_string();
    let mut f = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).map_err(fail)?;
    let meta = f.metadata().map_err(fail)?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_FILE {
        return Err(format!("{} bytes is too large, use run", meta.len()));
    }
    buf.clear();
    // `read_to_end` would grow a buffer that is exactly full.
    buf.reserve(usize::try_from(meta.len()).unwrap_or(0) + 64);
    f.read_to_end(buf).map_err(fail)?;
    Ok(())
}

/// Appends the files as JSON string content.
pub fn read(out: &mut Vec<u8>, scratch: &mut Vec<u8>, files: Val) -> Result<(), String> {
    let limit = out.len() + MAX_REPLY;
    for f in files.items() {
        let path = f.get("path").and_then(Val::str).ok_or("each file needs a path")?;
        let start = number(f, "start")?.unwrap_or(1).max(1);
        let count = number(f, "count")?.unwrap_or(DEFAULT_LINES);
        let before = out.len();
        if let Err(e) = read_one(out, scratch, path, start, count, limit) {
            out.truncate(before);
            out.extend_from_slice(b"== ");
            json::escape(out, path);
            out.extend_from_slice(b" ERROR ");
            json::escape(out, &e);
            out.extend_from_slice(b"\\n");
        }
    }
    Ok(())
}

fn number(f: Val, key: &str) -> Result<Option<usize>, String> {
    match f.get(key) {
        None => Ok(None),
        Some(v) => match v.u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) => Ok(Some(n)),
            None => Err(format!("{key} must be a positive integer")),
        },
    }
}

fn read_one(
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    path: &str,
    start: usize,
    count: usize,
    limit: usize,
) -> Result<(), String> {
    let real = resolve(path)?.ok_or("no such file")?;
    load(&real, scratch)?;
    let bytes = &scratch[..];
    let rev = Rev::of(bytes);
    out.extend_from_slice(b"== ");
    json::escape(out, real.to_str().ok_or("path is not valid UTF-8")?);
    if bytes.iter().take(8192).any(|b| *b == 0) {
        let _ = write!(out, " binary, {} bytes, rev={}\\n", bytes.len(), rev.as_str());
        return Ok(());
    }
    let newlines = bytes.iter().filter(|b| **b == b'\n').count();
    let total = newlines + usize::from(bytes.last().is_some_and(|b| *b != b'\n'));
    let last = total.min((start - 1).saturating_add(count));
    let _ = write!(out, " lines {start}-{last} of {total} rev={}\\n", rev.as_str());
    let lines = bytes.split(|b| *b == b'\n').enumerate().take(last).skip(start - 1);
    for (i, line) in lines {
        if out.len() + line.len() > limit {
            let _ = write!(out, "... reply is full, continue with start={} ...\\n", i + 1);
            break;
        }
        let _ = write!(out, "{}\\t", i + 1);
        for chunk in line.utf8_chunks() {
            json::escape(out, chunk.valid());
            if !chunk.invalid().is_empty() {
                out.extend_from_slice("\u{fffd}".as_bytes());
            }
        }
        out.extend_from_slice(b"\\n");
    }
    Ok(())
}

struct Planned {
    bytes: Vec<u8>,
    mode: Option<u32>,
}

/// Checks every file first and writes only if all of them are fine.
pub fn edit(out: &mut Vec<u8>, files: Val) -> Result<(), String> {
    let _guard = util::global_lock("edit.lock")?;
    let mut plan: BTreeMap<PathBuf, Planned> = BTreeMap::new();
    for f in files.items() {
        let path = f.get("path").and_then(Val::str).ok_or("each file needs a path")?;
        let fail = |e: String| format!("{path}: {e}; nothing was written");
        let (real, planned) = plan_one(f, path).map_err(fail)?;
        if plan.insert(real, planned).is_some() {
            return Err(fail("listed twice".into()));
        }
    }
    let mut done = String::new();
    for (path, p) in &plan {
        if let Err(e) = write_atomic(path, p) {
            return Err(format!(
                "{done}{}: WRITE FAILED: {e}\nthe files shown as written were changed, the others were not",
                path.display()
            ));
        }
        done +=
            &format!("wrote {} bytes={} rev={}\n", path.display(), p.bytes.len(), Rev::of(&p.bytes).as_str());
    }
    json::escape(out, &done);
    Ok(())
}

fn plan_one(f: Val, given: &str) -> Result<(PathBuf, Planned), String> {
    let mut current = Vec::new();
    let (path, mode) = match resolve(given)? {
        Some(p) => {
            load(&p, &mut current)?;
            let mode = fs::metadata(&p).map_err(|e| e.to_string())?.permissions().mode() & 0o7777;
            (p.to_path_buf(), Some(mode))
        }
        None => (resolve_new(given)?, None),
    };
    let rev = f.get("rev").and_then(Val::str);
    if let (Some(rev), Some(_)) = (rev, mode) {
        let now = Rev::of(&current);
        if !now.matches(rev) {
            return Err(format!("rev does not match, the file is now {}", now.as_str()));
        }
    }
    let ops = f.get("ops").filter(|o| o.is_array());
    let bytes = match (f.get("content").and_then(Val::str), ops) {
        (Some(_), Some(_)) => return Err("give either content or ops".into()),
        (Some(_), None) if mode.is_some() && rev.is_none() => {
            return Err("the file exists; pass its rev to replace it".into());
        }
        (Some(text), None) => text.as_bytes().to_vec(),
        (None, Some(_)) if mode.is_none() => return Err("no such file".into()),
        (None, Some(ops)) => {
            let text = String::from_utf8(current).map_err(|_| "not valid UTF-8")?;
            apply(text, ops)?.into_bytes()
        }
        (None, None) => return Err("give content or ops".into()),
    };
    Ok((path, Planned { bytes, mode }))
}

fn apply(mut text: String, ops: Val) -> Result<String, String> {
    for (i, op) in ops.items().enumerate() {
        let n = i + 1;
        let old = op.get("old").and_then(Val::str).ok_or_else(|| format!("op {n} needs old"))?;
        let new = op.get("new").and_then(Val::str).ok_or_else(|| format!("op {n} needs new"))?;
        if old.is_empty() || old == new {
            return Err(format!("op {n}: old must not be empty or equal to new"));
        }
        let found = text.matches(old).count();
        let all = op.get("all").and_then(Val::bool).unwrap_or(false);
        if found == 0 || (found > 1 && !all) {
            return Err(format!("op {n}: old was found {found} times"));
        }
        text = text.replace(old, new);
    }
    Ok(text)
}

fn write_atomic(path: &Path, p: &Planned) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".devhand-{}-{}.tmp", std::process::id(), util::now_ms()));
    let result = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp)?;
        f.write_all(&p.bytes)?;
        if let Some(mode) = p.mode {
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        sync(&f)?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Hands the data to the drive before the rename. `File::sync_all` would also
/// flush the drive's own cache, which takes milliseconds on a Mac and is more
/// than a source file needs.
fn sync(f: &File) -> std::io::Result<()> {
    // SAFETY: the descriptor is valid for the lifetime of `f`.
    if unsafe { libc::fsync(f.as_raw_fd()) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_secret_paths() {
        for p in ["/a/.env", "/a/.env.prod", "/h/.ssh/config", "/h/My-Backup-codes-1.txt", "/k/x.PEM"] {
            assert!(check(Path::new(p)).is_err(), "{p}");
        }
        for p in ["/a/.env.example", "/a/env.rs", "/a/keys.rs", "/a/.envrc"] {
            assert!(check(Path::new(p)).is_ok(), "{p}");
        }
    }

    #[test]
    fn hash_matches_shasum() {
        let rev = Rev::of(b"abc");
        assert_eq!(rev.as_str(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(rev.matches("BA7816BF8F01") && !rev.matches("ba78") && !rev.matches("ba7816bf8f02"));
    }
}
