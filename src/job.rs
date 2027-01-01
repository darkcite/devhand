//! Jobs. A job is a directory, so it survives the server and the client:
//!
//! `spec`    what was asked, as `key=value` lines; locked by the supervisor
//!           for as long as it lives
//! `cmd`     the command, run as a script so that its text never shows up in
//!           the process list
//! `out.log` raw stdout and stderr
//! `kill`    created to ask the supervisor to stop the job
//! `status`  written once, when the job has ended, as `key=value` lines

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::text::{self, Lines};
use crate::util::{self, StackPath};
use crate::watch::Watch;
use crate::{json, shellenv};

const HEAD: u64 = 4 << 10;
const TAIL: u64 = 20 << 10;
/// The most log that one reply reads.
pub const WINDOW: usize = (HEAD + TAIL) as usize;
const LOW_DISK_GIB: f64 = 5.0;
const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const ID_LEN: usize = 10;

/// Start time in hundredths of a second, then two random characters, so that
/// names sort by age.
#[derive(Clone, Copy)]
pub struct Id([u8; ID_LEN]);

impl Id {
    fn new() -> std::io::Result<Id> {
        let mut raw = [0u8; 2];
        File::open("/dev/urandom")?.read_exact(&mut raw)?;
        let random = u64::from(raw[0] % 32) << 5 | u64::from(raw[1] % 32);
        let bits = (util::now_ms() / 10) << 10 | random;
        let mut id = [0u8; ID_LEN];
        for (i, c) in id.iter_mut().enumerate() {
            *c = ALPHABET[(bits >> (5 * (ID_LEN - 1 - i)) & 31) as usize];
        }
        Ok(Id(id))
    }

    /// Ids come from the model, so nothing but the alphabet is accepted.
    pub fn parse(s: &str) -> Result<Id, String> {
        match <[u8; ID_LEN]>::try_from(s.as_bytes()) {
            Ok(id) if id.iter().all(|b| ALPHABET.contains(b)) => Ok(Id(id)),
            _ => Err(format!("no such job: {s}")),
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or_default()
    }

    pub fn dir(self) -> StackPath {
        StackPath::new(jobs_dir()).join(self.as_str())
    }
}

pub fn jobs_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| util::root().join("jobs"))
}

pub struct Run<'a, E> {
    pub cmd: &'a str,
    pub cwd: &'a Path,
    pub env: E,
    pub stdin: Option<&'a str>,
    pub max_runtime_s: Option<u64>,
}

/// How a job ended.
#[derive(Clone, Copy)]
pub struct End {
    pub started: u64,
    pub ended: u64,
    pub exit: Option<i32>,
    pub signal: Option<i32>,
    pub reason: Option<Reason>,
    pub leftover: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Killed,
    MaxRuntime,
    LogCap,
    SpawnError,
}

impl Reason {
    const ALL: [Reason; 4] = [Reason::Killed, Reason::MaxRuntime, Reason::LogCap, Reason::SpawnError];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Killed => "killed",
            Reason::MaxRuntime => "max_runtime",
            Reason::LogCap => "log_cap",
            Reason::SpawnError => "spawn_error",
        }
    }
}

#[derive(Clone, Copy)]
pub enum State {
    Running { started: u64 },
    Done(End),
    /// The supervisor died without writing a status (reboot, SIGKILL).
    Lost { started: u64 },
}

fn read_end(dir: &StackPath) -> Option<End> {
    let mut buf = [0u8; 256];
    let s = util::read_small(&dir.join("status"), &mut buf)?;
    let reason = util::value(s, "reason");
    Some(End {
        started: util::number(s, "started")?,
        ended: util::number(s, "ended")?,
        exit: util::number(s, "exit"),
        signal: util::number(s, "signal"),
        reason: Reason::ALL.into_iter().find(|r| reason == Some(r.as_str())),
        leftover: util::value(s, "leftover") == Some("1"),
    })
}

