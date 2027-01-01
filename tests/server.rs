//! Drives the real binary over stdio, the way a client does.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<Value>,
    early: HashMap<u64, Value>,
    next: u64,
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devhand-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

impl Server {
    fn start(home: &Path) -> Server {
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

    fn raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.raw(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string());
        id
    }

    fn receive(&mut self, id: u64, limit: Duration) -> Option<Value> {
        let end = Instant::now() + limit;
        loop {
            if let Some(v) = self.early.remove(&id) {
                return Some(v);
            }
            let v = self.replies.recv_timeout(end.saturating_duration_since(Instant::now())).ok()?;
            self.early.insert(v["id"].as_u64().unwrap_or(0), v);
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.receive(id, Duration::from_secs(40)).expect("a reply")
    }

    fn call(&mut self, tool: &str, args: Value) -> Result<String, String> {
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_owned();
        if r["result"]["isError"] == true { Err(text) } else { Ok(text) }
    }

    fn run(&mut self, cmd: &str) -> String {
        self.call("run", json!({ "cmd": cmd })).unwrap()
    }

    fn close(mut self) {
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

fn field<'a>(out: &'a str, key: &str) -> &'a str {
    let line = out.lines().next().unwrap();
    line.split(' ').find_map(|w| w.strip_prefix(key)?.strip_prefix('=')).unwrap_or_else(|| panic!("{key} in {line}"))
}

fn body(out: &str) -> &str {
    out.split_once('\n').unwrap().1
}

fn alive(pid: &str) -> bool {
    let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    !stat.is_empty() && !stat.starts_with('Z')
}

#[test]
fn protocol() {
    let home = scratch("protocol");
    let mut s = Server::start(&home);
    assert_eq!(s.request("ping", json!({}))["result"], json!({}));
    let names: Vec<String> = s.request("tools/list", json!({}))["result"]["tools"]
        .as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect();
    assert_eq!(names, ["run", "job_poll", "job_kill", "read", "edit"]);
    // A modern client probes with this and falls back to `initialize`.
    assert_eq!(s.request("server/discover", json!({}))["error"]["code"], -32601);
    assert_eq!(s.request("tools/call", json!({ "name": "nope" }))["error"]["code"], -32602);
    s.raw("{not json");
    assert_eq!(s.receive(0, Duration::from_secs(5)).unwrap()["error"]["code"], -32700);
    assert!(s.call("run", json!({ "cmd": "true", "waitms": 1 })).unwrap_err().contains("unknown argument"));
    let r = s.request("initialize", json!({ "protocolVersion": "1900-01-01" }));
    assert_eq!(r["result"]["protocolVersion"], "2025-11-25");
    // A client may also write everything at once and close its end.
    s.raw(&(0..50).map(|i| format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"ping\"}}", 900 + i)).collect::<Vec<_>>().join("\n"));
    drop(s.stdin.take());
    for i in 0..50 {
        assert!(s.receive(900 + i, Duration::from_secs(5)).is_some(), "ping {i}");
    }
    assert!(s.child.wait().unwrap().success());
}

#[test]
fn run_basics() {
    let home = scratch("basics");
    let mut s = Server::start(&home);
    let out = s.run("echo out; echo err >&2; exit 3");
    assert_eq!(field(&out, "exit"), "3");
    assert_eq!(body(&out), "out\nerr\n");

    let out = s.call("run", json!({ "cmd": "pwd; echo $X; cat", "cwd": home, "env": { "X": "a b" }, "stdin": "in\n" })).unwrap();
    assert_eq!(body(&out), format!("{}\na b\nin\n", home.display()));
    assert!(s.call("run", json!({ "cmd": "true", "cwd": "/no/such" })).is_err());
    assert!(s.call("run", json!({ "cmd": "true", "cwd": "relative" })).is_err());

    // Nothing waits for a terminal or for input.
    let t = Instant::now();
    assert_eq!(body(&s.run("cat; sudo -k ls /root >/dev/null 2>&1; echo done")), "done\n");
    assert!(t.elapsed() < Duration::from_secs(10));
    assert_eq!(field(&s.run("kill -9 $$"), "signal"), "9");
}

/// The command text must not be visible in the process list: guards based on
/// `pgrep -f` would otherwise match the command itself.
#[test]
fn command_is_not_in_argv() {
    let home = scratch("argv");
    let mut s = Server::start(&home);
    let out = s.run("M=zq; ps -axo args= | grep -c \"${M}marker\" ; : zqmarker");
    // Only grep itself carries the assembled pattern.
    assert_eq!(body(&out).trim(), "1");
}

