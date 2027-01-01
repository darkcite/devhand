//! Jobs. A job is a directory, so it survives the server and the client:
//!
//! `spec.json`   what was asked
//! `cmd`         the command, run as a script so that its text never shows up
//!               in the process list
//! `out.log`     raw stdout and stderr
//! `lock`        held by the supervisor for as long as it lives
//! `kill`        created to ask the supervisor to stop the job
//! `status.json` written once, when the job has ended

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{shellenv, text, util};

const HEAD: u64 = 4 << 10;
const TAIL: u64 = 20 << 10;
const MAX_RUNNING: usize = 64;
const LOW_DISK_GIB: f64 = 5.0;

#[derive(Default)]
pub struct RunArgs {
    pub cmd: String,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub stdin: Option<String>,
    pub max_runtime_s: Option<u64>,
}

pub enum State {
    Running,
    Done(Value),
    /// The supervisor died without writing a status (reboot, SIGKILL).
    Lost,
}

pub fn jobs_dir() -> PathBuf {
    util::root().join("jobs")
}

/// Maps an id to its directory. Ids come from the model, so only the alphabet
/// of `random_id` is accepted.
pub fn dir_of(id: &str) -> Result<PathBuf, String> {
    let dir = jobs_dir().join(id);
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) || !dir.is_dir() {
        return Err(format!("no such job: {id}"));
    }
    Ok(dir)
}

pub fn state(dir: &Path) -> State {
    if let Some(s) = read_json(&dir.join("status.json")) {
        return State::Done(s);
    }
    let held = File::open(dir.join("lock"))
        .is_ok_and(|f| !util::flock(&f, libc::LOCK_SH | libc::LOCK_NB));
    if held {
        return State::Running;
    }
    // It may have ended between the two checks.
    read_json(&dir.join("status.json")).map_or(State::Lost, State::Done)
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn start(args: &RunArgs) -> Result<String, String> {
    if !args.cwd.is_dir() {
        return Err(format!("cwd is not a readable directory: {}", args.cwd.display()));
    }
    let env = shellenv::get();
    let _guard = util::global_lock("jobs.lock")?;
    let running = list_dirs().iter().filter(|d| matches!(state(d), State::Running)).count();
    if running >= MAX_RUNNING {
        return Err(format!("{running} jobs are already running; stop some first"));
    }
    let io = |e: std::io::Error| format!("cannot create job: {e}");
    let id = loop {
        let id = util::random_id().map_err(io)?;
        match fs::create_dir(jobs_dir().join(&id)) {
            Ok(()) => break id,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io(e)),
        }
    };
    let dir = jobs_dir().join(&id);
    let spec = json!({
        "id": id,
        "cwd": args.cwd,
        "shell": util::shell(),
        "env": args.env.keys().collect::<Vec<_>>(),
        "started_ms": util::now_ms(),
        "max_runtime_s": args.max_runtime_s,
        "log_cap": util::config_u64("log_cap_mb", 256) << 20,
    });
    util::write_private(&dir.join("spec.json"), spec.to_string().as_bytes()).map_err(io)?;
    util::write_private(&dir.join("cmd"), args.cmd.as_bytes()).map_err(io)?;
    if let Some(input) = &args.stdin {
        util::write_private(&dir.join("stdin"), input.as_bytes()).map_err(io)?;
    }
    let log = open_log(&dir).map_err(io)?;
    // The lock travels to the supervisor as its stdin. It belongs to the open
    // file, so it stays held until the supervisor exits, however that happens.
    util::write_private(&dir.join("lock"), b"").map_err(io)?;
    let lock = File::open(dir.join("lock")).map_err(io)?;
    util::flock(&lock, libc::LOCK_EX);

    let mut child = Command::new(std::env::current_exe().map_err(io)?)
        .arg("supervise")
        .arg(&dir)
        .env_clear()
        .envs(&env.vars)
        .envs(&args.env)
        .current_dir("/")
        .stdin(Stdio::from(lock))
        .stdout(Stdio::from(log.try_clone().map_err(io)?))
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|e| format!("cannot start supervisor: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(id)
}

pub fn open_log(dir: &Path) -> std::io::Result<File> {
    OpenOptions::new().append(true).create(true).mode(0o600).open(dir.join("out.log"))
}

/// Waits until the job ends, the time is up or the call is cancelled.
pub fn wait(id: &str, limit: Duration, cancelled: &AtomicBool) {
    let Ok(dir) = dir_of(id) else { return };
    let end = Instant::now() + limit;
    let mut pause = Duration::from_millis(2);
    while !dir.join("status.json").exists()
        && !cancelled.load(Ordering::Relaxed)
        && Instant::now() < end
    {
        std::thread::sleep(pause.min(end.saturating_duration_since(Instant::now())));
        if pause >= Duration::from_millis(64) {
            if matches!(state(&dir), State::Lost) {
                return;
            }
            pause = Duration::from_millis(100);
        } else {
            pause *= 2;
        }
    }
}

/// One header line, then output. Without `offset`: the start and the end of
/// the log. With `offset`: what follows it, in raw log bytes.
pub fn report(id: &str, offset: Option<u64>) -> Result<String, String> {
    let dir = dir_of(id)?;
    // State first: output written before the end is then always included.
    let state = state(&dir);
    let spec = read_json(&dir.join("spec.json")).unwrap_or(Value::Null);
    let log = File::open(dir.join("out.log")).map_err(|e| format!("log of {id}: {e}"))?;
    let size = log.metadata().map_err(|e| e.to_string())?.len();

    let (body, next) = if let Some(from) = offset {
        let from = from.min(size);
        let mut buf = read_at(&log, from, (HEAD + TAIL).min(size - from))?;
        if from + buf.len() as u64 != size || matches!(state, State::Running) {
            buf.truncate(buf.len() - text::partial_tail(&buf));
        }
        let next = from + buf.len() as u64;
        (text::clean(&buf), next)
    } else if size <= HEAD + TAIL {
        (text::clean(&read_at(&log, 0, size)?), size)
    } else {
        let mut head = read_at(&log, 0, HEAD)?;
        if let Some(cut) = head.iter().rposition(|b| *b == b'\n') {
            head.truncate(cut + 1);
        }
        let mut tail = read_at(&log, size - TAIL, TAIL)?;
        if let Some(cut) = tail.iter().position(|b| *b == b'\n') {
            tail.drain(..=cut);
        }
        let omitted = size - (head.len() + tail.len()) as u64;
        let mut body = text::clean(&head);
        let _ = writeln!(body, "... {omitted} bytes omitted ...");
        body.push_str(&text::clean(&tail));
        (body, size)
    };

    let mut line = format!("job={id} {}", describe(&state, &spec));
    let _ = write!(line, " bytes={size} next_offset={next}");
    if next < size {
        line.push_str(" more=yes");
    }
    let _ = write!(line, " log={}", dir.join("out.log").display());
    let free = util::free_gib();
    if free < LOW_DISK_GIB {
        let _ = write!(line, " warning=disk_free_{free:.1}GiB");
    }
    Ok(format!("{line}\n{body}"))
}

fn describe(state: &State, spec: &Value) -> String {
    let started = spec["started_ms"].as_u64().unwrap_or(0);
    match state {
        State::Running => {
            format!("state=running dur={}", seconds(util::now_ms().saturating_sub(started)))
        }
        State::Lost => "state=lost (supervisor died, exit code unknown)".into(),
        State::Done(s) => {
            let mut out = match (s["exit"].as_i64(), s["signal"].as_i64()) {
                (Some(code), _) => format!("exit={code}"),
                (_, Some(sig)) => format!("signal={sig}"),
                _ => "exit=unknown".into(),
            };
            if let Some(reason) = s["reason"].as_str() {
                let _ = write!(out, " reason={reason}");
            }
            let ended = s["ended_ms"].as_u64().unwrap_or(started);
            let _ = write!(out, " dur={}", seconds(ended.saturating_sub(started)));
            if s["leftover"] == true {
                out.push_str(" leftover=yes");
            }
            out
        }
    }
}

fn seconds(ms: u64) -> String {
    format!("{}.{}s", ms / 1000, ms % 1000 / 100)
}

fn read_at(f: &File, at: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; usize::try_from(len).map_err(|e| e.to_string())?];
    f.read_exact_at(&mut buf, at).map_err(|e| format!("reading log: {e}"))?;
    Ok(buf)
}