pub fn state(dir: &StackPath) -> Option<State> {
    if let Some(end) = read_end(dir) {
        return Some(State::Done(end));
    }
    let file = File::open(dir.join("spec")).ok()?;
    let mut buf = [0u8; 64];
    let n = file.read_at(&mut buf, 0).ok()?;
    // The first line is the start time.
    let started = std::str::from_utf8(&buf[..n]).ok().and_then(|s| util::number(s, "started"))?;
    if util::is_locked(&file) {
        return Some(State::Running { started });
    }
    // It may have ended between the two checks.
    Some(read_end(dir).map_or(State::Lost { started }, State::Done))
}

/// Starts a job. This is the one call that has to create files and a process,
/// which costs milliseconds; the few small allocations of `Command` do not show.
pub fn start<'a, E>(run: &Run<'a, E>) -> Result<Id, String>
where
    E: Iterator<Item = (&'a str, &'a str)> + Clone,
{
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    if !run.cwd.is_dir() {
        return Err(format!("cwd is not a readable directory: {}", run.cwd.display()));
    }
    let cwd = run.cwd.to_str().filter(|c| !c.contains('\n')).ok_or("cwd must be plain text")?;
    let env = shellenv::get();
    let fail = |e: std::io::Error| format!("cannot create job: {e}");
    let id = loop {
        let id = Id::new().map_err(fail)?;
        match fs::DirBuilder::new().mode(0o700).create(id.dir()) {
            Ok(()) => break id,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fail(e)),
        }
    };
    let dir = id.dir();
    util::write_private(&dir.join("cmd"), run.cmd.as_bytes()).map_err(fail)?;
    if let Some(input) = run.stdin {
        util::write_private(&dir.join("stdin"), input.as_bytes()).map_err(fail)?;
    }
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(dir.join("out.log"))
        .map_err(fail)?;
    // The lock travels to the supervisor as its stdin. It belongs to the open
    // file, so it stays held until the supervisor exits, however that happens.
    let spec = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("spec"))
        .map_err(fail)?;
    util::flock(&spec, libc::LOCK_EX);
    let config = util::config();
    let max = run.max_runtime_s.unwrap_or(0);
    let text = format!(
        "started={}\nmax_runtime_s={max}\nlog_cap={}\nshell={}\ncwd={cwd}\n",
        util::now_ms(),
        config.log_cap,
        config.shell,
    );
    (&spec).write_all(text.as_bytes()).map_err(fail)?;

    let exe = EXE.get_or_init(|| std::env::current_exe().unwrap_or_else(|_| "devhand".into()));
    // Dropping the handle is fine: `proto::serve` lets the kernel reap.
    Command::new(exe)
        .arg("supervise")
        .arg(&*dir)
        .env_clear()
        .envs(&env.vars)
        .envs(run.env.clone())
        .current_dir("/")
        .stdin(Stdio::from(spec))
        .stdout(Stdio::from(log.try_clone().map_err(fail)?))
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|e| format!("cannot start supervisor: {e}"))?;
    Ok(id)
}

/// Waits until the job ends, the time is up or the call is cancelled.
pub fn wait(id: Id, limit: Duration, cancelled: &AtomicBool) {
    let dir = id.dir();
    let end = Instant::now() + limit;
    if limit.is_zero() || dir.join("status").exists() {
        return;
    }
    let Ok(watch) = Watch::new(&dir) else { return };
    let mut checked = Instant::now();
    while !dir.join("status").exists() && !cancelled.load(Ordering::Relaxed) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        // The cap bounds how late a cancelled call or a dead supervisor is seen.
        watch.wait(left.min(Duration::from_millis(500)));
        if checked.elapsed() > Duration::from_millis(400) {
            checked = Instant::now();
            if !matches!(state(&dir), Some(State::Running { .. })) {
                return;
            }
        }
    }
}

/// COPY: kernel to `window`, at most 24 KiB per reply. Mapping the log instead
/// would crash the server if a job truncates it.
fn part<'w>(log: &File, window: &'w mut [u8], from: u64, len: u64) -> Result<&'w [u8], String> {
    let buf = &mut window[..usize::try_from(len).unwrap_or(0).min(WINDOW)];
    log.read_exact_at(buf, from).map_err(|e| format!("reading log: {e}"))?;
    Ok(buf)
}

