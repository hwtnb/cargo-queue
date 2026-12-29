# Agent Operating Guide

cargo-queue is a small Rust wrapper that queues heavy Cargo commands across
projects that share a queue directory. The default is one slot per user.
[README](README.md) is for people who install and use it; this file is
contributor guidance. `CLAUDE.md` is a symlink to this file.

## Contracts to keep

Agents on the machine call this tool from their own instructions, so these
are interfaces. Change them only with agreement on concrete before/after
examples, and update README with them.

- Invocation: `cargo queue [--background] [--side] <cargo arguments...>` and
  `cargo-queue [--background] [--side] -- <command...>`, and
  `cargo-queue --setup [<slots>] [--side]` to set how many numbered runs may
  go at once (one without a number) and whether a side slot exists,
  `cargo-queue --status` to print the queue's state, and
  `cargo-queue --log` to start the record of runs.
  Only leading options belong
  to cargo-queue; everything from the first other argument on reaches Cargo
  unchanged.
- Environment: `CARGO_QUEUE_DIR` names the queue directory. Use the same
  absolute path to share a custom queue across projects.
  `CARGO_QUEUE_HELD=1` marks a nested call, and `CARGO` names the Cargo to
  run. Everything else
  passes through to the command unchanged. On macOS, SIP removes `DYLD_*`
  variables when a protected binary such as `/usr/bin/env` or `/bin/sh`
  starts; never start the command through one, or a directly invoked `$CARGO`
  loses rustup's library path.
- Files: the queue directory holds `N.lock` per numbered slot, optional
  `side.lock` for the side slot, `gate.lock`, and
  `wait/N.wait` tickets for waiting runs. The slots that exist are the runs
  that may go at once; only `--setup` creates or removes `side.lock` and
  removes numbered slots, and a run creates slot 1 when there is none.
  `--setup` also creates `wait/`; a waiting run creates
  it on demand if it can. Lock files are only opened and locked, never
  written. The holder note lives in `N.holder` (or `side.holder`) and has two
  lines:
  `<PID> <incarnation> <start in Unix seconds>`, then
  `pid <PID> in <cwd>: <command>`, which waiting runs print. Each ticket
  `wait/N.wait` uses the same two-line format (recording when the run joined,
  owner-only on Unix, unlocked so Windows readers can inspect it), is
  numbered above the highest existing ticket in `wait/` under `gate.lock`
  (starting again at 1 once `wait/` is empty), is removed when the run starts
  if its contents still match, and is cleaned up by later runs only when read
  and found dead or malformed. On Linux (within the same PID namespace),
  macOS and Windows a note or ticket counts only while the process with that
  pid and incarnation runs. Other Unix systems check only whether the pid
  exists. Where
  `runs.log` exists, each run that took a slot appends one line when its
  command has ended, with the tab-separated fields README lists. Only
  `--log` creates that file, and nothing shortens it.
- Messages: the "waiting for" (including `(it joined the queue earlier)`
  when yielding a free slot), "still waiting after" and "started after"
  lines on stderr and the lines of `--status` on stdout (including
  `side slot:` and `a new run with --side ...` above the final plain-run line
  when a side slot exists and not nested, `waiting:` when waiters exist or
  `wait/` cannot be read, and `a new run would wait for an earlier run` /
  `for N earlier runs`), as README shows
  them. `--status` judges a new run with the code a real run uses and never
  registers or cleans tickets; keep it so.
- Signals: on Unix, `SIGTERM` and `SIGHUP` are forwarded to the command, and
  `SIGINT` is forwarded unless cargo-queue has finished starting the command
  and confirms at forwarding time that both processes share their controlling
  terminal's foreground process group. On Windows, console events reach the
  command directly. In both cases the lock stays held until the command exits.
- Exit codes: the command's own; 128+N for signal N on Unix; 127 when the
  command is not found; 126 when it cannot be started; 2 for usage errors;
  1 otherwise.

## Code layout

- `src/main.rs` only declares the modules and exits with the code from
  `src/app.rs`, which carries out one invocation. It exits through
  `process::exit` because `ExitCode` cannot carry Windows' 32-bit exit codes,
  so `app::run` must drop every guard before it returns.
- `src/cli.rs` parses arguments into an `Invocation` without side effects.
  `src/queue.rs` (with `src/queue/tickets.rs`) owns the lock, the holder
  note, waiter tickets and the record of runs. `src/child.rs` builds the
  command, supervises it and maps how it ended to an exit code. The
  queue's rules are unit-tested in `queue.rs` with injected timing and
  memory, since real memory is not under a test's control.
- `src/platform.rs` re-exports the names that `src/platform/unix.rs` and
  `src/platform/windows.rs` both define: signal or console handling,
  forwarding, the Windows job object, `--background`, exit status, which
  process has a pid and whether memory is to spare (for numbered slots and
  for the side slot). Keep `cfg` out of the
  shared modules; extend that common surface instead.
- Every new crate needs a stated reason. Write dependency versions as
  `major.minor` (for example `"1.54"`); `Cargo.lock` is tracked. The package
  sets no `rust-version`.

## Building and verification

- Run Cargo build, check, clippy, test and install through `cargo queue`, and
  read memory pressure and swap first; use one or two jobs when memory is
  tight. `cargo fmt` needs no queue. A queued run may wait for another
  project's build.
- Before a commit, run `cargo fmt --check` and `cargo queue test` on the
  host, and `cargo queue clippy --all-targets -- -D warnings` for the host
  and for `--target x86_64-pc-windows-msvc` and
  `--target x86_64-unknown-linux-musl`. The cross-target commands check
  compilation and lints. `.github/workflows/ci.yml` checks formatting in an
  Ubuntu job and runs Clippy and tests natively on Linux (GNU), macOS and
  Windows.
- Integration tests in `tests/queue/` must run on Windows as well as Unix.
  The commands cargo-queue runs there are the test executable itself in a
  role from `child.rs`, which is why the target uses a `libtest-mimic`
  harness. Put shared behavior in `portable.rs` and system-specific behavior
  in `unix.rs` or `windows.rs`. The Unix signal tests use `sh` to exercise
  signal handling, and the macOS priority test uses it to query its own
  priority.
- Tests run the built binary with a private `CARGO_QUEUE_DIR` and remove
  `CARGO_QUEUE_HELD`, which `cargo queue test` sets. Order events through
  pipes and the "waiting for" line. The Unix startup signal tests use sleeps
  to sample different points during launch. The first launch of a fresh
  binary can take most of a second.
- Never point a development build at the real queue directory. Check sandbox
  behavior with `codex sandbox -c 'sandbox_mode="workspace-write"' --
  <command>`; plain `codex sandbox` is read-only and does not match Codex.

## Commits and documents

- Use Conventional Commits: a lowercase type, an optional scope, and an
  imperative sentence-case subject without a final period. The body explains
  why in prose wrapped at 72 columns.
- Write repository documents in English. Keep agent handoffs, personal notes
  and machine-specific absolute paths out of tracked files.
- README describes the tool as published: what it does, how to install and
  use it, how it behaves and where it stops. Keep development history,
  rejected ideas and working notes out of it.
- Do not push; the maintainer pushes.
