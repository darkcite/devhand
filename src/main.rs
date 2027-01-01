//! devhand: a minimal MCP server over stdio.
//!
//! `serve` speaks JSON-RPC to the client. Every command runs under its own
//! `supervise` process, so jobs outlive the server and the client.

mod files;
mod job;
mod proto;
mod shellenv;
mod supervise;
mod text;
mod tools;
mod util;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("serve") => proto::serve(),
        Some("supervise") if args.len() == 2 => supervise::main(std::path::Path::new(&args[1])),
        Some("doctor") => doctor(),
        Some("version" | "--version" | "-V") => {
            println!("devhand {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            eprintln!("usage: devhand serve | doctor | version");
            2
        }
    };
    std::process::exit(code);
}

/// Prints what is needed to diagnose an installation without the client.
fn doctor() -> i32 {
    println!("devhand   {}", env!("CARGO_PKG_VERSION"));
    println!(
        "binary    {}",
        std::env::current_exe().map_or_else(|e| e.to_string(), |p| p.display().to_string())
    );
    println!("state     {}", util::root().display());
    println!("shell     {}", util::shell());
    let env = shellenv::get();
    println!(
        "env       {} variables, captured from login shell: {}",
        env.vars.len(),
        env.captured
    );
    println!("PATH      {}", env.vars.get("PATH").map_or("", String::as_str));
    println!("disk free {:.1} GiB", util::free_gib());
    let docs = util::home().join("Documents");
    match std::fs::read_dir(&docs) {
        Ok(d) => println!("Documents readable, {} entries", d.count()),
        Err(e) => println!("Documents NOT readable: {e}"),
    }
    let args = job::RunArgs {
        cmd: "echo round-trip-ok".into(),
        cwd: util::home(),
        ..Default::default()
    };
    match job::start(&args) {
        Ok(id) => {
            let never = std::sync::atomic::AtomicBool::new(false);
            job::wait(&id, std::time::Duration::from_secs(10), &never);
            println!("job       {}", job::report(&id, None).unwrap_or_else(|e| e));
            0
        }
        Err(e) => {
            println!("job       FAILED: {e}");
            1
        }
    }
}