fn list_dirs() -> Vec<PathBuf> {
    fs::read_dir(jobs_dir())
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
        .unwrap_or_default()
}

/// Newest first, one line each: enough to tell whether a lost call ran.
pub fn list(limit: usize) -> String {
    let mut jobs: Vec<(u64, PathBuf, Value)> = list_dirs()
        .into_iter()
        .filter_map(|d| {
            let spec = read_json(&d.join("spec.json"))?;
            Some((spec["started_ms"].as_u64()?, d, spec))
        })
        .collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.0));
    let now = util::now_ms();
    let mut out = format!("{} jobs, newest first\n", jobs.len());
    for (started, dir, spec) in jobs.iter().take(limit) {
        let cmd = fs::read(dir.join("cmd")).unwrap_or_default();
        let cmd = text::clean(&cmd[..cmd.len().min(400)]).replace('\n', " ; ");
        let _ = writeln!(
            out,
            "job={} {} started={}_ago cwd={} cmd={}",
            spec["id"].as_str().unwrap_or("?"),
            describe(&state(dir), spec),
            seconds(now.saturating_sub(*started)),
            spec["cwd"].as_str().unwrap_or("?"),
            cmd.chars().take(160).collect::<String>(),
        );
    }
    out
}

pub fn kill(id: &str) -> Result<String, String> {
    let dir = dir_of(id)?;
    if matches!(state(&dir), State::Running) {
        util::write_private(&dir.join("kill"), b"").map_err(|e| e.to_string())?;
        wait(id, Duration::from_secs(8), &AtomicBool::new(false));
    }
    report(id, None)
}

/// Removes finished jobs that are old, then the oldest ones above the size
/// limit. Running jobs are never touched.
pub fn prune() {
    let Ok(_guard) = util::global_lock("jobs.lock") else { return };
    let max_age = util::config_u64("keep_days", 7) * 86_400_000;
    let max_size = util::config_u64("keep_mb", 1024) << 20;
    let now = util::now_ms();
    let mut done: Vec<(u64, u64, PathBuf)> = Vec::new();
    for dir in list_dirs() {
        let ended = match state(&dir) {
            State::Running => continue,
            State::Done(s) => s["ended_ms"].as_u64().unwrap_or(0),
            State::Lost => read_json(&dir.join("spec.json"))
                .and_then(|s| s["started_ms"].as_u64())
                .unwrap_or(0),
        };
        let size = fs::read_dir(&dir)
            .map_or(0, |d| d.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum());
        done.push((ended, size, dir));
    }
    done.sort_by_key(|j| std::cmp::Reverse(j.0));
    let mut total = 0;
    for (ended, size, dir) in done {
        total += size;
        if now.saturating_sub(ended) > max_age || total > max_size {
            let _ = fs::remove_dir_all(dir);
        }
    }
}
