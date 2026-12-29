# cargo-queue

Queue heavy Cargo commands across projects that share a queue directory.
By default, each user has one slot.

Several Rust builds at once can exhaust a machine's memory, for example when
coding agents in different projects each start `cargo test`. cargo-queue makes
those commands take turns: each waits for a slot, runs, and releases the lock
when it exits.

```bash
cargo queue test -p some-crate            # any Cargo command
cargo queue --side test -p some-crate     # may also use the side slot
cargo-queue -- ./scripts/check.sh         # any command that runs Cargo
cargo-queue --background -- cargo build   # the same, at lower priority
```

## Installation

```bash
cargo install --locked --git https://github.com/hwtnb/cargo-queue
```

This installs `cargo-queue` into `~/.cargo/bin`, which also makes it
available as `cargo queue`. Cargo looks the subcommand up along `PATH`, so
another `cargo-queue` earlier on `PATH` takes precedence; `which -a
cargo-queue` shows the order.

Then, outside any sandbox, create the queue's files:

```bash
cargo-queue --setup
```

Runs inside a sandbox that cannot write to `~/.cache`, such as Codex's
`workspace-write` mode, need these files to exist already. It runs nothing.

A sandboxed run queues with those files alone, but it cannot write its note,
so waiting runs cannot name it and no other run starts beside it. To let it
write the note, make the queue directory writable in the sandbox. For Codex,
in `~/.codex/config.toml`:

```toml
[sandbox_workspace_write]
writable_roots = ["~/.cache/cargo-queue"]
```

To let several builds go at once while memory allows, give the queue that
many slots:

```bash
cargo-queue --setup 2
```

To keep one main slot for heavy builds and add one side slot for runs marked
with `--side` (such as a single-crate test or a prebuilt test binary):

```bash
cargo-queue --setup --side
```

The slots belong to the queue directory, so every run using that directory
shares them. You can combine both, as in `cargo-queue --setup 2 --side`.
`cargo-queue --setup` without `--side` removes the side slot, and without a
number goes back to one numbered slot, which is also what a queue has before
any setup. While any slot it would remove is in use, it changes nothing and
says so; run it again when that run has ended.

## Usage

```text
cargo queue [--background] [--side] <cargo arguments...>
cargo-queue [--background] [--side] -- <command...>
cargo-queue --setup [<slots>] [--side] | --status | --log | --help | --version
```

The first form runs Cargo: `$CARGO`, which Cargo sets for its subcommands, or
else `cargo`. The second form runs any command, such as a script or task runner
that calls Cargo itself. cargo-queue reads its own options only before the
command; everything from the first other argument on is passed through
unchanged, so `cargo queue test --help` shows Cargo's help.

`--status` and `--log` take no arguments, and `--setup` takes only an
optional slot count and optional `--side`. For example, `cargo queue --status test` exits with status 2 and reports
that `test` was not run.

To use another toolchain, name it before `queue`, as in
`cargo +nightly queue build`. rustup reads `+toolchain` only as Cargo's first
argument, so cargo-queue rejects `cargo queue +nightly build` without waiting.

A command that has to wait says for whom, says so again every minute with
whoever holds the lock by then, and says when it starts:

```text
cargo-queue: waiting for pid 4242 in /home/me/other-project: cargo clippy
cargo-queue: still waiting after 60s for pid 4242 in /home/me/other-project: cargo clippy
cargo-queue: still waiting after 120s for pid 5150 in /home/me/third-project: cargo test
cargo-queue: started after 137s
```

When the queue has several slots, a waiting run lists every run it waits for, and says why when a slot is free but it still may not
start:

```text
cargo-queue: waiting for 2 runs: pid 4242 in /home/me/a: cargo clippy; pid 5150 in /home/me/b: cargo test
cargo-queue: waiting for pid 4242 in /home/me/a: cargo clippy (memory is under pressure)
cargo-queue: waiting for pid 4242 in /home/me/a: cargo clippy (memory information is unavailable)
cargo-queue: waiting for another build (another run did not record when it started)
cargo-queue: waiting for pid 4242 in /home/me/a: cargo clippy (another run is still starting)
cargo-queue: waiting for pid 5150 in /home/me/b: cargo test (it joined the queue earlier)
```

`cargo-queue --status` shows the queue without joining it: who holds each
slot and for how long, how many runs are waiting and who is first when any
wait, what the memory check says, and what a run started now would do. It is
useful when a command's output is filtered and the waiting lines are lost.

