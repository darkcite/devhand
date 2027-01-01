//! Lets `devhand status` see which servers are connected to a client. Each
//! server keeps one locked file; a file nobody locks belongs to a dead server.

use std::fs::{self, File};
use std::io::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{json, util};

static MINE: OnceLock<File> = OnceLock::new();

pub fn announce(client: &str) {
    let dir = util::root().join("servers");
    let path = dir.join(std::process::id().to_string());
    let client = client.replace('\n', " ");
    let info = format!("started={}\nclient={client}\n", util::now_ms());
    match util::make_dir(&dir).and_then(|()| util::write_private(&path, info.as_bytes())) {
        Ok(f) => {
            util::flock(&f, libc::LOCK_EX | libc::LOCK_NB);
            let _ = MINE.set(f);
        }
        Err(e) => eprintln!("devhand: cannot announce this server: {e}"),
    }
}

/// Marks the time of the last tool call.
pub fn touch() {
    if let Some(f) = MINE.get() {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// Appends a JSON array of live servers.
pub fn list(out: &mut Vec<u8>) {
    let mut found: Vec<(u64, String, String, u128)> = Vec::new();
    for entry in fs::read_dir(util::root().join("servers")).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(file) = File::open(&path) else { continue };
        let modified = file.metadata().and_then(|m| m.modified()).ok();
        if !util::is_locked(&file) {
            // A very new file may belong to a server that is just starting.
            if modified.and_then(|t| t.elapsed().ok()).is_some_and(|a| a.as_secs() > 10) {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        let Ok(info) = fs::read_to_string(&path) else { continue };
        let last = modified.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        found.push((
            util::number(&info, "started").unwrap_or(0),
            entry.file_name().to_string_lossy().into_owned(),
            util::value(&info, "client").unwrap_or("unknown").to_owned(),
            last.map_or(0, |d| d.as_millis()),
        ));
    }
    found.sort_unstable();
    out.push(b'[');
    for (i, (started, pid, client, last)) in found.iter().enumerate() {
        let comma = if i > 0 { "," } else { "" };
        let _ = write!(out, r#"{comma}{{"pid":{pid},"started_ms":{started},"last_call_ms":{last},"client":"#);
        json::string(out, client);
        out.push(b'}');
    }
    out.push(b']');
}
