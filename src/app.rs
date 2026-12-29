//! What one run of cargo-queue does with its arguments.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::process;

use crate::child;
use crate::cli::{self, Invocation, Request, UsageError};
use crate::failure::Failure;
use crate::queue::Queue;

const HELP: &str = "\
Queue heavy builds across projects that share a queue directory.
By default, each user has one slot.

Usage:
  cargo queue [--background] <cargo arguments...>
  cargo-queue [--background] -- <command...>
  cargo-queue --setup [<slots>] | --status | --log | --help | --version

Waits for a lock in ~/.cache/cargo-queue, then runs the command and releases
the lock when it exits. To share a custom queue across projects, set
CARGO_QUEUE_DIR to the same absolute path in each project.
The first form runs Cargo; the second runs any command, such as a script that
calls Cargo itself. For another toolchain, write `cargo +nightly queue build`.
--background lowers the command's priority. On macOS it applies background
priority directly (efficiency cores on Apple silicon and low I/O priority),
which can make builds much slower. If macOS denies the change, cargo-queue
tries to warn on stderr and runs the command without lowering its priority.
On Windows it uses the below-normal priority class.

Only commands started through this wrapper queue; editors, rust-analyzer and
plain `cargo` calls do not take the lock. A nested call inside a queued command
(CARGO_QUEUE_HELD=1) runs at once instead of waiting for itself.
On Unix, SIGINT, SIGTERM and SIGHUP are passed to the command. Once cargo-queue
finishes starting the command, it skips forwarding SIGINT only if it confirms
that both processes share the controlling terminal's foreground group at the
time of the check. The lock is released only after the command exits. A command
stopped with Ctrl-Z keeps the lock until it is resumed or ends. On Windows,
Ctrl-C and Ctrl-Break reach the command through the console.

`cargo-queue --setup <slots>` sets how many runs may go at once in the same
queue directory, and runs nothing. Without a number it sets one slot, the
same as before any setup. It changes nothing while a slot it would remove
is in use. A run needs a free slot. To start beside others, it also needs
memory to spare and every running command to have recorded a start about
30 seconds ago or earlier. No run starts beside one that left no note.

Runs that have to wait leave numbered tickets in wait/ and take turns in
ticket order. If the first waiter leaves a usable slot idle, a later run
may take it after about two seconds per waiter ahead of it. A run that
cannot write a ticket yields to waiters already in the queue when it first
has to wait, but has no place of its own.

`cargo-queue --status` prints who holds each slot and for how long, how many
runs have tickets and who is first when any are waiting, what the memory
check says, and whether a run started now would start or wait. It changes
nothing and reserves nothing.

`cargo-queue --log` creates runs.log in the queue directory, unless it is
there already, and runs nothing. While that file exists, each run that takes
a slot adds a line to it when its command has ended: when it joined the queue,
the seconds it waited and ran, its exit status, pid, directory and command.
A nested call adds none. Delete the file to stop.

The lock files are only read, so a sandbox that denies writes to them (such as
Codex's workspace-write mode) still queues, but the files must exist already:
run `cargo-queue --setup` outside the sandbox after installing.
Waiters print the holders recorded in N.holder beside each N.lock, or \"another
build\" when a holder could not record itself, and print them again every
minute. When yielding a usable slot, they name the earlier waiter instead.

Exit status: the command's own; 128+N if signal N ended it on Unix; 127 if it
was not found; 126 if it could not be started; 2 for usage errors, including a
+toolchain after `queue`; 1 for other errors.
";

/// Carries out the arguments after the program name and returns the exit
/// code. Everything that cleans up on drop is gone when this returns.
pub fn run(args: impl IntoIterator<Item = OsString>) -> i32 {
    let outcome = match cli::parse(args) {
        Ok(Invocation::Help) => print_stdout(format_args!("{HELP}")),
        Ok(Invocation::Version) => {
            print_stdout(format_args!("cargo-queue {}\n", env!("CARGO_PKG_VERSION")))
        }
        Ok(Invocation::Setup(slots)) => set_up(slots),
        Ok(Invocation::Status) => status(),
        Ok(Invocation::Log) => start_log(),
        Ok(Invocation::Run(request)) => queue_and_run(request),
        Err(UsageError::NoCommand) => {
            let _ = write!(io::stderr().lock(), "{HELP}");
            return Failure::USAGE;
        }
        Err(UsageError::Slots(slots)) => Err(Failure::new(
            Failure::USAGE,
            format!(
                "--setup takes a number of slots from 1 up, not {}",
                slots.display()
            ),
        )),
        Err(UsageError::TrailingArgument { option, argument }) => {
            let mut escaped = String::new();
            for character in argument.to_string_lossy().chars() {
                if character.is_control() {
                    escaped.extend(character.escape_default());
                } else {
                    escaped.push(character);
                }
            }
            Err(Failure::new(
                Failure::USAGE,
                format!(
                    "{} takes no further arguments; `{escaped}` was not run",
                    option.display()
                ),
            ))
        }
        Err(UsageError::Toolchain(toolchain)) => {
            let toolchain = toolchain.display();
            Err(Failure::new(
                Failure::USAGE,
                format!("write `cargo {toolchain} queue ...`, not `cargo queue {toolchain} ...`"),
            ))
        }
    };
    outcome.unwrap_or_else(|failure| {
        let _ = writeln!(io::stderr().lock(), "cargo-queue: {failure}");
        failure.code
    })
}

fn set_up(slots: NonZeroU32) -> Result<i32, Failure> {
    let queue = Queue::from_env()?;
    queue.set_up(slots)?;
    let noun = if slots.get() == 1 { "slot" } else { "slots" };
    let _ = print_stdout(format_args!(
        "cargo-queue: {} has {slots} {noun}\n",
        queue.dir().display()
    ));
    Ok(0)
}

fn start_log() -> Result<i32, Failure> {
    let log = Queue::from_env()?.start_log()?;
    let _ = print_stdout(format_args!(
        "cargo-queue: runs are recorded in {}; delete it to stop\n",
        log.display()
    ));
    Ok(0)
}

fn status() -> Result<i32, Failure> {
    let status = Queue::from_env()?.status(inside_a_queued_command())?;
    print_stdout(format_args!("{status}\n"))
}

/// Whether an ancestor's cargo-queue already holds a slot for this process.
fn inside_a_queued_command() -> bool {
    env::var_os(child::HELD).is_some_and(|held| held == "1")
}

fn print_stdout(message: fmt::Arguments<'_>) -> Result<i32, Failure> {
    let mut stdout = io::stdout().lock();
    stdout.write_fmt(message)?;
    stdout.flush()?;
    Ok(0)
}

fn queue_and_run(request: Request) -> Result<i32, Failure> {
    let directory = env::current_dir().map_or_else(
        |_| "an unknown directory".to_owned(),
        |directory| directory.display().to_string(),
    );
    let described = child::describe(&request);
    let note = format!("pid {} in {directory}: {described}", process::id());
    let command = child::command(request)?;
    // A nested call already holds the lock through its ancestor; waiting for
    // it would wait forever.
    let turn = if inside_a_queued_command() {
        None
    } else {
        Some(Queue::from_env()?.wait_for_turn(&note)?)
    };
    let outcome = child::run(command);
    if let Some(turn) = &turn {
        let code = match &outcome {
            Ok(code) => *code,
            Err(failure) => failure.code,
        };
        turn.record(code, &directory, &described);
    }
    outcome
}
