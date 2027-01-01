//! Tool descriptions and argument handling. Every function appends its result
//! to the reply as JSON string content.

use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::job::{self, Id};
use crate::json::Val;
use crate::{files, util};

const DEFAULT_WAIT_MS: u64 = 20_000;
/// Desktop clients have been seen to drop calls after 45 to 60 seconds.
const MAX_WAIT_MS: u64 = 30_000;

/// The reply to `tools/list`. A message must be a single line; JSON strings
/// never contain raw line breaks, so joining the lines changes nothing else.
pub fn schemas() -> &'static str {
    static SCHEMAS: OnceLock<String> = OnceLock::new();
    SCHEMAS.get_or_init(|| include_str!("tools.json").lines().map(str::trim_start).collect())
}

pub const INSTRUCTIONS: &str = "Native shell and file access on the user's machine. \
`run` starts a shell command as a job and returns its output, or `state=running` if it needs longer: \
then follow it with `job_poll`. Jobs keep running when a call ends, is cancelled, or the client restarts, \
so after a lost reply call `job_poll` without an id before running anything again. \
No nohup, no timeout tool and no log redirection are needed. \
Only stop jobs you started. Use `read` and `edit` for files rather than heredocs.";

/// What a call may use: buffers that are reused from call to call.
pub struct Call<'a> {
    pub out: &'a mut Vec<u8>,
    /// Log window or file contents; at least `job::WINDOW` long.
    pub scratch: &'a mut Vec<u8>,
    pub cancelled: &'a AtomicBool,
    /// False if nobody is left to read requests while this call waits.
    pub may_wait: bool,
}

/// `None` if there is no such tool.
pub fn call(name: &str, args: Val, c: &mut Call) -> Option<Result<(), String>> {
    Some(match name {
        "run" => run(args, c),
        "job_poll" => job_poll(args, c),
        "job_kill" => job_kill(args, c),
        "read" => list(args).and_then(|f| files::read(c.out, c.scratch, f)),
        "edit" => list(args).and_then(|f| files::edit(c.out, f)),
        _ => return None,
    })
}

fn run(args: Val, c: &mut Call) -> Result<(), String> {
    only(args, &["cmd", "cwd", "wait_ms", "env", "stdin", "max_runtime_s"])?;
    let wait = wait_time(args, c)?;
    let env = args.get("env");
    if env.is_some_and(|e| !e.is_object()) {
        return Err("env must be an object".into());
    }
    for (k, v) in env.iter().flat_map(|e| e.members()) {
        let v = v.str().ok_or_else(|| format!("env {k} must be a string"))?;
        if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
            return Err(format!("env {k:?} is not a valid variable"));
        }
    }
    let cwd = match text(args, "cwd")? {
        Some(path) => util::absolute(path)?,
        None => util::StackPath::new(util::home()),
    };
    let id = job::start(&job::Run {
        cmd: text(args, "cmd")?.ok_or("cmd is missing")?,
        cwd: &cwd,
        env: env.iter().flat_map(|e| e.members()).filter_map(|(k, v)| Some((k, v.str()?))),
        stdin: text(args, "stdin")?,
        max_runtime_s: number(args, "max_runtime_s")?,
    })?;
    job::wait(id, wait, c.cancelled);
    job::report(c.out, c.scratch, id, None)
}

fn job_poll(args: Val, c: &mut Call) -> Result<(), String> {
    only(args, &["id", "offset", "wait_ms"])?;
    let Some(id) = text(args, "id")? else {
        job::list(c.out, 20);
        return Ok(());
    };
    let (id, offset) = (Id::parse(id)?, number(args, "offset")?);
    job::wait(id, wait_time(args, c)?, c.cancelled);
    job::report(c.out, c.scratch, id, offset)
}

fn job_kill(args: Val, c: &mut Call) -> Result<(), String> {
    only(args, &["id"])?;
    let id = Id::parse(text(args, "id")?.ok_or("id is missing")?)?;
    job::kill(id)?;
    job::report(c.out, c.scratch, id, None)
}

fn wait_time(args: Val, c: &Call) -> Result<Duration, String> {
    let ms = number(args, "wait_ms")?.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS);
    Ok(Duration::from_millis(if c.may_wait { ms } else { 0 }))
}

fn text<'a>(args: Val<'a>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v.str().map(Some).ok_or_else(|| format!("{key} must be a string")),
    }
}

fn number(args: Val, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v.u64().map(Some).ok_or_else(|| format!("{key} must be a non-negative integer")),
    }
}

fn list(args: Val) -> Result<Val, String> {
    only(args, &["files"])?;
    args.get("files").filter(|f| f.is_array()).ok_or_else(|| "files must be an array".into())
}

/// A misspelt argument must fail, not be ignored.
fn only(args: Val, known: &[&str]) -> Result<(), String> {
    match args.members().find(|(k, _)| !known.contains(k)) {
        Some((k, _)) => Err(format!("unknown argument {k}; known: {}", known.join(", "))),
        None => Ok(()),
    }
}
