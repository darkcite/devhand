//! `read` and `edit`. Both refuse paths that usually hold secrets. That keeps
//! secrets out of the conversation by accident; `run` is a full shell and can
//! still reach them.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::util;

const MAX_FILE: u64 = 64 << 20;
const MAX_REPLY: usize = 200 << 10;
const DEFAULT_LINES: usize = 2000;
const MIN_REV: usize = 12;

const DENY: &[&str] = &[
    ".env", ".env.*", ".ssh", ".aws", ".gnupg", ".netrc", "id_rsa*", "id_ed25519*", "*.pem",
    "*.p12", "*.key", "*backup-codes*",
];
const ALLOW: &[&str] = &[".env.example", ".env.sample", ".env.template"];

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Case-insensitive match where `*` stands for any run of characters.
fn glob(pattern: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some((b'*', rest)) => (0..=n.len()).any(|i| go(rest, &n[i..])),
            Some((c, rest)) => n.first().is_some_and(|x| x.eq_ignore_ascii_case(c)) && go(rest, &n[1..]),
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

fn check(path: &Path) -> Result<(), String> {
    let extra = util::config()["deny"].as_array();
    for part in path.components() {
        let name = part.as_os_str().to_string_lossy();
        if ALLOW.iter().any(|p| glob(p, &name)) {
            continue;
        }
        let denied = DENY.iter().any(|p| glob(p, &name))
            || extra.is_some_and(|l| l.iter().filter_map(Value::as_str).any(|p| glob(p, &name)));
        if denied {
            return Err(format!("refused, this path may hold secrets: {}", path.display()));
        }
    }
    Ok(())
}

/// Resolves symlinks. The last component may be missing for a new file.
fn resolve(path: &str) -> Result<PathBuf, String> {
    let given = util::absolute(path)?;
    check(&given)?;
    let real = match fs::canonicalize(&given) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => resolve_new(&given)?,
        Err(e) => return Err(format!("{path}: {e}")),
    };
    check(&real)?;
    Ok(real)
}

/// For a file that does not exist yet: resolves the closest existing parent.
fn resolve_new(given: &Path) -> Result<PathBuf, String> {
    if given.components().any(|c| c == std::path::Component::ParentDir) {
        return Err(format!("no such file, and a new path may not contain ..: {}", given.display()));
    }
    for parent in given.ancestors().skip(1) {
        if let (Ok(real), Ok(rest)) = (fs::canonicalize(parent), given.strip_prefix(parent)) {
            return Ok(real.join(rest));
        }
    }
    Ok(given.to_owned())
}

fn load(path: &Path) -> Result<Vec<u8>, String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let meta = fs::metadata(path).map_err(err)?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.len() > MAX_FILE {
        return Err(format!("{}: {} bytes is too large, use run", path.display(), meta.len()));
    }
    fs::read(path).map_err(err)
}

pub fn read(files: &[Value]) -> Result<String, String> {
    let mut out = String::new();
    for f in files {
        let path = f["path"].as_str().ok_or("each file needs a path")?;
        let start = index(f, "start")?.unwrap_or(1).max(1);
        let count = index(f, "count")?.unwrap_or(DEFAULT_LINES);
        match read_one(path, start, count, MAX_REPLY.saturating_sub(out.len())) {
            Ok(text) => out.push_str(&text),
            Err(e) => {
                let _ = writeln!(out, "== {path} ERROR {e}");
            }
        }
    }
    Ok(out)
}

fn index(f: &Value, key: &str) -> Result<Option<usize>, String> {
    match &f[key] {
        Value::Null => Ok(None),
        v => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("{key} must be a positive integer")),
    }
}

