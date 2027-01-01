//! devhand: a minimal MCP server over stdio.
//!
//! `serve` speaks JSON-RPC to the client. Every command runs under its own
//! `supervise` process, so jobs outlive the server and the client.

use std::io::Write;

#[cfg(feature = "count-alloc")]
mod count;
mod files;
mod job;
mod json;
mod presence;
mod proto;
mod shellenv;
mod supervise;
mod text;
mod tools;
mod util;
mod watch;

const HELP: &str = "\
devhand: a durable shell and safe file edits for AI assistants, over MCP

usage: devhand <command>

  serve         speak MCP over stdin and stdout; your MCP client runs this
  status        print connected clients and jobs as JSON
  kill <job>    stop a job and everything it started
  doctor        check this installation and print what devhand sees
  version       print the version

Jobs and settings live in ~/.devhand (or $DEVHAND_HOME).
Documentation: https://github.com/darkcite/devhand
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("serve") => proto::serve(),
        Some("supervise") if args.len() == 2 => supervise::main(std::path::Path::new(&args[1])),
        Some("doctor") => doctor(),
        Some("status") => {
            println!("{}", status());
            0
        }
        Some("kill") if args.len() == 2 => match job::Id::parse(&args[1]).and_then(job::kill) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("version" | "--version" | "-V") => {
            println!("devhand {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("help" | "--help" | "-h") | None => {
            print!("{HELP}");
            0
        }
        Some(other) => {
            eprintln!("devhand: unknown or incomplete command: {other}\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}

/// Machine-readable overview, used by the menu bar app.
fn status() -> String {
    let mut out = Vec::new();
    let _ = write!(
        out,
        r#"{{"version":"{}","free_gib":{:.1},"jobs_dir":"#,
        env!("CARGO_PKG_VERSION"),
        util::free_gib()
    );
    json::string(&mut out, &job::jobs_dir().to_string_lossy());
    out.extend_from_slice(br#","servers":"#);
    presence::list(&mut out);
    out.push(b',');
    job::overview(&mut out, 12);
    out.push(b'}');
    String::from_utf8_lossy(&out).into_owned()
}

/// Prints what is needed to diagnose an installation without the client.
fn doctor() -> i32 {
    println!("devhand   {}", env!("CARGO_PKG_VERSION"));
    println!(
        "binary    {}",
        std::env::current_exe().map_or_else(|e| e.to_string(), |p| p.display().to_string())
    );
    println!("state     {}", util::root().display());
    println!("shell     {}", util::config().shell);
    let env = shellenv::get();
    println!("env       {} variables, captured from login shell: {}", env.vars.len(), env.captured);
    println!("PATH      {}", env.vars.get("PATH").map_or("", String::as_str));
    println!("disk free {:.1} GiB", util::free_gib());
    let docs = util::home().join("Documents");
    match std::fs::read_dir(&docs) {
        Ok(d) => println!("Documents readable, {} entries", d.count()),
        Err(e) => println!("Documents NOT readable: {e}"),
    }
    let run = job::Run {
        cmd: "echo round-trip-ok",
        cwd: util::home(),
        env: std::iter::empty(),
        stdin: None,
        max_runtime_s: None,
    };
    let result = job::start(&run).and_then(|id| {
        job::wait(id, std::time::Duration::from_secs(10), &std::sync::atomic::AtomicBool::new(false));
        std::fs::read_to_string(id.dir().join("out.log")).map_err(|e| e.to_string())
    });
    match result {
        Ok(text) => println!("job       {}", text.trim_end()),
        Err(e) => {
            println!("job       FAILED: {e}");
            return 1;
        }
    }
    0
}
