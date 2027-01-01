//! Many sessions at once, all on the same state directory. None of them may
//! see, delay, change or lose anything that belongs to another.

mod common;

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Server, alive, body, field, scratch};
use serde_json::json;

const SESSIONS: usize = 8;
const ROUNDS: usize = 12;

/// One session's work. Everything it gets back must carry its own mark.
fn session(mut s: Server, home: &Path, n: usize) -> Vec<String> {
    let dir = home.join(format!("project-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    let shared = home.join("shared.txt");
    let mut ids = Vec::new();

    // A long job that has to survive everything the others do.
    let long = s.call(
        "run",
        json!({ "cmd": "echo $MARK $$; sleep 600", "env": { "MARK": format!("long-{n}") }, "wait_ms": 500 }),
    );
    let long = long.unwrap();
    let long_id = field(&long, "job").to_owned();
    assert!(body(&long).starts_with(&format!("long-{n} ")), "{long}");
    let long_pid = body(&long).split_whitespace().nth(1).unwrap().to_owned();

    for round in 0..ROUNDS {
        let mark = format!("s{n}r{round}");
        // Same variable name, same file name, different directory and value.
        let out = s
            .call("run", json!({
                "cmd": "echo $MARK > out; i=0; while [ $i -lt 200 ]; do echo \"$MARK $i\"; i=$((i+1)); done; cat out; pwd; cat; exit $CODE",
                "cwd": dir, "stdin": format!("in-{mark}\n"),
                "env": { "MARK": mark, "CODE": (n + 1).to_string() },
            }))
            .unwrap();
        assert_eq!(field(&out, "exit"), (n + 1).to_string(), "{out}");
        let mut want: String = (0..200).map(|i| format!("{mark} {i}\n")).collect();
        want += &format!("{mark}\n{}\nin-{mark}\n", dir.display());
        assert_eq!(body(&out), want);
        ids.push(field(&out, "job").to_owned());

        // Everyone edits the same file, each its own line: no update may be lost.
        let old =
            if round == 0 { format!("line {n}: -\n") } else { format!("line {n}: s{n}r{}\n", round - 1) };
        s.call("edit", json!({ "files": [{ "path": shared, "ops": [{ "old": old, "new": format!("line {n}: {mark}\n") }] }] }))
            .unwrap();

        // Everyone stops jobs, but only its own.
        let victim = s.call("run", json!({ "cmd": "sleep 600", "wait_ms": 0 })).unwrap();
        let killed = s.call("job_kill", json!({ "id": field(&victim, "job") })).unwrap();
        assert!(killed.contains("reason=killed"), "{killed}");
        ids.push(field(&victim, "job").to_owned());
    }

    assert!(alive(&long_pid), "session {n} lost its long job");
    let out = s.call("job_poll", json!({ "id": long_id, "wait_ms": 0 })).unwrap();
    assert_eq!(field(&out, "state"), "running", "{out}");
    s.call("job_kill", json!({ "id": long_id })).unwrap();
    ids.push(long_id);
    ids
}

#[test]
fn sessions_do_not_interfere() {
    let home = scratch("parallel");
    let lines: String = (0..SESSIONS).map(|n| format!("line {n}: -\n")).collect();
    std::fs::write(home.join("shared.txt"), lines).unwrap();

    // More servers come, crash and leave while the sessions work.
    let done = std::sync::atomic::AtomicBool::new(false);
    let ids: Vec<String> = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let mut s = Server::start(&home);
                s.call("run", json!({ "cmd": "sleep 1", "wait_ms": 0 })).unwrap();
                s.call("job_poll", json!({})).unwrap();
                Command::new("kill").args(["-9", &s.child.id().to_string()]).status().unwrap();
            }
        });
        let sessions: Vec<_> = (0..SESSIONS)
            .map(|n| {
                let home = &home;
                scope.spawn(move || session(Server::start(home), home, n))
            })
            .collect();
        let ids = sessions.into_iter().map(|t| t.join()).collect::<Vec<_>>();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        ids.into_iter().flat_map(Result::unwrap).collect()
    });

    assert_eq!(ids.len(), SESSIONS * (2 * ROUNDS + 1));
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len(), "an id was used twice");
    let want: String = (0..SESSIONS).map(|n| format!("line {n}: s{n}r{}\n", ROUNDS - 1)).collect();
    assert_eq!(std::fs::read_to_string(home.join("shared.txt")).unwrap(), want);
}

/// A client may also send the calls of all its sessions through one server.
#[test]
fn sessions_can_share_one_server() {
    let home = scratch("shared");
    let mut s = Server::start(&home);
    // One session waits for a slow job while 40 others want quick answers.
    let slow = s.send("tools/call", json!({ "name": "run", "arguments": { "cmd": "sleep 3; echo slow" } }));
    let start = Instant::now();
    let quick: Vec<u64> = (0..40)
        .map(|n| {
            s.send(
                "tools/call",
                json!({ "name": "run", "arguments": {
                "cmd": "sleep 0.5; echo $MARK", "env": { "MARK": format!("quick-{n}") } } }),
            )
        })
        .collect();
    for (n, id) in quick.into_iter().enumerate() {
        let r = s.receive(id, Duration::from_secs(20)).unwrap();
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(body(text), format!("quick-{n}\n"), "an answer went to the wrong request");
    }
    assert!(start.elapsed() < Duration::from_millis(2900), "held up by the slow job: {:?}", start.elapsed());
    let r = s.receive(slow, Duration::from_secs(10)).unwrap();
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().ends_with("slow\n"));
}
