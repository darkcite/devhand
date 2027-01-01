//! The process that owns one job. It starts the command in its own process
//! group, stops it on request, and records how it ended.
//!
//! Its stdin is the locked `spec` file and its stdout and stderr are the job
//! log, so even a panic ends up where someone will see it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::job::{End, Reason};
use crate::util::{self, StackPath};
use crate::watch::Watch;

const GRACE: Duration = Duration::from_secs(3);
/// How often the log size is checked and, after SIGTERM, who is left.
const TICK: Duration = Duration::from_secs(1);
/// Most jobs are short; only longer ones need to keep the Mac awake.
const AWAKE_AFTER: Duration = Duration::from_secs(2);

pub fn main(dir: &Path) -> i32 {
    // SAFETY: no memory is involved. Leaves the client's session and group.
    unsafe { libc::setsid() };
    let dir = StackPath::new(dir);
    let end = run(&dir).unwrap_or_else(|e| {
        println!("devhand: {e}");
        End {
            started: util::now_ms(),
            ended: util::now_ms(),
            exit: Some(127),
            signal: None,
            reason: Some(Reason::SpawnError),
            leftover: false,
        }
    });
    if let Err(e) = finish(&dir, end) {
        println!("devhand: cannot write status: {e}");
    }
    0
}

/// The status appears complete or not at all.
fn finish(dir: &StackPath, end: End) -> std::io::Result<()> {
    let mut s =
        format!("started={}\nended={}\nleftover={}\n", end.started, end.ended, u8::from(end.leftover));
    for (key, value) in [("exit", end.exit), ("signal", end.signal)] {
        if let Some(v) = value {
            let _ = writeln!(s, "{key}={v}");
        }
    }
    if let Some(r) = end.reason {
        let _ = writeln!(s, "reason={}", r.as_str());
    }
    let tmp = dir.join("status.tmp");
    util::write_private(&tmp, s.as_bytes())?;
    fs::rename(&tmp, dir.join("status"))
}

/// Shared with the watcher. While the lock is held and `ended` is false, the
/// shell has not been reaped, so its pid cannot belong to anyone else.
#[derive(Default)]
struct Shared {
    ended: bool,
    reason: Option<Reason>,
    /// Everything to stop: pid to start time.
    targets: BTreeMap<i32, String>,
    signalled: Option<Instant>,
}

fn run(dir: &StackPath) -> Result<End, String> {
    let spec = fs::read_to_string(dir.join("spec")).map_err(|e| format!("spec: {e}"))?;
    let started = util::number(&spec, "started").ok_or("spec is damaged")?;
    let stdin = match File::open(dir.join("stdin")) {
        Ok(f) => {
            let _ = fs::remove_file(dir.join("stdin"));
            Stdio::from(f)
        }
        Err(_) => Stdio::null(),
    };
    let shell = util::value(&spec, "shell").unwrap_or("/bin/sh");
    let cwd = util::value(&spec, "cwd").unwrap_or("/");
    // The command inherits stdout and stderr, which are the job log.
    let mut child = Command::new(shell)
        .arg(&*dir.join("cmd"))
        .current_dir(cwd)
        .stdin(stdin)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {shell} in {cwd}: {e}"))?;
    let pid = i32::try_from(child.id()).map_err(|e| e.to_string())?;

    let shared = Arc::new(Mutex::new(Shared::default()));
    {
        let (shared, dir) = (Arc::clone(&shared), dir.join("."));
        let deadline = util::number(&spec, "max_runtime_s")
            .filter(|s| *s > 0)
            .and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
        let log_cap = util::number(&spec, "log_cap").unwrap_or(u64::MAX);
        std::thread::spawn(move || watch(&shared, &dir, pid, deadline, log_cap));
    }

    wait_without_reaping(pid);
    let ended = util::now_ms();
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
    Ok(End { started, ended, exit: status.code(), signal: status.signal(), reason, leftover })
}

/// Stops the job when asked to, or when it breaks a limit.
fn watch(shared: &Mutex<Shared>, dir: &StackPath, pid: i32, deadline: Option<Instant>, log_cap: u64) {
    let born = Instant::now();
    let watch = Watch::new(dir);
    let mut awake = false;
    loop {
        {
            let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
            if s.ended {
                return;
            }
            if let Some(at) = s.signalled {
                if at.elapsed() > GRACE {
                    signal(pid, &s.targets, libc::SIGKILL);
                }
            } else {
                s.reason = if dir.join("kill").exists() {
                    Some(Reason::Killed)
                } else if deadline.is_some_and(|d| Instant::now() >= d) {
                    Some(Reason::MaxRuntime)
                } else if fs::metadata(dir.join("out.log")).is_ok_and(|m| m.len() > log_cap) {
                    Some(Reason::LogCap)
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
        if !awake && born.elapsed() >= AWAKE_AFTER {
            awake = true;
            keep_awake();
        }
        let left = deadline.map_or(TICK, |d| d.saturating_duration_since(Instant::now()));
        let pause = TICK.min(left).max(Duration::from_millis(10));
        match &watch {
            Ok(w) => w.wait(pause),
            Err(_) => std::thread::sleep(pause),
        }
    }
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
        std::thread::sleep(Duration::from_millis(50));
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