/// One header line, then output, as JSON string content. Without `offset`: the
/// start and the end of the log. With `offset`: what follows it, in raw bytes.
pub fn report(out: &mut Vec<u8>, window: &mut [u8], id: Id, offset: Option<u64>) -> Result<(), String> {
    let dir = id.dir();
    // State first: output written before the end is then always included.
    let state = state(&dir).ok_or_else(|| format!("no such job: {}", id.as_str()))?;
    let path = dir.join("out.log");
    let log = File::open(&path).map_err(|e| format!("log of {}: {e}", id.as_str()))?;
    let size = log.metadata().map_err(|e| e.to_string())?.len();

    let header = |out: &mut Vec<u8>, next: u64| {
        let _ = write!(out, "job={} ", id.as_str());
        describe(out, state);
        let _ = write!(out, " bytes={size} next_offset={next}");
        if next < size {
            out.extend_from_slice(b" more=yes");
        }
        out.extend_from_slice(b" log=");
        json::escape(out, path.to_str().unwrap_or_default());
        let free = util::free_gib();
        if free < LOW_DISK_GIB {
            let _ = write!(out, " warning=disk_free_{free:.1}GiB");
        }
        out.extend_from_slice(b"\\n");
    };

    if let Some(from) = offset {
        let from = from.min(size);
        let mut raw = part(&log, window, from, size - from)?;
        if from + (raw.len() as u64) < size || matches!(state, State::Running { .. }) {
            raw = &raw[..raw.len() - text::partial_tail(raw)];
        }
        header(out, from + raw.len() as u64);
        text::clean(out, raw, Lines::Keep);
    } else if size <= HEAD + TAIL {
        header(out, size);
        text::clean(out, part(&log, window, 0, size)?, Lines::Keep);
    } else {
        header(out, size);
        let head = part(&log, window, 0, HEAD)?;
        let head = &head[..head.iter().rposition(|b| *b == b'\n').map_or(head.len(), |i| i + 1)];
        let shown = head.len() as u64;
        text::clean(out, head, Lines::Keep);
        let tail = part(&log, window, size - TAIL, TAIL)?;
        let tail = &tail[tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1)..];
        let _ = write!(out, "... {} bytes omitted ...\\n", size - shown - tail.len() as u64);
        text::clean(out, tail, Lines::Keep);
    }
    Ok(())
}

fn describe(out: &mut Vec<u8>, state: State) {
    let seconds = |ms: u64| (ms / 1000, ms % 1000 / 100);
    let _ = match state {
        State::Running { started } => {
            let (s, t) = seconds(util::now_ms().saturating_sub(started));
            write!(out, "state=running dur={s}.{t}s")
        }
        State::Lost { .. } => write!(out, "state=lost (supervisor died, exit code unknown)"),
        State::Done(end) => {
            let _ = match (end.exit, end.signal) {
                (Some(code), _) => write!(out, "exit={code}"),
                (_, Some(signal)) => write!(out, "signal={signal}"),
                _ => write!(out, "exit=unknown"),
            };
            if let Some(reason) = end.reason {
                let _ = write!(out, " reason={}", reason.as_str());
            }
            let (s, t) = seconds(end.ended.saturating_sub(end.started));
            let leftover = if end.leftover { " leftover=yes" } else { "" };
            write!(out, " dur={s}.{t}s{leftover}")
        }
    };
}

/// All job ids, newest first.
fn newest_first() -> Vec<Id> {
    let mut ids: Vec<Id> = fs::read_dir(jobs_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Id::parse(e.file_name().to_str()?).ok())
        .collect();
    ids.sort_unstable_by_key(|id| std::cmp::Reverse(id.0));
    ids
}

/// The start of a job's command, on one line, as JSON string content.
fn command_line(out: &mut Vec<u8>, dir: &StackPath) {
    let mut buf = [0u8; 160];
    let n = File::open(dir.join("cmd")).and_then(|f| f.read_at(&mut buf, 0)).unwrap_or(0);
    let raw = &buf[..n - text::partial_tail(&buf[..n])];
    text::clean(out, raw.trim_ascii(), Lines::Join);
}

fn cwd(out: &mut Vec<u8>, dir: &StackPath) {
    let mut buf = [0u8; 2048];
    let spec = util::read_small(&dir.join("spec"), &mut buf).unwrap_or_default();
    json::escape(out, util::value(spec, "cwd").unwrap_or("?"));
}

