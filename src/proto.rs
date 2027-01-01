//! JSON-RPC 2.0 over stdio, one message per line, for the handshake-based MCP
//! revisions. Clients that prefer a newer revision probe first and fall back
//! when they get "method not found".

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};

use crate::{job, shellenv, tools};

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

type Calls = Mutex<HashMap<String, Arc<AtomicBool>>>;
static CALLS: LazyLock<Calls> = LazyLock::new(Calls::default);

/// Runs until stdin closes. Jobs are separate processes and continue.
pub fn serve() -> i32 {
    let mut input = std::io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return 0,
            Ok(_) => {}
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(msg) => handle(msg),
            Err(e) => error(&Value::Null, -32700, &format!("parse error: {e}")),
        }
    }
}

fn handle(mut msg: Value) {
    let id = msg["id"].take();
    let params = msg["params"].take();
    let Some(method) = msg["method"].as_str() else {
        // Responses to requests we never send are ignored.
        if msg.get("result").is_none() && msg.get("error").is_none() {
            error(&id, -32600, "invalid request");
        }
        return;
    };
    if id.is_null() {
        if method == "notifications/cancelled"
            && let Some(flag) = calls().get(&params["requestId"].to_string())
        {
            flag.store(true, Ordering::Relaxed);
        }
        return;
    }
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            result(&id, &json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "devhand", "version": env!("CARGO_PKG_VERSION") },
                "instructions": tools::INSTRUCTIONS,
            }));
            // Slow or blocking work starts only after the handshake is answered.
            std::thread::spawn(|| {
                shellenv::get();
                job::prune();
            });
        }
        "ping" => result(&id, &json!({})),
        "tools/list" => result(&id, &json!({ "tools": tools::schemas() })),
        "tools/call" => call(id, params),
        _ => error(&id, -32601, &format!("method not found: {method}")),
    }
}

/// Each call gets its own thread, so waiting calls never delay others.
fn call(id: Value, params: Value) {
    let key = id.to_string();
    let cancelled = Arc::new(AtomicBool::new(false));
    calls().insert(key.clone(), Arc::clone(&cancelled));
    let (id2, key2) = (id.clone(), key.clone());
    let spawned = std::thread::Builder::new().spawn(move || {
        let name = params["name"].as_str().unwrap_or_default();
        let outcome = tools::call(name, &params["arguments"], &cancelled);
        calls().remove(&key);
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        match outcome {
            None => error(&id, -32602, &format!("unknown tool: {name}")),
            Some(r) => {
                let failed = r.is_err();
                let text = r.unwrap_or_else(|e| e);
                result(&id, &json!({ "content": [{ "type": "text", "text": text }], "isError": failed }));
            }
        }
    });
    if let Err(e) = spawned {
        calls().remove(&key2);
        error(&id2, -32603, &format!("cannot start thread: {e}"));
    }
}

fn calls() -> std::sync::MutexGuard<'static, HashMap<String, Arc<AtomicBool>>> {
    CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn result(id: &Value, result: &Value) {
    send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn error(id: &Value, code: i32, message: &str) {
    send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }));
}

fn send(msg: &Value) {
    let mut line = msg.to_string();
    line.push('\n');
    let mut out = std::io::stdout().lock();
    if out.write_all(line.as_bytes()).and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}
