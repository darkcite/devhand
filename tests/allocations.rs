//! The allocation gate: once warm, answering a request must not allocate.
//! Run with `cargo test --release --features count-alloc --test allocations`.
#![cfg(feature = "count-alloc")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[test]
fn steady_state_does_not_allocate() {
    let home = std::env::temp_dir().join(format!("devhand-alloc-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_devhand"))
        .arg("serve")
        .env("DEVHAND_HOME", home.join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0;
    let mut request = |method: &str, params: Value| -> Value {
        id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        stdin.write_all(format!("{line}\n").as_bytes()).unwrap();
        let mut reply = String::new();
        out.read_line(&mut reply).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], id);
        reply["result"].clone()
    };
    let tool = |name: &str, args: Value| json!({ "name": name, "arguments": args });
    let job = |r: &Value| r["content"][0]["text"].as_str().unwrap()[4..14].to_owned();

    request("initialize", json!({ "protocolVersion": "2025-11-25" }));
    let noise = "i=0; while [ $i -lt 900 ]; do printf '\\033[32mline\\033[0m %s \"q\" \\\\ é\\r\\n' $i; i=$((i+1)); done";
    let done = job(&request("tools/call", tool("run", json!({ "cmd": noise }))));
    let live =
        job(&request("tools/call", tool("run", json!({ "cmd": "echo started; sleep 60", "wait_ms": 300 }))));
    let file = home.join("file");
    std::fs::write(&file, "fn main() { \"é\\n\" }\n".repeat(500)).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(1));

    let cases = [
        ("ping", "ping", json!({})),
        ("tools/list", "tools/list", json!({})),
        ("poll finished", "tools/call", tool("job_poll", json!({ "id": done }))),
        ("poll from offset", "tools/call", tool("job_poll", json!({ "id": done, "offset": 1000 }))),
        ("poll running", "tools/call", tool("job_poll", json!({ "id": live, "wait_ms": 1 }))),
        (
            "read",
            "tools/call",
            tool("read", json!({ "files": [{ "path": file, "start": 5, "count": 300 }] })),
        ),
    ];
    let mut failed = false;
    for (name, method, params) in cases {
        // Every worker has to be warm, and they take turns.
        for _ in 0..1000 {
            assert_ne!(request(method, params.clone())["isError"], true, "{name}");
        }
        request("devhand/allocations", json!({}));
        let before = request("devhand/allocations", json!({})).as_u64().unwrap();
        for _ in 0..1000 {
            request(method, params.clone());
        }
        // Reporting the number takes one allocation of its own.
        let count = request("devhand/allocations", json!({})).as_u64().unwrap() - before - 1;
        println!("{name:18} {count} allocations in 1000 calls");
        failed |= count != 0;
    }
    request("tools/call", tool("job_kill", json!({ "id": live })));
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(home);
    assert!(!failed);
}