/// The newest jobs, one line each: enough to tell whether a lost call ran.
pub fn list(out: &mut Vec<u8>, limit: usize) {
    let ids = newest_first();
    let now = util::now_ms();
    let _ = write!(out, "{} jobs, newest first\\n", ids.len());
    for id in ids.iter().take(limit) {
        let dir = id.dir();
        let Some(state) = state(&dir) else { continue };
        let _ = write!(out, "job={} ", id.as_str());
        describe(out, state);
        let (State::Running { started } | State::Lost { started } | State::Done(End { started, .. })) = state;
        let _ = write!(out, " started={}s_ago cwd=", now.saturating_sub(started) / 1000);
        cwd(out, &dir);
        out.extend_from_slice(b" cmd=");
        command_line(out, &dir);
        out.extend_from_slice(b"\\n");
    }
}

/// For `devhand status`: `"running":[...],"finished":[...]`, with all running
/// jobs and the last `limit` finished ones.
pub fn overview(out: &mut Vec<u8>, limit: usize) {
    let (mut running, mut finished) = (Vec::new(), Vec::new());
    let mut count = 0;
    for id in newest_first() {
        let dir = id.dir();
        if count >= limit && dir.join("status").exists() {
            continue;
        }
        let Some(state) = state(&dir) else { continue };
        let (list, started, end) = match state {
            State::Running { started } => (&mut running, started, None),
            State::Lost { started } => (&mut finished, started, None),
            State::Done(end) => (&mut finished, end.started, Some(end)),
        };
        if !matches!(state, State::Running { .. }) {
            count += 1;
        }
        if !list.is_empty() {
            list.push(b',');
        }
        let _ = write!(list, r#"{{"id":"{}","started_ms":{started},"cmd":""#, id.as_str());
        command_line(list, &dir);
        list.extend_from_slice(br#"","cwd":""#);
        cwd(list, &dir);
        list.extend_from_slice(br#"","log":"#);
        json::string(list, dir.join("out.log").to_str().unwrap_or_default());
        if let Some(end) = end {
            let _ = write!(list, r#","ended_ms":{}"#, end.ended);
            if let Some(exit) = end.exit {
                let _ = write!(list, r#","exit":{exit}"#);
            }
            if let Some(signal) = end.signal {
                let _ = write!(list, r#","signal":{signal}"#);
            }
            if let Some(reason) = end.reason {
                let _ = write!(list, r#","reason":"{}""#, reason.as_str());
            }
        }
        let _ = write!(list, r#","lost":{}}}"#, matches!(state, State::Lost { .. }));
    }
    out.extend_from_slice(br#""running":["#);
    out.extend_from_slice(&running);
    out.extend_from_slice(br#"],"finished":["#);
    out.extend_from_slice(&finished);
    out.push(b']');
}

/// Asks the supervisor to stop the job and waits for that.
pub fn kill(id: Id) -> Result<(), String> {
    let dir = id.dir();
    if let Some(State::Running { .. }) = state(&dir) {
        util::write_private(&dir.join("kill"), b"").map_err(|e| e.to_string())?;
        wait(id, Duration::from_secs(8), &AtomicBool::new(false));
    }
    Ok(())
}

/// Removes finished jobs that are old, then the oldest ones above the size
/// limit. Running jobs are never touched.
pub fn prune() {
    let config = util::config();
    let now = util::now_ms();
    let mut total = 0;
    for id in newest_first() {
        let dir = id.dir();
        let Ok(age) = fs::metadata(&dir).and_then(|m| m.modified()) else { continue };
        let age = age.elapsed().unwrap_or_default();
        let ended = match state(&dir) {
            Some(State::Running { .. }) => continue,
            Some(State::Done(end)) => end.ended,
            Some(State::Lost { started }) => started,
            None => 0,
        };
        // A very new directory may belong to a job that is just starting.
        if age < Duration::from_secs(60) && ended == 0 {
            continue;
        }
        total += fs::read_dir(&dir)
            .map_or(0, |d| d.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum());
        if now.saturating_sub(ended) > config.keep_ms || total > config.keep_bytes {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
