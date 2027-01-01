# devhand

A minimal [MCP](https://modelcontextprotocol.io) server that gives an AI assistant a durable native
shell and safe file edits on your Mac. One small Rust binary, no IDE, no GUI, no async runtime.

## Tools

| Tool | What it does |
|---|---|
| `run` | Runs a shell command as a job. Returns `exit=N` and the output, or `state=running` with a job id. |
| `job_poll` | Follows a job, or lists recent jobs of all sessions. |
| `job_kill` | Stops a job and everything it started. |
| `read` | Reads files with line numbers and a SHA-256 `rev`. |
| `edit` | Exact-text replacements or whole files. All files are checked before any is written. |

## How jobs work

Clients drop tool calls that take too long, sometimes after the work is done. So no call waits more than
30 seconds, and the work does not depend on the call:

- Every command runs under its own `devhand supervise` process. It survives the end of the call, a
  cancelled call, and a restart of the server or the client.
- A job is a directory, `~/.devhand/jobs/<id>/`: the command, the raw log and, at the end, a status file.
  Any later session can read it.
- Output goes straight to the log file. Background children cannot block a call by holding a pipe open.
  They are left running when the command ends, and reported as `leftover=yes`.
- The command is run from a file, so its text does not show up in `ps` or match `pgrep -f`.
- `job_kill` and `max_runtime_s` stop only what the job itself started.
- The Mac does not idle-sleep while a job runs.

There is no terminal and stdin is empty, so nothing can sit waiting for a password or an editor.

## Install

Needs Rust and the Xcode command line tools.

```sh
scripts/install.sh
```

This builds `~/Applications/devhand.app` and signs it with a self-signed certificate that it creates in
your login keychain. macOS ties access to folders such as `~/Documents` to that signature, so you grant it
once and it survives updates. The app has no window and no Dock icon; your MCP client starts it.

Claude Desktop, in `~/Library/Application Support/Claude/claude_desktop_config.json`:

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

`devhand status` prints servers and jobs as JSON. `devhand doctor` prints the captured environment, folder access and a test job.

## Menu bar status

```sh
scripts/install-menubar.sh
```

This adds a small app next to the clock. The icon shows how many jobs are running. Click it for the
connected clients, running jobs with a stop button, recent results and free disk space; click a job to
open its log. It is a separate process that only displays `devhand status`, so the server works the same
without it.

## Settings

Optional, in `~/.devhand/config.json`:

| Key | Default | Meaning |
|---|---|---|
| `shell` | `$SHELL` | zsh or bash |
| `deny` | `[]` | More names `read` and `edit` refuse, `*` allowed |
| `log_cap_mb` | 256 | A job whose log grows beyond this is stopped |
| `keep_days` | 7 | Finished jobs are deleted after this |
| `keep_mb` | 1024 | Total size of finished jobs kept |

## Security

**`run` is a full shell with your rights.** There is no sandbox. Give it only to a client and a model you
would hand your keyboard to, and use the client's permission settings.

`read` and `edit` refuse common secret paths (`.env`, `~/.ssh`, `~/.aws`, key files). That prevents
accidents; `run` can still reach them. Commands and logs are kept in `~/.devhand`, readable only by you.

## Performance

Measured on an Apple M5 (median, request to reply over the pipe):

| Call | Time | Heap allocations |
|---|---|---|
| `ping` | 8 µs | 0 |
| `job_poll`, 20 KB of output | 44 µs | 0 |
| `read`, 300 lines | 57 µs | 0 |
| `run true` | 3.1 ms (a bare `zsh -c true`: 2.2 ms) | not counted, see below |

- **No allocation once warm.** Each worker owns its buffers. Requests are parsed in place, and string
  arguments are slices of the request. `tests/allocations.rs` fails if one call allocates.
- **One copy per reply.** Output goes from the kernel into a buffer, then is cleaned and escaped straight
  into the reply. Every copy is marked `COPY:` with its reason. Files and logs are not memory-mapped: a
  file truncated by another program would crash the server.
- **No hand-over.** The thread that reads a request answers it.
- **No polling.** The end of a job arrives as a kernel event.
- **Exceptions.** Starting a job creates files and two processes, which takes milliseconds; `edit` builds
  new file contents and waits for the disk; lists and errors are rare. These paths allocate.

## Development

```sh
cargo test
cargo test --release --features count-alloc --test allocations
cargo clippy --all-targets
```

`serde_json` is a test dependency only: the tests check the built-in parser against it, also on 200,000
randomly damaged documents.

The integration tests drive the real binary over stdio. MCP revisions 2024-11-05 to 2025-11-25 are
supported; newer clients fall back to them.