#[test]
fn long_output_and_offsets() {
    let home = scratch("output");
    let mut s = Server::start(&home);
    let out = s.run("i=0; while [ $i -lt 200000 ]; do echo \"line $i é\"; i=$((i+1)); done");
    assert!(out.len() < 32 << 10, "{}", out.len());
    assert!(out.contains("line 0 é") && out.contains("line 199999 é") && out.contains("bytes omitted"));
    let size: u64 = field(&out, "bytes").parse().unwrap();
    assert_eq!(std::fs::metadata(field(&out, "log")).unwrap().len(), size);

    let out = s.run("i=0; while [ $i -lt 9000 ]; do echo \"ééé $i\"; i=$((i+1)); done");
    let id = field(&out, "job").to_owned();
    let (mut at, mut all) = (0u64, String::new());
    loop {
        let part = s.call("job_poll", json!({ "id": id, "offset": at })).unwrap();
        all.push_str(body(&part));
        at = field(&part, "next_offset").parse().unwrap();
        if !part.lines().next().unwrap().contains("more=yes") { break; }
    }
    assert_eq!(all, (0..9000).map(|i| format!("ééé {i}\n")).collect::<String>());

    let out = s.run("printf '\\033[31mred\\033[0m\\n1%%\\r2%%\\n\\377\\n'; i=0; while [ $i -lt 5000 ]; do printf '\\033'; i=$((i+1)); done");
    assert!(body(&out).starts_with("red\n2%\n\u{fffd}\n") && out.len() < 1000);
}

#[test]
fn waits_are_bounded_and_parallel() {
    let home = scratch("waits");
    let mut s = Server::start(&home);
    let out = s.call("run", json!({ "cmd": "echo a; sleep 3; echo b", "wait_ms": 300 })).unwrap();
    assert_eq!(field(&out, "state"), "running");
    let id = field(&out, "job").to_owned();
    let polls: Vec<u64> = (0..30)
        .map(|_| s.send("tools/call", json!({ "name": "job_poll", "arguments": { "id": id } })))
        .collect();
    let t = Instant::now();
    assert!(body(&s.run("echo quick")).contains("quick"));
    assert!(t.elapsed() < Duration::from_secs(2), "blocked for {:?}", t.elapsed());
    for p in polls {
        let r = s.receive(p, Duration::from_secs(10)).unwrap();
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().ends_with("a\nb\n"));
    }
}

/// With every worker taken, calls still get an answer: they just stop waiting.
#[test]
fn more_calls_than_workers() {
    let home = scratch("crowd");
    let mut s = Server::start(&home);
    let out = s.call("run", json!({ "cmd": "sleep 4; echo b", "wait_ms": 0 })).unwrap();
    let id = field(&out, "job").to_owned();
    let polls: Vec<u64> = (0..100)
        .map(|_| s.send("tools/call", json!({ "name": "job_poll", "arguments": { "id": id } })))
        .collect();
    let t = Instant::now();
    assert!(s.run("echo quick").starts_with("job="));
    assert!(t.elapsed() < Duration::from_secs(3), "blocked for {:?}", t.elapsed());
    for p in polls {
        assert!(s.receive(p, Duration::from_secs(10)).is_some());
    }
}

/// The end of a job is noticed at once, not at the next poll.
#[test]
#[cfg(target_os = "macos")]
fn end_is_noticed_quickly() {
    let home = scratch("latency");
    let mut s = Server::start(&home);
    s.run("true");
    let mut late: Vec<Duration> = (0..9)
        .map(|_| {
            let t = Instant::now();
            s.run("sleep 0.5");
            t.elapsed().saturating_sub(Duration::from_millis(500))
        })
        .collect();
    late.sort();
    assert!(late[4] < Duration::from_millis(40), "{late:?}");
}

#[test]
fn cancelling_a_call_keeps_the_job() {
    let home = scratch("cancel");
    let mut s = Server::start(&home);
    let id = s.send("tools/call", json!({ "name": "run", "arguments": { "cmd": "sleep 2; echo survived" } }));
    std::thread::sleep(Duration::from_millis(700));
    s.raw(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } }).to_string());
    assert!(s.receive(id, Duration::from_secs(3)).is_none());
    let list = s.call("job_poll", json!({})).unwrap();
    let job = list.lines().find(|l| l.contains("echo survived")).expect("listed");
    let job = field(job, "job").to_owned();
    assert_eq!(body(&s.call("job_poll", json!({ "id": job })).unwrap()), "survived\n");
}

#[test]
fn jobs_outlive_the_server() {
    let home = scratch("outlive");
    let mut ids = Vec::new();
    for how in ["eof", "TERM", "KILL"] {
        let mut s = Server::start(&home);
        let out = s.call("run", json!({ "cmd": "sleep 2; echo finished; exit 7", "wait_ms": 0 })).unwrap();
        ids.push(field(&out, "job").to_owned());
        if how == "eof" {
            s.close();
        } else {
            let pid = s.child.id().to_string();
            Command::new("kill").args([&format!("-{how}"), &pid]).status().unwrap();
            s.child.wait().unwrap();
        }
    }
    let mut s = Server::start(&home);
    for id in ids {
        let out = s.call("job_poll", json!({ "id": id })).unwrap();
        assert_eq!(field(&out, "exit"), "7");
        assert_eq!(body(&out), "finished\n");
    }
}