fn read_one(path: &str, start: usize, count: usize, room: usize) -> Result<String, String> {
    let real = resolve(path)?;
    let bytes = load(&real)?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return Ok(format!(
            "== {} binary, {} bytes, rev={}\n",
            real.display(),
            bytes.len(),
            sha256(&bytes)
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let total = text.lines().count();
    let mut body = String::new();
    let mut last = start - 1;
    for (i, line) in text.lines().enumerate().skip(start - 1).take(count) {
        if body.len() + line.len() > room {
            break;
        }
        let _ = writeln!(body, "{}\t{line}", i + 1);
        last = i + 1;
    }
    let note = if last < total.min((start - 1).saturating_add(count)) { " cut=reply_limit" } else { "" };
    let lossy = if matches!(text, std::borrow::Cow::Owned(_)) { " invalid_utf8=yes" } else { "" };
    Ok(format!(
        "== {} lines {start}-{last} of {total}{note}{lossy} rev={}\n{body}",
        real.display(),
        sha256(&bytes)
    ))
}

struct Planned {
    path: PathBuf,
    bytes: Vec<u8>,
    mode: Option<u32>,
}

/// Checks every file first and writes only if all of them are fine.
pub fn edit(files: &[Value]) -> Result<String, String> {
    let _guard = util::global_lock("edit.lock")?;
    let mut plan: BTreeMap<PathBuf, Planned> = BTreeMap::new();
    for f in files {
        let p = plan_one(f)?;
        if plan.contains_key(&p.path) {
            return Err(format!("{} is listed twice; nothing was written", p.path.display()));
        }
        plan.insert(p.path.clone(), p);
    }
    let mut out = String::new();
    for p in plan.values() {
        if let Err(e) = write_atomic(p) {
            let _ = writeln!(out, "{}: WRITE FAILED: {e}", p.path.display());
            return Err(format!("{out}the files shown as written were changed, the others were not"));
        }
        let _ = writeln!(out, "wrote {} bytes={} rev={}", p.path.display(), p.bytes.len(), sha256(&p.bytes));
    }
    Ok(out)
}

fn plan_one(f: &Value) -> Result<Planned, String> {
    let given = f["path"].as_str().ok_or("each file needs a path")?;
    let fail = |e: String| format!("{given}: {e}; nothing was written");
    let path = resolve(given).map_err(fail)?;
    let rev = f["rev"].as_str();
    let current = if path.exists() { Some(load(&path).map_err(fail)?) } else { None };
    if let (Some(rev), Some(bytes)) = (rev, &current)
        && (rev.len() < MIN_REV || !sha256(bytes).starts_with(&rev.to_ascii_lowercase())) {
            return Err(fail(format!("rev does not match, the file is now {}", sha256(bytes))));
        }
    let mode = fs::metadata(&path).ok().map(|m| m.permissions().mode() & 0o7777);
    let bytes = match (f["content"].as_str(), f["ops"].as_array(), current) {
        (Some(_), Some(_), _) => return Err(fail("give either content or ops".into())),
        (Some(_), None, Some(_)) if rev.is_none() => {
            return Err(fail("the file exists; pass its rev to replace it".into()));
        }
        (Some(text), None, _) => text.as_bytes().to_vec(),
        (None, Some(_), None) => return Err(fail("no such file".into())),
        (None, Some(ops), Some(bytes)) => {
            let text = String::from_utf8(bytes).map_err(|_| fail("not valid UTF-8".into()))?;
            apply(text, ops).map_err(fail)?.into_bytes()
        }
        (None, None, _) => return Err(fail("give content or ops".into())),
    };
    Ok(Planned { path, bytes, mode })
}

fn apply(mut text: String, ops: &[Value]) -> Result<String, String> {
    for (i, op) in ops.iter().enumerate() {
        let n = i + 1;
        let old = op["old"].as_str().ok_or_else(|| format!("op {n} needs old"))?;
        let new = op["new"].as_str().ok_or_else(|| format!("op {n} needs new"))?;
        if old.is_empty() || old == new {
            return Err(format!("op {n}: old must not be empty or equal to new"));
        }
        let found = text.matches(old).count();
        let all = op["all"].as_bool().unwrap_or(false);
        if found == 0 || (found > 1 && !all) {
            return Err(format!("op {n}: old was found {found} times"));
        }
        text = text.replace(old, new);
    }
    Ok(text)
}

fn write_atomic(p: &Planned) -> std::io::Result<()> {
    let dir = p.path.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".devhand-{}.tmp", util::random_id()?));
    let result = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp)?;
        f.write_all(&p.bytes)?;
        if let Some(mode) = p.mode {
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        f.sync_all()?;
        fs::rename(&tmp, &p.path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    // Make the rename itself durable; failure here is not fatal.
    let _ = File::open(dir).and_then(|d| d.sync_all());
    result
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
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