```text
$ cargo-queue --status
queue: /home/me/.cache/cargo-queue
slot 1: pid 4242 in /home/me/a: cargo test -j 2 (held for 3m12s)
slot 2: free
waiting: 2 runs, the first for 4m05s: pid 5150 in /home/me/b: cargo test
memory: under pressure
a new run would wait (memory is under pressure)
```

When no run is waiting, the `waiting:` line is omitted; when `wait/` cannot
be read, it prints `waiting: unavailable`. When a slot is otherwise usable
but earlier waiters hold tickets, the last line prints `a new run would wait
for an earlier run` (or `for N earlier runs`). When a side slot is set up,
`--status` also prints `side slot:` after the numbered slots and adds an
`a new run with --side ...` line above the final plain-run line:

```text
$ cargo-queue --status
queue: /home/me/.cache/cargo-queue
slot 1: pid 4242 in /home/me/a: cargo build --release (held for 3m12s)
side slot: free
waiting: 2 runs, the first for 4m05s: pid 5150 in /home/me/b: cargo test
memory: under pressure
a new run with --side would start
a new run would wait for a free slot
```

Those verdict lines are true for that
moment only; nothing is reserved. When another run holds `gate.lock` just
then, it says that a new run cannot be judged.
Before the queue is set up, `--status` ends with this message.

```text
a new run would start if it can create the queue's files; where it cannot, run `cargo-queue --setup` outside the sandbox first
```

Inside a queued command, where a nested cargo-queue runs at once, the last
line says that instead.

```text
a run started here would start at once (inside a queued command)
```

A command holds its slot until it exits, whether or not it is building at the
time. Give the second form only commands that do little besides run Cargo. In
a long script that also does other work, queue each Cargo command inside it
instead, so that other runs can go between its steps.

Only commands started through cargo-queue take turns. To make coding agents use
it, say so in their instructions, for example: "Run Cargo build, check, clippy,
test and run commands through `cargo queue`. In a script, queue each Cargo
command the same way; wrap a whole script as `cargo-queue -- <command>` only
when it is short and does little besides run Cargo."

### Options and environment

| Name | Effect |
|---|---|
| `--background` | Lowers the command's priority. On macOS it applies background priority directly (efficiency cores on Apple silicon and low I/O priority), which can make builds much slower; if macOS denies the change (as in some sandboxes), cargo-queue warns on stderr and runs the command without lowering its priority. On Windows it uses the below-normal priority class. Other systems reject it. |
| `--side` | Allows the run to also use the side slot when one is set up, falling back to numbered slots in ticket order when the side slot is absent, busy or closed. Has no effect without a side slot. Can come before or after `--background`. |
| `CARGO_QUEUE_DIR` | The directory that holds the queue's files. Defaults to `~/.cache/cargo-queue`. To share a custom queue across projects, use the same absolute path, for example `CARGO_QUEUE_DIR=/path/to/shared-queue`. |
| `--setup [<slots>] [--side]` | Gives the queue that many numbered slots (one without a number), creates a side slot with `--side` or removes it without `--side`, and runs nothing. |
| `--status` | Prints the slots, any waiting runs, the memory check and what a new run would do. Creates and changes nothing. |
| `--log` | Creates `runs.log` in the queue directory, where each later run adds a line, and runs nothing. Leaves a record already there as it is. |
| `CARGO_QUEUE_HELD` | Set to `1` for the command. A cargo-queue started inside it runs at once instead of waiting for its own ancestor. Remove it when spawning a detached process that needs to queue after the command exits (see Limitations). |

### Exit status

| Status | Meaning |
|---|---|
| The command's own | The command exited normally. |
| 128 + N | Signal N ended the command (Unix). |
| 127 | The command was not found. |
| 126 | The command could not be started. |
| 2 | The arguments name no command, put a `+toolchain` after `queue`, give `--setup` something other than a number from 1 up, add arguments after `--status`, `--log` or `--setup [<slots>] [--side]`, or ask for something this system does not support. |
| 1 | Another error, such as a lock file or a record that cannot be created, a `--setup` that would remove a slot in use, or `--status`, `--help` or `--version` whose output could not be written. |

cargo-queue keeps going when it cannot write a notice or diagnostic to
stderr. A completed `--setup` or `--log` returns 0 even if it cannot write
the confirmation to stdout. Queued commands handle their own output.

### A record of runs

