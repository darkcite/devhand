//! Tool schemas and argument handling.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::{files, job, util};

const DEFAULT_WAIT_MS: u64 = 20_000;
/// Desktop clients have been seen to drop calls after 45 to 60 seconds.
const MAX_WAIT_MS: u64 = 30_000;

pub const INSTRUCTIONS: &str = "Native shell and file access on the user's machine. \
`run` starts a shell command as a job and returns its output, or `state=running` if it needs longer: \
then follow it with `job_poll`. Jobs keep running when a call ends, is cancelled, or the client restarts, \
so after a lost reply call `job_poll` without an id before running anything again. \
No nohup, no timeout tool and no log redirection are needed. \
Only stop jobs you started. Use `read` and `edit` for files rather than heredocs.";

pub fn schemas() -> Value {
    let wait = json!({ "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS,
        "description": "How long to wait for the job to end before returning. Default 20000." });
    json!([
        {
            "name": "run",
            "description": "Run a shell command as the user, natively. Returns `exit=N` and the output, or `state=running` with a job id. Long output is shortened to its start and end; the full log stays on disk. stdin is empty unless given, and there is no terminal.",
            "inputSchema": { "type": "object", "additionalProperties": false, "required": ["cmd"], "properties": {
                "cmd": { "type": "string", "description": "Shell script text, may span several lines." },
                "cwd": { "type": "string", "description": "Absolute path or ~/... Default: home." },
                "wait_ms": wait,
                "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Extra environment variables." },
                "stdin": { "type": "string" },
                "max_runtime_s": { "type": "integer", "minimum": 1, "description": "Stop the job after this many seconds. Default: no limit." }
            } },
            "annotations": { "title": "Run command", "readOnlyHint": false, "destructiveHint": true, "openWorldHint": true }
        },
        {
            "name": "job_poll",
            "description": "Status and output of a job. With `offset` (use the last next_offset) returns only newer output. Without `id` lists recent jobs of all sessions.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {
                "id": { "type": "string" },
                "offset": { "type": "integer", "minimum": 0, "description": "Byte position in the log." },
                "wait_ms": wait
            } },
            "annotations": { "title": "Follow job", "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "job_kill",
            "description": "Stop a job and everything it started: SIGTERM, then SIGKILL after 3 seconds. Use only on jobs you started.",
            "inputSchema": { "type": "object", "additionalProperties": false, "required": ["id"], "properties": {
                "id": { "type": "string" }
            } },
            "annotations": { "title": "Stop job", "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false }
        },
        {
            "name": "read",
            "description": "Read text files with line numbers. Each file comes with `rev`, its SHA-256.",
            "inputSchema": { "type": "object", "additionalProperties": false, "required": ["files"], "properties": {
                "files": { "type": "array", "minItems": 1, "items": { "type": "object", "additionalProperties": false, "required": ["path"], "properties": {
                    "path": { "type": "string", "description": "Absolute path or ~/..." },
                    "start": { "type": "integer", "minimum": 1, "description": "First line. Default 1." },
                    "count": { "type": "integer", "minimum": 1, "description": "Number of lines. Default 2000." }
                } } }
            } },
            "annotations": { "title": "Read files", "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "edit",
            "description": "Change or create text files. All files are checked first; if one check fails, nothing is written. `ops` replaces exact text that must occur once (or set `all`). `content` writes a whole file; replacing an existing one needs its current `rev`. Returns the new SHA-256 of each file.",
            "inputSchema": { "type": "object", "additionalProperties": false, "required": ["files"], "properties": {
                "files": { "type": "array", "minItems": 1, "items": { "type": "object", "additionalProperties": false, "required": ["path"], "properties": {
                    "path": { "type": "string", "description": "Absolute path or ~/..." },
                    "rev": { "type": "string", "description": "Expected SHA-256 of the current file, at least 12 characters." },
                    "ops": { "type": "array", "minItems": 1, "items": { "type": "object", "additionalProperties": false, "required": ["old", "new"], "properties": {
                        "old": { "type": "string" }, "new": { "type": "string" }, "all": { "type": "boolean" }
                    } } },
                    "content": { "type": "string" }
                } } }
            } },
            "annotations": { "title": "Edit files", "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false }
        }
    ])
}

/// `None` if there is no such tool.
pub fn call(name: &str, args: &Value, cancelled: &AtomicBool) -> Option<Result<String, String>> {
    let empty = Map::new();
    let args = args.as_object().unwrap_or(&empty);
    Some(match name {
        "run" => run(args, cancelled),
        "job_poll" => job_poll(args, cancelled),
        "job_kill" => only(args, &["id"]).and_then(|()| job::kill(text(args, "id")?)),
        "read" => list(args).and_then(|f| files::read(f)),
        "edit" => list(args).and_then(|f| files::edit(f)),
        _ => return None,
    })
}

fn run(args: &Map<String, Value>, cancelled: &AtomicBool) -> Result<String, String> {
    only(args, &["cmd", "cwd", "wait_ms", "env", "stdin", "max_runtime_s"])?;
    let wait = wait_time(args)?;
    let mut env = BTreeMap::new();
    if let Some(map) = args.get("env") {
        for (k, v) in map.as_object().ok_or("env must be an object")? {
            let v = v.as_str().ok_or_else(|| format!("env {k} must be a string"))?;
            if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
                return Err(format!("env {k:?} is not a valid variable"));
            }
            env.insert(k.clone(), v.to_owned());
        }
    }
    let id = job::start(&job::RunArgs {
        cmd: text(args, "cmd")?.to_owned(),
        cwd: match args.get("cwd") {
            Some(_) => util::absolute(text(args, "cwd")?)?,
            None => util::home(),
        },
        env,
        stdin: args.get("stdin").map(|_| text(args, "stdin").map(str::to_owned)).transpose()?,
        max_runtime_s: number(args, "max_runtime_s")?,
    })?;
    job::wait(&id, wait, cancelled);
    job::report(&id, None)
}

fn job_poll(args: &Map<String, Value>, cancelled: &AtomicBool) -> Result<String, String> {
    only(args, &["id", "offset", "wait_ms"])?;
    if !args.contains_key("id") {
        return Ok(job::list(20));
    }
    let id = text(args, "id")?;
    job::dir_of(id)?;
    job::wait(id, wait_time(args)?, cancelled);
    job::report(id, number(args, "offset")?)
}

fn wait_time(args: &Map<String, Value>) -> Result<Duration, String> {
    let ms = number(args, "wait_ms")?.unwrap_or(DEFAULT_WAIT_MS);
    Ok(Duration::from_millis(ms.min(MAX_WAIT_MS)))
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("{key} must be a string"))
}

fn number(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    args.get(key)
        .map(|v| v.as_u64().ok_or_else(|| format!("{key} must be a non-negative integer")))
        .transpose()
}

fn list(args: &Map<String, Value>) -> Result<&Vec<Value>, String> {
    only(args, &["files"])?;
    args.get("files").and_then(Value::as_array).ok_or_else(|| "files must be an array".into())
}

/// A misspelt argument must fail, not be ignored.
fn only(args: &Map<String, Value>, known: &[&str]) -> Result<(), String> {
    match args.keys().find(|k| !known.contains(&k.as_str())) {
        Some(k) => Err(format!("unknown argument {k}; known: {}", known.join(", "))),
        None => Ok(()),
    }
}
