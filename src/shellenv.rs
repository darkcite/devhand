//! GUI applications inherit a bare environment. This captures the real one
//! from the user's login shell, once per server.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

use crate::util;

pub struct ShellEnv {
    pub vars: BTreeMap<String, String>,
    pub captured: bool,
}

const MARK: &[u8] = b"--devhand-env--\0";
const END: &[u8] = b"--devhand-end--\0";
const SCRIPT: &str = r"printf '%s\0' --devhand-env--; /usr/bin/env -0; printf '%s\0' --devhand-end--";

pub fn get() -> &'static ShellEnv {
    static ENV: OnceLock<ShellEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let shell = capture();
        let captured = shell.is_some();
        let mut vars = shell.unwrap_or_else(fallback);
        for key in ["_", "SHLVL", "PWD", "OLDPWD"] {
            vars.remove(key);
        }
        // Nothing may wait for a terminal that does not exist.
        for (key, value) in [
            ("TERM", "dumb"),
            ("PAGER", "cat"),
            ("GIT_PAGER", "cat"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("EDITOR", "false"),
            ("VISUAL", "false"),
            ("CARGO_TERM_PROGRESS_WHEN", "never"),
        ] {
            vars.insert(key.into(), value.into());
        }
        ShellEnv { vars, captured }
    })
}

fn capture() -> Option<BTreeMap<String, String>> {
    let mut child = Command::new(&util::config().shell)
        .args(["-lic", SCRIPT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Stop at the end mark: a background process started by the user's
        // shell files may hold the pipe open forever.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while !buf.ends_with(END) {
            match out.read(&mut chunk) {
                Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        let _ = tx.send(buf);
    });
    let buf = rx.recv_timeout(Duration::from_secs(5)).ok();
    if buf.is_none() {
        eprintln!("devhand: login shell did not finish in 5 s, using a default PATH");
        let _ = child.kill();
    }
    let _ = child.wait();
    parse(&buf?)
}

fn parse(buf: &[u8]) -> Option<BTreeMap<String, String>> {
    let at = buf.windows(MARK.len()).position(|w| w == MARK)? + MARK.len();
    let vars: BTreeMap<String, String> = buf[at..]
        .split(|b| *b == 0)
        .filter_map(|kv| {
            let (k, v) = std::str::from_utf8(kv).ok()?.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect();
    vars.contains_key("PATH").then_some(vars)
}

fn fallback() -> BTreeMap<String, String> {
    let mut vars: BTreeMap<String, String> = std::env::vars().collect();
    let home = util::home();
    let home = home.display();
    let old = vars.get("PATH").cloned().unwrap_or_default();
    vars.insert(
        "PATH".into(),
        format!("{home}/.local/bin:{home}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{old}"),
    );
    vars
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_after_shell_noise() {
        let v = super::parse(b"motd\n--devhand-env--\0PATH=/bin\0A=x\ny\0").unwrap();
        assert_eq!(v["PATH"], "/bin");
        assert_eq!(v["A"], "x\ny");
        assert!(super::parse(b"PATH=/bin\0").is_none());
    }
}
