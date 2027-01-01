//! The process that owns one job. It starts the command in its own process
//! group, stops it on request, and records how it ended.
//!
//! Its stdin is the locked `lock` file and its stdout and stderr are the job
//! log, so even a panic ends up where someone will see it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{job, util};

const GRACE: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(200);

pub fn main(dir: &Path) -> i32 {
    // SAFETY: no memory is involved. Leaves the client's session and group.
    unsafe { libc::setsid() };
    let status = match run(dir) {
        Ok(s) => s,
        Err(e) => {
            println!("devhand: {e}");
            json!({ "exit": 127, "reason": "spawn_error" })
        }
    };
    finish(dir, status);
    0
}

fn finish(dir: &Path, mut status: Value) {
    status["ended_ms"] = util::now_ms().into();
    let tmp = dir.join("status.tmp");
    let written = util::write_private(&tmp, status.to_string().as_bytes())
        .and_then(|()| fs::rename(&tmp, dir.join("status.json")));
    if let Err(e) = written {
        println!("devhand: cannot write status: {e}");
    }
}

/// Shared with the watcher. While the lock is held and `ended` is false, the
/// shell has not been reaped, so its pid cannot belong to anyone else.
#[derive(Default)]
struct Shared {
    ended: bool,
    reason: Option<&'static str>,
    /// Everything to stop: pid to start time.
    targets: BTreeMap<i32, String>,
    signalled: Option<Instant>,
}

fn run(dir: &Path) -> Result<Value, String> {
    let spec = job::read_json(&dir.join("spec.json")).ok_or("spec.json is unreadable")?;
    let stdin_path = dir.join("stdin");
    let stdin = if stdin_path.exists() {
        let f = File::open(&stdin_path).map_err(|e| format!("stdin: {e}"))?;
        let _ = fs::remove_file(&stdin_path);
        Stdio::from(f)
    } else {
        Stdio::null()
    };
    let log = job::open_log(dir).map_err(|e| format!("log: {e}"))?;
    let shell = spec["shell"].as_str().unwrap_or("/bin/sh");
    let cwd = spec["cwd"].as_str().unwrap_or("/");
    let mut child = Command::new(shell)
        .arg(dir.join("cmd"))
        .current_dir(cwd)
        .stdin(stdin)
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {shell} in {cwd}: {e}"))?;
    let pid = i32::try_from(child.id()).map_err(|e| e.to_string())?;
    keep_awake();

    let shared = Arc::new(Mutex::new(Shared::default()));
    let watcher = {
        let (shared, dir) = (Arc::clone(&shared), dir.to_owned());
        let deadline = spec["max_runtime_s"]
            .as_u64()
            .and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
        let log_cap = spec["log_cap"].as_u64().unwrap_or(u64::MAX);
        move || {
            loop {
                std::thread::sleep(TICK);
                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                if s.ended {
                    return;
                }
                if let Some(at) = s.signalled {
                    if at.elapsed() > GRACE {
                        signal(pid, &s.targets, libc::SIGKILL);
                    }
                    continue;
                }
                let log_size = || fs::metadata(dir.join("out.log")).map_or(0, |m| m.len());
                s.reason = if dir.join("kill").exists() {
                    Some("killed")
                } else if deadline.is_some_and(|d| Instant::now() >= d) {
                    Some("max_runtime")
                } else if log_size() > log_cap {
                    Some("log_cap")
                } else {
                    None
                };
                if s.reason.is_some() {
                    s.targets = descendants(pid);
                    signal(pid, &s.targets, libc::SIGTERM);
                    s.signalled = Some(Instant::now());
                }
            }
        }
    };
    std::thread::spawn(watcher);

    wait_without_reaping(pid);
    let (status, reason, targets) = {
        let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
        s.ended = true;
        let status = child.wait().map_err(|e| format!("wait: {e}"))?;
        (status, s.reason, std::mem::take(&mut s.targets))
    };
    if reason.is_some() {
        stop_survivors(&targets);
    }
    // SAFETY: signal 0 only asks whether the group still has members.
    let leftover = unsafe { libc::kill(-pid, 0) } == 0;
    Ok(describe(status, reason, leftover))
}

fn describe(status: ExitStatus, reason: Option<&str>, leftover: bool) -> Value {
    json!({
        "exit": status.code(),
        "signal": status.signal(),
        "reason": reason,
        "leftover": leftover,
    })
}

/// Blocks until the shell has exited but leaves it a zombie, which keeps its
/// pid reserved until the watcher has been told to stop.
fn wait_without_reaping(pid: i32) {
    loop {
        // SAFETY: `info` is plain old data, filled in by the kernel.
        let rc = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                libc::id_t::try_from(pid).unwrap_or_default(),
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let interrupted = std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
        if rc == 0 || !interrupted {
            return;
        }
    }
}

/// pid to (parent pid, start time), for every process.
fn processes() -> BTreeMap<i32, (i32, String)> {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,lstart="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return BTreeMap::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let ppid = w.next()?.parse().ok()?;
            Some((pid, (ppid, w.collect::<Vec<_>>().join(" "))))
        })
        .collect()
}

/// Everything below `root`, including children that moved to their own group
/// (`script` does that for its terminal session).
fn descendants(root: i32) -> BTreeMap<i32, String> {
    let all = processes();
    let mut found = BTreeSet::from([root]);
    loop {
        let before = found.len();
        for (pid, (ppid, _)) in &all {
            if found.contains(ppid) {
                found.insert(*pid);
            }
        }
        if found.len() == before {
            break;
        }
    }
    found.remove(&root);
    found.into_iter().filter_map(|p| Some((p, all.get(&p)?.1.clone()))).collect()
}

/// Signals the job's own group, then descendants outside it. Call only while
/// the shell is unreaped.
fn signal(pid: i32, targets: &BTreeMap<i32, String>, sig: i32) {
    // SAFETY: plain system call; the group belongs to our unreaped child.
    unsafe { libc::kill(-pid, sig) };
    signal_known(targets, sig);
}

/// Signals only processes that are still the ones recorded: same pid and same
/// start time. Returns how many there were.
fn signal_known(targets: &BTreeMap<i32, String>, sig: i32) -> usize {
    if targets.is_empty() {
        return 0;
    }
    let all = processes();
    let alive = targets.iter().filter(|(p, t)| all.get(p).is_some_and(|(_, now)| now == *t));
    let mut n = 0;
    for (pid, _) in alive {
        // SAFETY: plain system call on a process this job started.
        unsafe { libc::kill(*pid, sig) };
        n += 1;
    }
    n
}

fn stop_survivors(targets: &BTreeMap<i32, String>) {
    let end = Instant::now() + GRACE;
    while signal_known(targets, 0) > 0 {
        if Instant::now() >= end {
            signal_known(targets, libc::SIGKILL);
            return;
        }
        std::thread::sleep(TICK);
    }
}

/// Keeps a Mac from idle sleep while this supervisor lives.
fn keep_awake() {
    if cfg!(target_os = "macos") {
        let _ = Command::new("/usr/bin/caffeinate")
            .args(["-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}