#[test]
fn kill_stops_everything_and_reports() {
    let home = scratch("kill");
    let mut s = Server::start(&home);
    // One child ignores SIGTERM, one sits in its own process group.
    let out = s.call("run", json!({ "wait_ms": 1000, "cmd":
        "sh -c 'trap \"\" TERM; echo $$; while :; do sleep 1; done' & perl -e 'setpgrp(0,0); exec qw(sleep 300)' & echo $!; wait" })).unwrap();
    let pids: Vec<String> = body(&out).lines().map(str::to_owned).collect();
    assert_eq!(pids.len(), 2, "{out}");
    let bystander = s.call("run", json!({ "cmd": "sleep 30", "wait_ms": 0 })).unwrap();
    let out = s.call("job_kill", json!({ "id": field(&out, "job") })).unwrap();
    assert!(out.contains("reason=killed"), "{out}");
    for p in &pids {
        assert!(!alive(p), "{p} survived: {out}");
    }
    let id = field(&bystander, "job").to_owned();
    assert_eq!(field(&s.call("job_poll", json!({ "id": id, "wait_ms": 0 })).unwrap(), "state"), "running");
    s.call("job_kill", json!({ "id": id })).unwrap();

    let out = s.call("run", json!({ "cmd": "sleep 60", "max_runtime_s": 1 })).unwrap();
    assert!(out.contains("reason=max_runtime") && out.contains("signal=15"), "{out}");
    assert!(s.call("job_kill", json!({ "id": "../../x" })).is_err());
}

#[test]
fn background_children_neither_block_nor_die() {
    let home = scratch("children");
    let mut s = Server::start(&home);
    let t = Instant::now();
    let out = s.run("sleep 20 & echo $!");
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(out.contains("leftover=yes"), "{out}");
    let pid = body(&out).trim().to_owned();
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(&pid));
    Command::new("kill").arg(&pid).status().unwrap();
}

#[test]
fn lost_supervisor_is_reported_as_lost() {
    let home = scratch("lost");
    let mut s = Server::start(&home);
    let out = s.call("run", json!({ "cmd": "echo $PPID; sleep 20", "wait_ms": 800 })).unwrap();
    Command::new("kill").args(["-9", body(&out).trim()]).status().unwrap();
    let out = s.call("job_poll", json!({ "id": field(&out, "job") })).unwrap();
    assert_eq!(field(&out, "state"), "lost");
}

#[test]
fn two_servers_share_jobs() {
    let home = scratch("two");
    let (mut a, mut b) = (Server::start(&home), Server::start(&home));
    let out = a.call("run", json!({ "cmd": "sleep 1; echo shared", "wait_ms": 0 })).unwrap();
    let out = b.call("job_poll", json!({ "id": field(&out, "job") })).unwrap();
    assert_eq!(body(&out), "shared\n");
    let f = home.join("n");
    std::fs::write(&f, "0\n").unwrap();
    // Same rev from both: exactly one may win.
    let rev = a.run(&format!("shasum -a 256 {} 2>/dev/null || sha256sum {}", f.display(), f.display()));
    let rev = body(&rev).split(' ').next().unwrap().to_owned();
    let edit = |n: u32| json!({ "name": "edit", "arguments": { "files": [{ "path": f, "rev": rev, "content": format!("{n}\n") }] } });
    let (x, y) = (a.send("tools/call", edit(1)), b.send("tools/call", edit(2)));
    let x = a.receive(x, Duration::from_secs(5)).unwrap()["result"]["isError"] == true;
    let y = b.receive(y, Duration::from_secs(5)).unwrap()["result"]["isError"] == true;
    assert!(x != y);
}