While the queue directory holds a file named `runs.log`, each run adds a line
to it when its command has ended. `cargo-queue --log` creates the file and
runs nothing; delete the file to stop recording.

```text
$ cargo-queue --log
cargo-queue: runs are recorded in /home/me/.cache/cargo-queue/runs.log; delete it to stop
```

A record already there stays as it is, so it is safe to ask again. On Unix a
new record can be read and written by its owner alone, since it keeps the
directories and commands of past runs. No run creates the file or shortens
it, and a run adds nothing where `runs.log` is not a regular file. Like
`--setup`, `--log` has to run where the queue directory can be written,
outside a sandbox that denies that.

```text
1796968833.482	0.000	12.417	0	56536	/home/me/a	cargo test -j 2
1796968840.123	187.260	5.540	0	56811	/home/me/b	cargo build --release -j 1
```

The fields are separated by tabs: when the run joined the queue, in seconds
since the Unix epoch; the seconds it waited; the seconds from its start until
its command ended, all three to the millisecond; the exit status; cargo-queue's pid; and the directory and
the command as the holder note shows them. A line stands for a run that took
a slot, so a nested cargo-queue inside a queued command adds none. Neither
does a run that cannot write to the file, as in a sandbox that denies writes
to the queue directory, or one whose cargo-queue was killed.

## How it works

Each run that goes holds an exclusive lock on one of the numbered files
`1.lock`, `2.lock` and so on (or `side.lock` when `--side` is set up and
used) in the queue directory (`flock` on Unix,
`LockFileEx` on Windows), and keeps it until its command exits. It writes a
note of two lines to the matching `1.holder`, `2.holder` or `side.holder`:

```text
4242 1794476288.487855 1794476289
pid 4242 in /home/me/a: cargo test
```

The first line is for other runs: the pid, a word identifying the process
when the OS can distinguish it from others with the same pid, and the start
of the run in seconds since the Unix epoch. The second line is
what waiting runs print: the command as it was given, so Cargo appears as
`cargo`, whichever toolchain's binary runs. Control characters in the displayed
directory and command become spaces. On Linux, macOS and Windows, a note
counts only while the process that wrote it is running. Other Unix systems
check only whether the pid exists. The note lives in its own file because a
Windows lock keeps other processes from reading the locked file.

A run that has to wait writes a numbered ticket `wait/1.wait`, `wait/2.wait`
and so on (numbered above the highest ticket in `wait/` under `gate.lock`,
starting again at 1 once `wait/` is empty) in the same two-line format,
recording when it joined the queue; on Unix the ticket is readable and
writable by its owner alone. Waiting runs take turns in ticket order and
remove their ticket when they start. Tickets read and found dead or malformed
are cleaned up by later runs under `gate.lock`; `--status` only reads them.
If the first waiter leaves an otherwise usable slot idle (for example if it
was stopped with Ctrl-Z), a later run may take the slot after about two
seconds per waiter ahead of it, without deleting that ticket. A run that
cannot write a ticket, as in a read-only sandbox, yields to visible waiters
that were already in the queue when it first had to wait, but has no place of
its own.

When its turn comes, a run starts at once when no other numbered run is
running. Beside other numbered runs, a run takes a numbered slot only when
all of the following hold:

- a numbered slot is free;
- every running numbered run recorded a start about 30 seconds ago or earlier, since a
  build's memory use grows after it starts. A run's start is when it wrote
  its note. A run that could not write its note, as in a sandbox, records
  no start, so no run starts beside it;
- memory is to spare. On macOS, the memory pressure level is normal and at
  least 25% of memory is free. On Linux, at least 25% of memory is available
  and, where the kernel reports memory pressure, tasks waited for memory less
  than 10% of the last ten seconds. On Windows, at least 25% of physical
  memory is available. When the system does not tell, as macOS does not
  inside Codex's sandbox, the run does not start beside others.

Runs without `--side` use only numbered slots and ignore the side slot. When
a side slot is set up (`side.lock`), a run with `--side` prefers it: with no
numbered run going, it takes the free side slot in ticket order (leaving
numbered slots open for plain runs); beside running numbered runs, it may
take the free side slot ahead of earlier tickets once every numbered run
recorded a start about 30 seconds ago or earlier and the side slot's memory
check passes. On macOS, the side slot's memory check uses Mach
`host_statistics64` alone (both inside and outside a sandbox) and opens when
at least 40% of the pages counted as free, active, inactive or in the
compressor are outside the compressor. Linux and Windows use the same memory
check as numbered slots; other Unix systems do not start beside a numbered
run. If the side slot is absent, busy or unavailable, a `--side` run waits
for a numbered slot in ticket order and keeps checking the side slot.

