# Changelog

## 0.2.1

- README, architecture document, licenses and CI.
- `devhand help`, clearer messages from the install scripts, and `scripts/uninstall.sh`.

## 0.2.0

- Menu bar app that shows clients, running jobs and recent results.
- `devhand status` and `devhand kill`.
- The end of a job is reported by the kernel instead of being polled for: up to 80 ms faster per command.
- Answering requests no longer allocates memory.
- Jobs now use a different format on disk. Jobs from 0.1.0 are ignored.

## 0.1.0

- First version: `run`, `job_poll`, `job_kill`, `read` and `edit`.
