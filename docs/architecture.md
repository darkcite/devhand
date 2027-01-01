# How devhand works

This document is for people who want to change devhand or judge whether to trust it. To use it, the
[README](../README.md) is enough.

## Processes

```mermaid
flowchart TB
    C["MCP client"] -- "JSON-RPC over stdio" --> S["devhand serve"]
    S -- starts --> V["devhand supervise<br>(one per job)"]
    V -- starts --> Z["zsh: your command"]
    Z -- "stdout, stderr" --> J[("~/.devhand/jobs/ID/")]
    V -- "result" --> J
    S -- "reads output and result" --> J
    M["menu bar app"] -- "devhand status" --> J
```

The server and a job share nothing but the job's folder. That is why a job does not notice when the server
disappears, and why any other server can answer questions about it.

## A job is a folder

| File | Content |
|---|---|
| `spec` | When, where and with which limits it was started. Locked by the supervisor while it lives |
| `cmd` | The command. It is run as a script, so its text does not show up in `ps` or match `pgrep -f` |
| `out.log` | Raw output. The command writes to it directly |
| `status` | Exit code or signal, end time and reason. Appears complete, once, at the end |
| `kill` | Created to ask the supervisor to stop the job |

The state follows from the files: `status` exists, so the job is done. Otherwise `spec` is locked, so it is
running. Otherwise the supervisor died, and the job is reported as `lost` rather than with a guessed exit code.
The lock belongs to an open file that only the supervisor holds, so the kernel releases it however the supervisor
ends. There is no process id to mistake for another.

Job ids are start times, so sorting names sorts jobs. Creating the folder fails if an id is taken, which makes ids
unique without any coordination.

## The life of a `run` call

1. A worker thread reads the request and parses it in place.
2. It creates the job folder and starts `devhand supervise`.
3. The supervisor leaves the client's session, starts the shell in its own process group and waits for it.
4. Meanwhile the worker waits for the folder to change, at most 30 seconds.
5. The shell exits. The supervisor writes `status`, the kernel wakes the worker, and the worker sends the reply.
   If the time is up first, the reply says `state=running`.

Stopping a job is the supervisor's task too, because only the parent of a process can be sure that its id still
means the same process. It sends SIGTERM to the command's group and to descendants that moved to another group,
and SIGKILL after three seconds. Processes that a command leaves behind on purpose are not touched when it ends
normally.

## Many sessions

Several servers can run on the same folder, and one server can carry several sessions.

| Shared thing | How it is protected |
|---|---|
| Job ids | Creating a folder is atomic |
| A job's state | One writer, the supervisor |
| Requests to one server | One thread per call, 64 in total. If all are busy, further calls still answer but do not wait |
| Edits | One at a time across all servers. `rev` detects changes made by anything else |
| Cleaning up old jobs | Running and very new jobs are never touched |

`tests/parallel.rs` checks this: eight sessions run jobs, edit the same file and stop their own jobs, while other
servers are started and killed.

## Speed

Measured on an Apple M5, median from request to reply:

| Call | Time | Heap allocations |
|---|---|---|
| `ping` | 8 µs | 0 |
| `job_poll`, 20 KB of output | 44 µs | 0 |
| `read`, 300 lines | 57 µs | 0 |
| `run` of `true` | 3.1 ms | some |
| for comparison: `zsh -c true` without devhand | 2.2 ms | |

- **No allocation once warm.** Every worker owns its buffers. String arguments are slices of the request, and
  replies are written straight into the output buffer. `tests/allocations.rs` counts, and fails at one.
- **One copy.** Output is read into a buffer, then cleaned and escaped into the reply in one pass. Each remaining
  copy is marked `COPY:` in the code, with the reason.
- **No hand-over.** Workers take turns reading. The one that reads a request answers it.
- **No polling.** The end of a job is a kernel event (kqueue).

Starting jobs, editing, listing and error messages do allocate. They wait for the disk or for new processes, which
takes a thousand times longer.

## Decisions

**No sandbox.** The purpose is to use your tools with your logins. A sandbox that allows this protects little, and
macOS's own breaks tools such as `ps` and `launchctl`. Permissions belong in the client, where you can see them.

**No memory-mapped files.** It would save the one copy, but if another program shortens the file at the wrong
moment, the server crashes.

**Its own JSON parser.** In-place parsing without allocation is about 250 lines. The tests compare it with
`serde_json`, also on 200,000 randomly damaged documents.

**No async runtime.** 64 threads that mostly sleep are simpler and cost little.

**A signed app instead of a plain binary.** macOS grants access to folders per signature. The install script
creates one local certificate, so a grant survives updates. The certificate never leaves your keychain.

**The menu bar app is separate.** It is written in Swift, shows what `devhand status` prints, and could be replaced
by any script. The server does not know about it.

## Source

| File | Content |
|---|---|
| `src/main.rs` | Commands |
| `src/proto.rs` | MCP over stdio, workers |
| `src/tools.rs`, `src/tools.json` | The five tools and their descriptions |
| `src/job.rs` | Starting, waiting, reporting, cleaning up |
| `src/supervise.rs` | The process that owns a job |
| `src/files.rs` | `read` and `edit` |
| `src/json.rs`, `src/text.rs` | JSON; cleaning terminal output |
| `src/shellenv.rs` | `PATH` and the rest of your login environment |
| `src/presence.rs` | Which servers are connected |
| `src/watch.rs`, `src/util.rs` | Kernel events; paths, settings and locks |
| `src/count.rs` | Allocation counter, only for the test |
| `menubar/` | The menu bar app |
| `scripts/screenshot.sh` | Redraws the pictures in the README |

MCP revisions 2024-11-05 to 2025-11-25 are supported. Clients that prefer 2026-07-28 first ask for
`server/discover`, get "method not found" and fall back.
