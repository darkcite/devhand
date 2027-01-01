//! JSON-RPC 2.0 over stdio, one message per line, for the handshake-based MCP
//! revisions. Clients that prefer a newer revision probe first and fall back
//! when they get "method not found".
//!
//! A fixed set of workers takes turns reading. The one that reads a request
//! also answers it, in its own buffers: no hand-over, no thread per call, and
//! no allocation once the buffers exist.

use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::json::{self, Doc, Val};
use crate::{job, presence, shellenv, tools};

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Calls that can wait at the same time, across all sessions of a client.
const WORKERS: usize = 64;
/// Starting sizes. Pages that are never used cost no memory.
const INPUT: usize = 64 << 10;
const OUTPUT: usize = 512 << 10;
const SCRATCH: usize = 1 << 20;
const NODES: usize = 1024;
/// A buffer that one huge request made bigger than this is given back.
const KEEP: usize = 4 << 20;

/// What a worker shares with the others, on its own cache lines.
#[repr(align(128))]
struct Slot {
    /// Hash of the request being answered; 0 if none.
    request: AtomicU64,
    cancelled: AtomicBool,
}

static SLOTS: [Slot; WORKERS] =
    [const { Slot { request: AtomicU64::new(0), cancelled: AtomicBool::new(false) } }; WORKERS];
static BUSY: AtomicUsize = AtomicUsize::new(0);

/// Held by the worker whose turn it is to read. Contains what arrived after
/// the end of the last request.
static TURN: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// Replies must not be interleaved.
static STDOUT: Mutex<()> = Mutex::new(());

/// Runs until stdin closes. Jobs are separate processes and continue.
pub fn serve() -> i32 {
    // Finished supervisors need no `wait`. The flag does not pass to children.
    // SAFETY: `action` is plain old data and keeps the default handler.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        action.sa_flags = libc::SA_NOCLDWAIT;
        libc::sigaction(libc::SIGCHLD, &raw const action, std::ptr::null_mut());
    }
    TURN.lock().unwrap_or_else(PoisonError::into_inner).reserve(INPUT);
    for slot in &SLOTS[1..] {
        let worker = std::thread::Builder::new().stack_size(256 << 10);
        if let Err(e) = worker.spawn(move || Worker::new(slot).work()) {
            eprintln!("devhand: cannot start a worker: {e}");
        }
    }
    Worker::new(&SLOTS[0]).work();
    0
}

struct Worker {
    slot: &'static Slot,
    /// The id of the current request, as JSON.
    id: Vec<u8>,
    input: Vec<u8>,
    doc: Doc,
    out: Vec<u8>,
    scratch: Vec<u8>,
}

impl Worker {
    fn new(slot: &'static Slot) -> Worker {
        Worker {
            slot,
            id: Vec::with_capacity(64),
            input: Vec::with_capacity(INPUT),
            doc: Doc::new(NODES),
            out: Vec::with_capacity(OUTPUT),
            scratch: Vec::with_capacity(SCRATCH),
        }
    }

