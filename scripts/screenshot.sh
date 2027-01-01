#!/bin/zsh
# Redraws docs/menubar-*.png from a throwaway state directory with made-up jobs.
set -euo pipefail

root=${0:A:h:h}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export DEVHAND_HOME=$tmp/state DEVHAND_BIN=${CARGO_TARGET_DIR:-$root/target}/release/devhand

cargo build --release --manifest-path "$root/Cargo.toml"
xcrun swiftc -O -swift-version 5 -parse-as-library -target "$(uname -m)-apple-macos14" \
  "$root/menubar/DevhandMenu.swift" -o "$tmp/menu"

# Stand-ins for the real tools: same names, scripted results.
mkdir -p "$tmp/bin" "$tmp/my-project" "$tmp/website"
print '#!/bin/sh\ncase "$1" in clippy) exit 101;; bench|test) exec sleep 30;; esac' > "$tmp/bin/cargo"
print '#!/bin/sh\ncase "$2" in dev) exec sleep 30;; esac' > "$tmp/bin/npm"
chmod +x "$tmp"/bin/*
# zsh would read ~/.zshenv, which may put the real tools first again.
mkdir -p "$DEVHAND_HOME"
print '{ "shell": "/bin/bash" }' > "$DEVHAND_HOME/config.json"

python3 - "$tmp" "$root/docs" <<'PY'
import json, os, subprocess, sys, time
tmp, docs = sys.argv[1:]
server = subprocess.Popen([os.environ["DEVHAND_BIN"], "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

def request(method, params):
    server.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}) + "\n")
    server.stdin.flush()
    return server.stdout.readline()

def run(cmd, project, wait_ms=5000, **more):
    args = {"cmd": cmd, "cwd": f"{tmp}/{project}", "wait_ms": wait_ms, "env": {"PATH": f"{tmp}/bin:/usr/bin:/bin"}, **more}
    return request("tools/call", {"name": "run", "arguments": args})

request("initialize", {"protocolVersion": "2025-11-25", "clientInfo": {"name": "claude-ai"}})
run("npm run build", "website")
run("cargo fmt --check", "my-project")
run("cargo clippy --all-targets", "my-project")
run("cargo bench", "my-project", max_runtime_s=1)
run("npm run dev", "website", 0)
time.sleep(4)
run("cargo test --workspace", "my-project", 0)
time.sleep(2)
for name, extra in (("light", {}), ("dark", {"DEVHAND_DARK": "1"})):
    subprocess.run([f"{tmp}/menu", "--snapshot", f"{docs}/menubar-{name}.png"], env={**os.environ, **extra}, check=True)
jobs = json.loads(subprocess.run([os.environ["DEVHAND_BIN"], "status"], capture_output=True, text=True).stdout)
for job in jobs["running"]:
    subprocess.run([os.environ["DEVHAND_BIN"], "kill", job["id"]])
server.stdin.close()
server.wait()
PY
echo "Updated docs/menubar-light.png and docs/menubar-dark.png"
