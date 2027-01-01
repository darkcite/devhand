//! A small MCP client that drives the real binary over stdio.
#![allow(dead_code)] // Not every test file uses everything.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub struct Server {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    replies: Receiver<Value>,
    early: HashMap<u64, Value>,
    next: u64,
}

pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devhand-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

impl Server {
    pub fn start(home: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_devhand"))
            .arg("serve")
            .env("DEVHAND_HOME", home.join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).expect("every line is JSON"));
            }
        });
        let stdin = child.stdin.take();
        let mut s = Server { child, stdin, replies, early: HashMap::new(), next: 1 };
        let r = s.request("initialize", json!({ "protocolVersion": "2025-11-25", "capabilities": {} }));
        assert_eq!(r["result"]["protocolVersion"], "2025-11-25");
        s.raw(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string());
        s
    }

    pub fn raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }

    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.raw(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string());
        id
    }

    pub fn receive(&mut self, id: u64, limit: Duration) -> Option<Value> {
        let end = Instant::now() + limit;
        loop {
            if let Some(v) = self.early.remove(&id) {
                return Some(v);
            }
            let v = self.replies.recv_timeout(end.saturating_duration_since(Instant::now())).ok()?;
            self.early.insert(v["id"].as_u64().unwrap_or(0), v);
        }
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.receive(id, Duration::from_secs(40)).expect("a reply")
    }

    pub fn call(&mut self, tool: &str, args: Value) -> Result<String, String> {
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_owned();
        if r["result"]["isError"] == true { Err(text) } else { Ok(text) }
    }

    pub fn run(&mut self, cmd: &str) -> String {
        self.call("run", json!({ "cmd": cmd })).unwrap()
    }

    pub fn close(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn field<'a>(out: &'a str, key: &str) -> &'a str {
    let line = out.lines().next().unwrap();
    line.split(' ')
        .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("{key} in {line}"))
}

pub fn body(out: &str) -> &str {
    out.split_once('\n').unwrap().1
}

pub fn alive(pid: &str) -> bool {
    let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    !stat.is_empty() && !stat.starts_with('Z')
}