    fn work(&mut self) {
        loop {
            let more = {
                let mut rest = TURN.lock().unwrap_or_else(PoisonError::into_inner);
                let more = read_line(&mut rest, &mut self.input);
                // Before the next worker reads: it must see that this one is taken.
                BUSY.fetch_add(1, Ordering::Relaxed);
                more
            };
            if !more {
                // Input may come from a file: let quick answers still go out.
                for _ in 0..100 {
                    if BUSY.load(Ordering::Relaxed) <= 1 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                std::process::exit(0);
            }
            // A bug in one call must not take down the sessions of everyone else.
            if std::panic::catch_unwind(AssertUnwindSafe(|| self.answer())).is_err() {
                self.slot.request.store(0, Ordering::Release);
                self.out.clear();
                self.out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
                self.out.extend_from_slice(&self.id);
                self.out.extend_from_slice(br#","error":{"code":-32603,"message":"internal error"}}"#);
                self.out.push(b'\n');
                send(&self.out);
            }
            BUSY.fetch_sub(1, Ordering::Relaxed);
            for buf in [&mut self.input, &mut self.out, &mut self.scratch] {
                if buf.capacity() > KEEP {
                    *buf = Vec::with_capacity(SCRATCH);
                }
            }
        }
    }

    fn answer(&mut self) {
        self.out.clear();
        if self.input.trim_ascii().is_empty() {
            return;
        }
        let out = &mut self.out;
        let msg = match self.doc.parse(&mut self.input) {
            Ok(msg) => msg,
            Err(at) => {
                error(out, None, -32700, &format!("parse error at byte {at}"));
                return send(out);
            }
        };
        let id = msg.get("id").filter(|i| !i.is_null());
        let params = msg.get("params");
        let param = |key| params.and_then(|p: Val| p.get(key));
        let Some(method) = msg.get("method").and_then(Val::str) else {
            // Responses to requests we never send are ignored.
            if msg.get("result").is_none() && msg.get("error").is_none() {
                error(out, id, -32600, "invalid request");
                send(out);
            }
            return;
        };
        let Some(id) = id else {
            if method == "notifications/cancelled"
                && let Some(request) = param("requestId")
            {
                cancel(request.id_hash());
            }
            return;
        };
        self.id.clear();
        id.write_id(&mut self.id);
        match method {
            #[cfg(feature = "count-alloc")]
            "devhand/allocations" => result(out, id, &crate::count::total().to_string()),
            "ping" => result(out, id, "{}"),
            "tools/list" => result(out, id, tools::schemas()),
            "initialize" => {
                let asked = param("protocolVersion").and_then(Val::str).unwrap_or_default();
                let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
                begin(out, id);
                let _ = write!(
                    out,
                    r#""result":{{"protocolVersion":"{version}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"devhand","version":"{}"}},"instructions":"#,
                    env!("CARGO_PKG_VERSION")
                );
                json::string(out, tools::INSTRUCTIONS);
                out.extend_from_slice(b"}}\n");
                send(out);
                prepare(param("clientInfo").and_then(|c| c.get("name")).and_then(Val::str));
                return;
            }
            "tools/call" => {
                let name = param("name").and_then(Val::str).unwrap_or_default();
                self.slot.cancelled.store(false, Ordering::Relaxed);
                self.slot.request.store(id.id_hash(), Ordering::Release);
                let known = call(
                    out,
                    &mut self.scratch,
                    self.slot,
                    id,
                    name,
                    param("arguments").unwrap_or(json::EMPTY),
                );
                self.slot.request.store(0, Ordering::Release);
                if !known {
                    error(out, Some(id), -32602, &format!("unknown tool: {name}"));
                }
                if !self.slot.cancelled.load(Ordering::Relaxed) {
                    send(out);
                }
                return presence::touch();
            }
            _ => error(out, Some(id), -32601, &format!("method not found: {method}")),
        }
        send(out);
    }
}

/// Writes the whole reply of a tool call. False if there is no such tool.
fn call(out: &mut Vec<u8>, scratch: &mut Vec<u8>, slot: &Slot, id: Val, name: &str, args: Val) -> bool {
    begin(out, id);
    out.extend_from_slice(br#""result":{"content":[{"type":"text","text":""#);
    let start = out.len();
    scratch.resize(scratch.len().max(job::WINDOW), 0);
    let mut c = tools::Call {
        out,
        scratch,
        cancelled: &slot.cancelled,
        may_wait: BUSY.load(Ordering::Relaxed) < WORKERS,
    };
    let Some(outcome) = tools::call(name, args, &mut c) else { return false };
    let failed = outcome.is_err();
    if let Err(e) = outcome {
        out.truncate(start);
        json::escape(out, &e);
    }
    let _ = writeln!(out, r#""}}],"isError":{failed}}}}}"#);
    true
}

/// Slow or blocking work starts only after the handshake is answered.
fn prepare(client: Option<&str>) {
    let client = client.unwrap_or("unknown").to_owned();
    std::thread::spawn(move || {
        presence::announce(&client);
        shellenv::get();
        job::prune();
    });
}

fn cancel(request: u64) {
    for slot in &SLOTS {
        if slot.request.load(Ordering::Acquire) == request {
            slot.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

/// Reads one line into `input`, straight from the kernel. False at the end.
fn read_line(rest: &mut Vec<u8>, input: &mut Vec<u8>) -> bool {
    input.clear();
    // COPY: only bytes that arrived together with the previous request;
    // normally none, because clients wait or write one request at a time.
    input.extend_from_slice(rest);
    rest.clear();
    let mut seen = 0;
    loop {
        if let Some(i) = input[seen..].iter().position(|b| *b == b'\n') {
            let end = seen + i + 1;
            rest.extend_from_slice(&input[end..]);
            input.truncate(end);
            return true;
        }
        seen = input.len();
        if input.capacity() - seen < 4096 {
            input.reserve(input.capacity());
        }
        let room = input.spare_capacity_mut();
        // SAFETY: the kernel writes at most `room.len()` bytes into `room`,
        // and exactly that many are then marked as initialised.
        let n = unsafe { libc::read(0, room.as_mut_ptr().cast(), room.len()) };
        match usize::try_from(n) {
            Ok(0) => return false,
            // SAFETY: see above.
            Ok(n) => unsafe { input.set_len(seen + n) },
            Err(_) if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

fn begin(out: &mut Vec<u8>, id: Val) {
    out.clear();
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    id.write_id(out);
    out.push(b',');
}

fn result(out: &mut Vec<u8>, id: Val, json: &str) {
    begin(out, id);
    out.extend_from_slice(br#""result":"#);
    out.extend_from_slice(json.trim_ascii_end().as_bytes());
    out.extend_from_slice(b"}\n");
}

#[cold]
fn error(out: &mut Vec<u8>, id: Option<Val>, code: i32, message: &str) {
    match id {
        Some(id) => begin(out, id),
        None => {
            out.clear();
            out.extend_from_slice(br#"{"jsonrpc":"2.0","id":null,"#);
        }
    }
    let _ = write!(out, r#""error":{{"code":{code},"message":"#);
    json::string(out, message);
    out.extend_from_slice(b"}}\n");
}

/// Writes the reply to stdout without another copy.
fn send(out: &[u8]) {
    let _turn = STDOUT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut left = out;
    while !left.is_empty() {
        // SAFETY: `left` is a valid, initialised slice.
        let n = unsafe { libc::write(1, left.as_ptr().cast(), left.len()) };
        match usize::try_from(n) {
            Ok(n) => left = &left[n..],
            Err(_) if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => std::process::exit(0),
        }
    }
}