#[test]
fn files_read_and_edit() {
    let home = scratch("files");
    let mut s = Server::start(&home);
    let (a, b) = (home.join("a.txt"), home.join("sub/b.txt"));
    std::fs::write(&a, "one\ntwo\ntwo\n").unwrap();
    Command::new("chmod").arg("755").arg(&a).status().unwrap();

    let out = s.call("read", json!({ "files": [{ "path": a, "start": 2, "count": 1 }, { "path": home.join("none") }] })).unwrap();
    assert!(out.contains("lines 2-2 of 3 ") && out.contains("2\ttwo\n") && out.contains("ERROR"), "{out}");
    let rev = field(&out, "rev").to_owned();

    // All or nothing: the second file fails, so the first stays as it was.
    let bad = s.call("edit", json!({ "files": [
        { "path": a, "ops": [{ "old": "one", "new": "1" }] },
        { "path": b, "ops": [{ "old": "x", "new": "y" }] } ] }));
    assert!(bad.is_err());
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "one\ntwo\ntwo\n");

    assert!(s.call("edit", json!({ "files": [{ "path": a, "ops": [{ "old": "two", "new": "2" }] }] })).unwrap_err().contains("2 times"));
    assert!(s.call("edit", json!({ "files": [{ "path": a, "content": "x" }] })).unwrap_err().contains("exists"));
    assert!(s.call("edit", json!({ "files": [{ "path": a, "rev": "0".repeat(64), "content": "x" }] })).is_err());

    s.call("edit", json!({ "files": [
        { "path": a, "rev": rev, "ops": [{ "old": "two", "new": "2", "all": true }, { "old": "one\n", "new": "" }] },
        { "path": b, "content": "new é\n" } ] })).unwrap();
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "2\n2\n");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "new é\n");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o755);

    // Symlinks are followed, also when they point at something secret.
    std::fs::write(home.join(".env"), "S=1").unwrap();
    std::os::unix::fs::symlink(home.join(".env"), home.join("link")).unwrap();
    std::os::unix::fs::symlink(&a, home.join("good")).unwrap();
    for p in [".env", "link"] {
        assert!(s.call("read", json!({ "files": [{ "path": home.join(p) }] })).unwrap().contains("refused"));
        assert!(s.call("edit", json!({ "files": [{ "path": home.join(p), "ops": [{ "old": "1", "new": "2" }] }] })).is_err());
    }
    s.call("edit", json!({ "files": [{ "path": home.join("good"), "ops": [{ "old": "2\n2", "new": "3" }] }] })).unwrap();
    assert!(home.join("good").is_symlink());
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "3\n");

    // A large request passes through in one piece.
    let big = "0123456789abcdef\n".repeat(1 << 17);
    s.call("edit", json!({ "files": [{ "path": home.join("big"), "content": big }] })).unwrap();
    assert_eq!(std::fs::read_to_string(home.join("big")).unwrap(), big);
}

#[test]
fn old_jobs_are_pruned_and_state_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let home = scratch("prune");
    std::fs::create_dir_all(home.join("state")).unwrap();
    std::fs::write(home.join("state/config.json"), r#"{ "keep_mb": 1, "log_cap_mb": 2 }"#).unwrap();
    let mut s = Server::start(&home);
    let big = s.run("head -c 1500000 /dev/zero | tr '\\0' 'x'");
    let running = s.call("run", json!({ "cmd": "head -c 1500000 /dev/zero; sleep 30", "wait_ms": 500 })).unwrap();
    let dir = Path::new(field(&big, "log")).parent().unwrap();
    for f in ["cmd", "spec", "out.log", "status"] {
        assert_eq!(std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o77, 0, "{f}");
    }
    assert!(s.run("while :; do echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done").contains("reason=log_cap"));
    s.close();
    let mut s = Server::start(&home);
    std::thread::sleep(Duration::from_secs(2));
    assert!(s.call("job_poll", json!({ "id": field(&big, "job") })).is_err());
    assert!(s.call("job_kill", json!({ "id": field(&running, "job") })).unwrap().contains("killed"));
}

#[test]
fn status_shows_servers_and_jobs() {
    let home = scratch("status");
    let devhand = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_devhand"))
            .args(args).env("DEVHAND_HOME", home.join("state")).output().unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    let status = || serde_json::from_str::<Value>(&devhand(&["status"]).1).unwrap();
    assert_eq!(status()["servers"], json!([]));

    let (mut a, b) = (Server::start(&home), Server::start(&home));
    a.run("echo one\nexit 4");
    let out = a.call("run", json!({ "cmd": "sleep 30", "wait_ms": 0 })).unwrap();
    let id = field(&out, "job").to_owned();
    std::thread::sleep(Duration::from_millis(300));
    let s = status();
    assert_eq!(s["servers"].as_array().unwrap().len(), 2);
    assert_eq!(s["servers"][0]["client"], "unknown");
    assert_eq!((&s["running"][0]["id"], &s["running"][0]["cmd"]), (&json!(id), &json!("sleep 30")));
    assert_eq!((&s["finished"][0]["exit"], &s["finished"][0]["cmd"]), (&json!(4), &json!("echo one ; exit 4")));

    assert!(devhand(&["kill", &id]).0);
    assert!(!devhand(&["kill", "nosuchjob"]).0);
    b.close();
    drop(a);
    let s = status();
    assert_eq!((&s["servers"], &s["running"]), (&json!([]), &json!([])));
    assert_eq!(s["finished"][0]["reason"], "killed");
}
