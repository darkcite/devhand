# devhand

[![CI](https://github.com/darkcite/devhand/actions/workflows/ci.yml/badge.svg)](https://github.com/darkcite/devhand/actions/workflows/ci.yml)

**Lets an AI assistant run commands and edit files on your Mac, without losing work when a call times out.**

devhand is a small [MCP](https://modelcontextprotocol.io) server. You connect it to Claude Desktop, Claude Code
or another MCP client, and the assistant gets a real macOS shell: your tools, your `PATH`, your logins. It is one
Rust binary with no runtime to install.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/menubar-dark.png">
  <img src="docs/menubar-light.png" width="360" alt="The devhand menu bar panel: connected client, two running jobs with stop buttons, and recent results">
</picture>

> [!WARNING]
> devhand gives the assistant a full shell with your rights. There is no sandbox. Read [Security](#security)
> before you install it.

## Why

Most shell tools for assistants run a command inside the call. Desktop clients give up on a call after about a
minute, so a long build is lost, or worse, keeps running while the assistant starts it again.

In devhand every command is a **job** that lives outside the call:

- **Nothing is lost.** A job continues when the call times out, the client restarts or the server crashes. Any
  later session can pick up its output and exit code.
- **Nothing hangs.** Every call returns within 30 seconds. There is no terminal, so nothing can wait for a
  password or an editor, and a background process cannot block the reply.
- **Sessions do not get in each other's way.** Many can work at the same time. Edits to the same file are
  applied one after the other, and an outdated edit is refused.
- **Long output stays readable.** The assistant gets the start and the end, the full log stays on disk.
- **It is light.** About 7 MB of memory and 1 ms on top of starting a shell.

## Install

You need macOS 14 or later, [Rust](https://rustup.rs) 1.88 or later and the Xcode command line tools
(`xcode-select --install`).

```sh
git clone https://github.com/darkcite/devhand.git
cd devhand
scripts/install.sh
```

The script builds devhand, installs it as `~/Applications/devhand.app` and prints the lines for your client:

**Claude Desktop.** Add devhand to `~/Library/Application Support/Claude/claude_desktop_config.json`, then quit
and reopen Claude:

```json
{
  "mcpServers": {
    "devhand": {
      "command": "/Users/YOU/Applications/devhand.app/Contents/MacOS/devhand",
      "args": ["serve"]
    }
  }
}
```

**Claude Code:**

```sh
claude mcp add --scope user devhand -- ~/Applications/devhand.app/Contents/MacOS/devhand serve
```

**Other clients** need the same command with the argument `serve`, over stdio.

The first time a command touches `~/Documents`, `~/Desktop` or `~/Downloads`, macOS asks whether devhand may.

**Menu bar icon (optional).** `scripts/install-menubar.sh` adds the panel shown above. It lists connected clients,
running jobs with a stop button and recent results. Click a job to open its log.

**Update:** `git pull`, then run the same scripts again. **Remove:** `scripts/uninstall.sh`.

## Use

Ask your assistant as usual: "run the tests", "why does this build fail?". It has five tools:

| Tool | What it does |
|---|---|
| `run` | Runs a shell command. Returns the exit code and output, or a job id if it needs longer. |
| `job_poll` | Follows a job, or lists recent jobs. |
| `job_kill` | Stops a job and everything it started. |
| `read` | Reads text files with line numbers. |
| `edit` | Replaces exact text or writes whole files, several at once. If one check fails, nothing is written. |

A command that finishes in time:

```text
run  {"cmd": "cargo test", "cwd": "~/code/my-project"}

job=57gvaqq3gr exit=0 dur=6.2s bytes=1843 next_offset=1843 log=/Users/you/.devhand/jobs/57gvaqq3gr/out.log
running 24 tests
...
```

A command that needs longer. The first call returns, the job goes on:

```text
run  {"cmd": "cargo bench", "cwd": "~/code/my-project"}

job=57gvaqr5pe state=running dur=20.0s bytes=512 next_offset=512 log=...

job_poll  {"id": "57gvaqr5pe", "offset": 512}

job=57gvaqr5pe exit=0 dur=38.4s bytes=2210 next_offset=2210 log=...
```

On the command line, `devhand doctor` checks the installation and `devhand status` prints clients and jobs as JSON.

## Security

**`run` can do anything you can do in a terminal**: delete files, use your logged-in tools, send data over the
network. An assistant also reads text written by others, such as web pages and issues, and can be misled by it.

- Use devhand only with a client and a model you would let type into your terminal.
- Use your client's permission settings. `read` and `job_poll` only read. `run`, `edit` and `job_kill` change things.
- `read` and `edit` refuse paths that usually hold secrets: `.env`, `~/.ssh`, `~/.aws`, key files. This prevents
  accidents. It is not a barrier, because `run` can still read them.
- Commands and their output are stored in `~/.devhand`, readable only by you, and deleted after 7 days.
- devhand itself never uses the network.

Found a vulnerability? Please
[report it privately](https://github.com/darkcite/devhand/security/advisories/new) instead of opening an issue.

## Settings

Optional. Create `~/.devhand/config.json`, then restart your client:

| Key | Default | Meaning |
|---|---|---|
| `shell` | your login shell | Path to zsh or bash |
| `deny` | `[]` | More file or folder names that `read` and `edit` refuse. `*` matches anything |
| `log_cap_mb` | `256` | Stop a job when its log grows beyond this |
| `keep_days` | `7` | Delete finished jobs after this many days |
| `keep_mb` | `1024` | Delete the oldest finished jobs above this total size |

```json
{ "deny": ["*.sqlite", "private"], "keep_days": 3 }
```

## Good to know

- **Several sessions, one Mac.** devhand keeps sessions apart, but your projects are shared. Two sessions building
  the same folder wait for each other's build lock, and two using git in the same clone can collide. Give each its
  own clone or worktree.
- **All sessions see all jobs.** `job_poll` without an id lists every session's jobs, so that work can be picked
  up again. The assistant is told to stop only jobs it started.
- **Shell functions and aliases** from `~/.zshrc` are not loaded. Use `zsh -ic 'my-function'`.
- **Interactive programs** do not work, because there is no terminal. For tools that only check for one, try
  `script -q /dev/null <command>`.
- **The Mac stays awake** while a job runs, except when you close the lid.

## Problems

| What you see | What to do |
|---|---|
| The tools do not appear in the client | Quit and reopen the client. Check the path in its configuration. |
| `command not found` | Run `devhand doctor` and look at `PATH`. devhand takes it from your login shell. |
| `Operation not permitted` in `~/Documents` | System Settings, Privacy & Security, Files & Folders: allow devhand. |
| macOS asks for access again after an update | The signature changed. Do not delete the `devhand-local` certificate from your keychain. |
| A reply was lost | Ask the assistant to list recent jobs. The job is still there. |
| `state=lost` | The job's supervisor was killed, for example by a restart of the Mac. The log up to then is kept. |

## How it works

Each job has its own supervisor process and its own folder with the command, the log and the result. That is all
the state there is. [docs/architecture.md](docs/architecture.md) explains the design, the reasons behind it and
where the time goes.

## Development

```sh
cargo test
cargo clippy --all-targets
cargo fmt
```

`cargo test` also works on Linux, which is handy for a quick check, but devhand is made for macOS. Issues and pull
requests are welcome. For a larger change, please open an issue first.

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer. Contributions are accepted under the same
terms.