A waiting run checks again four times a second. `gate.lock` keeps two runs
from deciding at once, and keeps `--setup` from changing the slots while one
decides. Runs that are already going are never paused.

On Unix, SIGINT, SIGTERM and SIGHUP are passed on to the command, and the lock
is released only after the command has exited. Once cargo-queue finishes
starting the command, it skips forwarding SIGINT only if it confirms at
forwarding time that both processes share their controlling terminal's
foreground process group, since the terminal already delivers Ctrl-C to both;
otherwise, including if it cannot query the controlling terminal or either
process is not in the foreground group when it checks, it forwards SIGINT. On
Windows, Ctrl-C and Ctrl-Break reach the command through the console. When
cargo-queue sets up a job object successfully, Windows ends the command if
cargo-queue is terminated. If setup fails, cargo-queue warns and continues,
and the command may outlive it.

cargo-queue opens the lock files read-only, which is all locking needs. A
sandbox that denies writes to them, such as Codex's `workspace-write` mode,
can therefore still take part, as long as `cargo-queue --setup` or another
run outside the sandbox has created them. A holder that cannot write its note
shows as "another build".

## Limitations

- Editors, rust-analyzer and Cargo commands started without cargo-queue
  neither wait nor make others wait.
- Ticket order applies only to runs that can write a ticket in `wait/`;
  runs in a read-only sandbox or from older versions of cargo-queue have no
  place of their own. A stopped waiter holds up an otherwise free slot for
  about two seconds per waiter ahead before a later run takes it.
- On Linux, processes in separate PID namespaces cannot verify each other's
  PIDs, so sharing a writable queue directory across PID namespaces breaks
  holder notes and wait tickets: each namespace treats the other's notes and
  tickets as dead and removes its tickets. Slot locks remain exclusive.
- A run stopped with Ctrl-Z at the moment it holds `gate.lock` keeps every
  other run from starting until it resumes. The others keep reporting that
  they wait.
- On systems other than Linux, macOS and Windows, a note or ticket left by a
  run that was killed counts for as long as any process has its pid, so
  waiting runs may print it for a later run or yield a free slot for about
  two seconds per stale ticket ahead. Memory is never read there, so no run
  starts beside another because of it.
- The memory check (including the side slot's check) sees only the moment a
  run starts. Builds that grow later can still crowd memory, and running ones
  are not paused when they do.
- A run in the side slot does not block numbered slots, so a plain run (or a
  second `--side` run falling back to a free numbered slot) can start beside
  an active side run without waiting for a start delay or memory check.
  `--side` is never inferred from Cargo arguments; passing it for heavy
  builds or scripts lets two heavy runs overlap.
- A command stopped with Ctrl-Z keeps the lock until it resumes or ends.
- On Unix, if cargo-queue itself is killed with SIGKILL, the command keeps
  running without holding the lock.
- On Unix, once cargo-queue finishes starting the command, a PID-only SIGINT
  to cargo-queue is not forwarded to the command if cargo-queue confirms at
  forwarding time that both processes share their controlling terminal's
  foreground process group; send SIGTERM to cargo-queue or SIGINT to the
  process group instead.
- A process that outlives the queued command can still inherit
  `CARGO_QUEUE_HELD=1`. Any later cargo-queue it starts skips the queue.
  When launching a detached process that needs to queue after the original
  command exits, have the launcher remove only `CARGO_QUEUE_HELD` from the
  child's environment before spawning it, for example with Rust's
  `Command::env_remove`. On macOS, going through `/usr/bin/env` also strips
  `DYLD_*` variables. Keep `CARGO_QUEUE_HELD` for any child the queued command
  waits for so that the child can use its ancestor's slot.

## Development

Run `cargo fmt --check`, `cargo queue clippy --all-targets -- -D warnings`
and `cargo queue test` on a shared development machine. For the local
cross-target Clippy commands, see [AGENTS.md](AGENTS.md). CI checks formatting
on Ubuntu and runs Clippy and tests natively on Linux (GNU), macOS and
Windows. The tests use a private queue directory.
[AGENTS.md](AGENTS.md) is the contributor guide, written for coding agents and
people alike.

## License

MIT; see [LICENSE](LICENSE).
