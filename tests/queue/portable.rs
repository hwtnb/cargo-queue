//! Behavior that is the same on every system.

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use libtest_mimic::Trial;

use crate::child::ROLE;
use crate::os;
use crate::support::{Fixture, ReadOnly, Run, TIMEOUT, child_exe, wait_for_exit, wait_until};

pub fn trials() -> Vec<Trial> {
    trials![
        finish_reports_output_read_errors,
        runs_wait_for_the_holder_and_name_it,
        waiters_take_turns_in_the_order_status_shows,
        a_killed_waiter_is_ignored_then_removed_by_a_run,
        a_waiter_runs_with_stderr_closed,
        the_holder_note_is_cleared_afterwards,
        the_holder_name_stays_on_one_line,
        runs_are_recorded_in_a_log_that_exists,
        log_starts_the_record_and_runs_nothing,
        a_nested_run_does_not_wait,
        the_command_sees_the_lock_as_held,
        exit_codes_follow_the_command_and_shell_conventions,
        processes_left_behind_by_the_command_do_not_hold_the_lock,
        read_only_lock_and_holder_files_still_queue,
        the_cargo_form_runs_cargo_from_the_environment,
        the_note_names_cargo_without_its_path,
        the_command_form_skips_the_subcommand_name,
        help_version_and_usage_errors,
        admin_commands_with_stdout_closed,
        errors_keep_their_exit_code_with_stderr_closed,
        status_shows_the_queue_and_changes_nothing,
        side_without_setup_uses_only_numbered_slots,
        setup_alone_adds_and_removes_the_side_slot,
        the_side_slot_leaves_main_free_and_falls_back_when_busy,
        only_side_waiters_name_the_busy_side_slot,
        status_setup_and_log_reject_trailing_arguments,
        setup_takes_a_number_of_slots,
        setup_names_the_wait_directory_it_cannot_create,
        setup_sets_the_slots_and_runs_nothing,
    ]
}

fn finish_reports_output_read_errors() {
    for stream in ["stdout", "stderr"] {
        let fixture = Fixture::new();
        let result = fixture
            .start_child("write-invalid-utf8", &[stream])
            .finish_with_timeout(TIMEOUT);
        let error = result.err().expect("invalid UTF-8 must fail the read");
        assert!(
            error.starts_with(&format!("read cargo-queue {stream}: ")),
            "{error}"
        );
        assert!(error.contains("UTF-8"), "{error}");
    }
}

fn runs_wait_for_the_holder_and_name_it() {
    let fixture = Fixture::new();
    let log = fixture.path("log");
    let log = log.to_str().expect("a UTF-8 path");
    let (mut holder, held) = fixture.hold(&[log, "first"]);

    let mut waiter = fixture.start_child("append", &[log, "second"]);
    let expected = format!(
        "cargo-queue: waiting for pid {} in {}: {} {log} first",
        holder.pid(),
        held.cwd,
        child_exe()
    );
    assert_eq!(waiter.stderr_line(), expected);

    holder.release();
    assert!(holder.finish().status.success());
    let waited = waiter.finish();
    assert!(waited.status.success());
    assert!(
        waited.stderr[0].starts_with("cargo-queue: started after "),
        "{:?}",
        waited.stderr
    );
    assert_eq!(fixture.read("log"), "first\nsecond\n");
}

/// A waiter may be polling while the test asks for status.
fn status_lines(fixture: &Fixture, inside: bool) -> Vec<String> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let mut command = fixture.cargo_queue(&["--status"]);
        if inside {
            command.env("CARGO_QUEUE_HELD", "1");
        }
        let status = Run::start(command).finish();
        assert!(status.status.success(), "{:?}", status.stderr);
        if !status
            .stdout
            .iter()
            .any(|line| line.ends_with("holds gate.lock"))
        {
            return status.stdout;
        }
        assert!(Instant::now() < deadline, "gate stayed busy");
    }
}

fn waiters_take_turns_in_the_order_status_shows() {
    let fixture = Fixture::new();
    let (holder, held) = fixture.hold(&[]);
    let mut first = fixture.start_child("hold", &["log", "first"]);
    assert!(
        first
            .stderr_line()
            .starts_with("cargo-queue: waiting for pid ")
    );
    let name = format!(
        "pid {} in {}: {} log first",
        first.pid(),
        held.cwd,
        child_exe()
    );
    let one = status_lines(&fixture, false);
    assert!(one[2].starts_with("waiting: 1 run, for "), "{one:?}");
    assert!(one[2].ends_with(&format!(": {name}")), "{one:?}");
    assert!(one[3].starts_with("memory: "));
    assert_eq!(one[4], "a new run would wait for a free slot");

    let mut second = fixture.start_child("append", &["log", "second"]);
    assert!(
        second
            .stderr_line()
            .starts_with("cargo-queue: waiting for ")
    );
    let next = fixture.path("queue/wait/2.wait");
    assert!(wait_until(Instant::now() + TIMEOUT, || next.is_file()));
    let two = status_lines(&fixture, true);
    assert!(
        two[2].starts_with("waiting: 2 runs, the first for "),
        "{two:?}"
    );
    assert!(two[2].ends_with(&format!(": {name}")), "{two:?}");
    assert_eq!(
        two[4],
        "a run started here would start at once (inside a queued command)"
    );

    assert!(holder.finish().status.success());
    first.stdout_line();
    assert!(!fixture.path("queue/wait/1.wait").exists());
    assert!(next.is_file());
    assert!(first.finish().status.success());
    assert!(second.finish().status.success());
    assert_eq!(fixture.read("log"), "first\nsecond\n");
    assert_eq!(fs::read_dir(fixture.path("queue/wait")).unwrap().count(), 0);
    assert_eq!(status_lines(&fixture, false).len(), 4);
}

fn a_killed_waiter_is_ignored_then_removed_by_a_run() {
    let fixture = Fixture::new();
    let (holder, _) = fixture.hold(&[]);
    let mut waiter = fixture.start_child("exit", &["0"]);
    assert!(
        waiter
            .stderr_line()
            .starts_with("cargo-queue: waiting for ")
    );
    let path = fixture.path("queue/wait/1.wait");
    let note = fs::read(&path).expect("a ticket");
    os::kill(waiter.pid());
    assert!(!waiter.finish().status.success());
    assert!(holder.finish().status.success());

    let broken = fixture.path("queue/wait/2.wait");
    fs::write(&broken, [0xff]).unwrap();
    let lines = status_lines(&fixture, false);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(lines[3], "a new run would start");
    assert_eq!(fs::read(&path).unwrap(), note);
    assert!(broken.exists());
    let next = fixture.start_child("exit", &["0"]).finish();
    assert!(next.status.success());
    assert!(next.stderr.is_empty(), "{:?}", next.stderr);
    assert!(!path.exists());
    assert!(!broken.exists());
}

fn a_waiter_runs_with_stderr_closed() {
    let fixture = Fixture::new();
    let (holder, _) = fixture.hold(&[]);
    let (reader, writer) = io::pipe().expect("create a stderr pipe");
    let mut waiter = fixture
        .child("append", &["log", "ran", "7"])
        .stderr(writer)
        .spawn()
        .expect("start the waiter");
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let line = BufReader::new(reader).lines().next();
        // The reader has closed before the holder is released.
        let _ = send.send(line);
    });
    let line = receive
        .recv_timeout(TIMEOUT)
        .expect("receive the waiting notice")
        .expect("a waiting notice")
        .expect("read the waiting notice");
    assert!(line.starts_with("cargo-queue: waiting for "), "{line}");

    assert!(holder.finish().status.success());
    assert_eq!(wait_for_exit(&mut waiter).code(), Some(7));
    assert_eq!(fixture.read("log"), "ran\n");
}

fn the_holder_note_is_cleared_afterwards() {
    let fixture = Fixture::new();
    let holder = fixture.holder();
    let holder = holder.to_str().expect("a UTF-8 path");
    let mut run = fixture.start_child("print-file", &[holder]);
    let writer = run.stdout_line();
    let note = run.stdout_line();
    let pid = run.pid();
    assert!(run.finish().status.success());
    assert!(writer.starts_with(&format!("{pid} ")), "{writer}");
    assert!(note.starts_with(&format!("pid {pid} in ")), "{note}");
    assert!(
        note.ends_with(&format!(": {} {holder}", child_exe())),
        "{note}"
    );
    assert_eq!(
        fs::read_to_string(fixture.holder()).expect("read the note"),
        ""
    );
    assert_eq!(
        fs::read_to_string(fixture.lock()).expect("read the lock"),
        ""
    );
}

fn the_holder_name_stays_on_one_line() {
    let fixture = Fixture::new();
    let argument = "a\nb\rc\x1bd\te";
    let (holder, held) = fixture.hold(&["log", argument]);
    let name = format!(
        "pid {} in {}: {} log a b c d e",
        holder.pid(),
        held.cwd,
        child_exe()
    );
    let note = fs::read_to_string(fixture.holder()).expect("read the holder note");
    let (_, display) = note.split_once('\n').expect("a writer line");
    assert_eq!(display, format!("{name}\n"));

    let status = fixture.start(&["--status"]).finish();
    assert!(status.status.success(), "{:?}", status.stderr);
    assert_eq!(status.stdout.len(), 4, "{:?}", status.stdout);
    assert!(
        status.stdout[1].starts_with(&format!("slot 1: {name} (held for ")),
        "{:?}",
        status.stdout
    );

    let mut waiter = fixture.start_child("exit", &["0"]);
    assert_eq!(
        waiter.stderr_line(),
        format!("cargo-queue: waiting for {name}")
    );
    assert!(holder.finish().status.success());
    assert!(waiter.finish().status.success());
    assert_eq!(fixture.read("log"), format!("{argument}\n"));
}

fn runs_are_recorded_in_a_log_that_exists() {
    let fixture = Fixture::new();
    let log = fixture.path("queue/runs.log");
    assert!(
        fixture
            .start_child("exit", &["0"])
            .finish()
            .status
            .success()
    );
    assert!(!log.exists(), "no run creates the log");

    fs::write(&log, "").expect("start the log");
    let (holder, held) = fixture.hold(&[]);
    let pid = holder.pid().to_string();
    assert!(holder.finish().status.success());
    let failed = fixture.start_child("exit", &["7"]).finish();
    assert_eq!(failed.status.code(), Some(7), "{:?}", failed.stderr);
    let missing = fixture
        .start(&["--", "cargo-queue-test-no-such-command"])
        .finish();
    assert_eq!(missing.status.code(), Some(127), "{:?}", missing.stderr);
    // A nested run takes no slot of its own, so it adds no line.
    let mut nested = fixture.child("exit", &["0"]);
    nested.env("CARGO_QUEUE_HELD", "1");
    assert!(Run::start(nested).finish().status.success());

    let contents = fixture.read("queue/runs.log");
    let runs: Vec<Vec<_>> = contents
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(runs.len(), 3, "{contents}");
    for run in &runs {
        assert_eq!(run.len(), 7, "{contents}");
        // Every time is to the millisecond.
        for time in &run[..3] {
            let (seconds, milliseconds) = time.split_once('.').expect("a fraction");
            seconds.parse::<u64>().expect("whole seconds");
            assert_eq!(milliseconds.len(), 3, "{contents}");
            milliseconds.parse::<u16>().expect("milliseconds");
        }
    }
    let exe = child_exe();
    assert_eq!(
        runs[0][3..],
        ["0", pid.as_str(), held.cwd.as_str(), exe.as_str()],
        "{contents}"
    );
    assert_eq!(runs[1][3], "7", "{contents}");
    assert_eq!(runs[1][6], format!("{exe} 7"), "{contents}");
    assert_eq!(runs[2][3], "127", "{contents}");
    assert_eq!(runs[2][6], "cargo-queue-test-no-such-command", "{contents}");
}

fn log_starts_the_record_and_runs_nothing() {
    let fixture = Fixture::new();
    let log = fixture.queue().join("runs.log");
    let message = format!(
        "cargo-queue: runs are recorded in {}; delete it to stop",
        log.display()
    );
    let started = fixture.start(&["queue", "--log"]).finish();
    assert!(started.status.success(), "{:?}", started.stderr);
    assert_eq!(started.stdout, [message.as_str()]);
    assert_eq!(fs::read_to_string(&log).expect("read the log"), "");
    assert!(!fixture.lock().exists(), "starting the log takes no slot");

    assert!(
        fixture
            .start_child("exit", &["0"])
            .finish()
            .status
            .success()
    );
    let recorded = fs::read_to_string(&log).expect("read the log");
    assert_eq!(recorded.lines().count(), 1, "{recorded}");
    // Asking again keeps what is recorded.
    let again = fixture.start(&["--log"]).finish();
    assert!(again.status.success(), "{:?}", again.stderr);
    assert_eq!(again.stdout, [message.as_str()]);
    assert_eq!(fs::read_to_string(&log).expect("read the log"), recorded);
}

fn a_nested_run_does_not_wait() {
    let fixture = Fixture::new();
    let (holder, _) = fixture.hold(&[]);
    let mut nested = fixture.child("print-args", &["nested"]);
    nested.env("CARGO_QUEUE_HELD", "1");
    let nested = Run::start(nested).finish();
    assert!(nested.status.success());
    assert_eq!(nested.stdout, ["1", r#""nested""#]);
    assert!(nested.stderr.is_empty(), "{:?}", nested.stderr);
    assert!(holder.finish().status.success());
}

fn the_command_sees_the_lock_as_held() {
    let fixture = Fixture::new();
    let run = fixture
        .start_child("print-env", &["CARGO_QUEUE_HELD"])
        .finish();
    assert_eq!(run.stdout, ["1"]);
}

fn exit_codes_follow_the_command_and_shell_conventions() {
    let fixture = Fixture::new();
    let run = fixture.start_child("exit", &["7"]).finish();
    assert_eq!(run.status.code(), Some(7), "{:?}", run.stderr);

    let missing = fixture
        .start(&["--", "cargo-queue-test-no-such-command"])
        .finish();
    assert_eq!(missing.status.code(), Some(127));
    assert!(
        missing.stderr[0].starts_with("cargo-queue: cannot run cargo-queue-test-no-such-command: "),
        "{:?}",
        missing.stderr
    );

    // Neither a Unix executable nor a Windows program.
    fs::write(fixture.path("not-a-program.exe"), "plain text").expect("write a plain file");
    let unstartable = fixture.start(&["--", "./not-a-program.exe"]).finish();
    assert_eq!(
        unstartable.status.code(),
        Some(126),
        "{:?}",
        unstartable.stderr
    );
}

fn processes_left_behind_by_the_command_do_not_hold_the_lock() {
    let fixture = Fixture::new();
    let run = fixture.start_child("leave-behind", &[]).finish();
    let sleeper = run.stdout[0].parse().expect("the sleeper's pid");
    let next = fixture.start_child("exit", &["0"]).finish();
    os::kill(sleeper);
    assert!(next.status.success());
    assert!(next.stderr.is_empty(), "{:?}", next.stderr);
}

/// A sandbox may deny writes to every file in the queue; the locks still
/// work.
fn read_only_lock_and_holder_files_still_queue() {
    let fixture = Fixture::new();
    let _files: Vec<_> = ["gate.lock", "1.lock", "1.holder"]
        .into_iter()
        .map(|name| {
            let path = fixture.queue().join(name);
            fs::write(&path, "").expect("create the file");
            ReadOnly::new(path)
        })
        .collect();

    let (holder, _) = fixture.hold(&[]);
    let mut waiter = fixture.start_child("exit", &["0"]);
    assert_eq!(
        waiter.stderr_line(),
        "cargo-queue: waiting for another build"
    );
    assert!(holder.finish().status.success());
    assert!(waiter.finish().status.success());
}

fn the_cargo_form_runs_cargo_from_the_environment() {
    let fixture = Fixture::new();
    let mut command = fixture.cargo_queue(&[
        "queue",
        "test",
        "--release",
        "--",
        "--nocapture",
        "two words",
        "",
        "first\nsecond",
    ]);
    command.env("CARGO", child_exe()).env(ROLE, "print-args");
    let run = Run::start(command).finish();
    assert!(run.status.success(), "{:?}", run.stderr);
    assert_eq!(
        run.stdout,
        [
            "7",
            r#""test""#,
            r#""--release""#,
            r#""--""#,
            r#""--nocapture""#,
            r#""two words""#,
            r#""""#,
            r#""first\nsecond""#,
        ]
    );
}

fn the_note_names_cargo_without_its_path() {
    let fixture = Fixture::new();
    let holder = fixture.holder();
    let holder = holder.to_str().expect("a UTF-8 path");
    let mut command = fixture.cargo_queue(&["queue", holder]);
    command.env("CARGO", child_exe()).env(ROLE, "print-file");
    let run = Run::start(command).finish();
    assert!(run.status.success(), "{:?}", run.stderr);
    let suffix = format!(": cargo {holder}");
    assert!(run.stdout[1].ends_with(&suffix), "{:?}", run.stdout);
}

fn the_command_form_skips_the_subcommand_name() {
    let fixture = Fixture::new();
    let exe = child_exe();
    let mut command = fixture.cargo_queue(&["queue", "--", &exe, "ran"]);
    command.env(ROLE, "print-args");
    let run = Run::start(command).finish();
    assert!(run.status.success(), "{:?}", run.stderr);
    assert_eq!(run.stdout, ["1", r#""ran""#]);
}

fn help_version_and_usage_errors() {
    let fixture = Fixture::new();
    let help = fixture.start(&["queue", "--help"]).finish();
    assert!(help.status.success());
    assert!(help.stdout.iter().any(|line| line == "Usage:"));

    let version = fixture.start(&["-V"]).finish();
    assert_eq!(
        version.stdout,
        [format!("cargo-queue {}", env!("CARGO_PKG_VERSION"))]
    );

    for args in [&[][..], &["queue"], &["--background", "--"], &["--side"]] {
        let usage = fixture.start(args).finish();
        assert_eq!(usage.status.code(), Some(2), "{args:?}");
        assert!(usage.stderr.iter().any(|line| line == "Usage:"), "{args:?}");
    }
    let toolchain = fixture.start(&["queue", "+nightly", "build"]).finish();
    assert_eq!(toolchain.status.code(), Some(2));
    assert_eq!(
        toolchain.stderr,
        ["cargo-queue: write `cargo +nightly queue ...`, not `cargo queue +nightly ...`"]
    );
    assert!(
        !fixture.lock().exists(),
        "no lock is taken without a command"
    );
}

fn admin_commands_with_stdout_closed() {
    let fixture = Fixture::new();
    for args in [&["--status"][..], &["--help"], &["--version"]] {
        let (reader, writer) = io::pipe().expect("create a stdout pipe");
        drop(reader);
        let output = fixture
            .cargo_queue(args)
            .stdout(writer)
            .output()
            .expect("run with stdout closed");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.starts_with("cargo-queue: "), "{args:?}: {stderr}");
    }
    assert!(!fixture.lock().exists());

    let (reader, writer) = io::pipe().expect("create a stdout pipe");
    drop(reader);
    let output = fixture
        .cargo_queue(&["--setup", "2"])
        .stdout(writer)
        .output()
        .expect("set up with stdout closed");
    assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
    assert!(fixture.lock().exists());
    assert!(fixture.path("queue/2.lock").exists());

    let (reader, writer) = io::pipe().expect("create a stdout pipe");
    drop(reader);
    let output = fixture
        .cargo_queue(&["--log"])
        .stdout(writer)
        .output()
        .expect("start the log with stdout closed");
    assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
    assert!(fixture.path("queue/runs.log").exists());
}

fn errors_keep_their_exit_code_with_stderr_closed() {
    let fixture = Fixture::new();
    for (args, code) in [
        (&[][..], 2),
        (&["--status", "test"][..], 2),
        (&["--", "cargo-queue-test-no-such-command"][..], 127),
    ] {
        let (reader, writer) = io::pipe().expect("create a stderr pipe");
        drop(reader);
        let output = fixture
            .cargo_queue(args)
            .stderr(writer)
            .output()
            .expect("run with stderr closed");
        assert_eq!(output.status.code(), Some(code), "{args:?}");
    }
}

fn status_shows_the_queue_and_changes_nothing() {
    let fixture = Fixture::new();
    let at = format!("queue: {}", fixture.queue().display());
    let fresh = fixture.start(&["queue", "--status"]).finish();
    assert!(fresh.status.success(), "{:?}", fresh.stderr);
    assert_eq!(fresh.stdout[0], at);
    assert_eq!(
        fresh.stdout.last().map(String::as_str),
        Some(
            "a new run would start if it can create the queue's files; \
             where it cannot, run `cargo-queue --setup` outside the sandbox first"
        )
    );
    assert!(!fixture.lock().exists(), "status creates nothing");

    let (holder, held) = fixture.hold(&[]);
    let status = fixture.start(&["--status"]).finish();
    assert!(status.status.success(), "{:?}", status.stderr);
    let slot = format!(
        "slot 1: pid {} in {}: {} (held for ",
        holder.pid(),
        held.cwd,
        child_exe()
    );
    assert_eq!(status.stdout[0], at);
    assert!(status.stdout[1].starts_with(&slot), "{:?}", status.stdout);
    assert!(
        status.stdout[2].starts_with("memory: "),
        "{:?}",
        status.stdout
    );
    assert_eq!(status.stdout[3], "a new run would wait for a free slot");

    // Asked from inside a queued command, where a nested run does not wait.
    let mut inside = fixture.cargo_queue(&["--status"]);
    inside.env("CARGO_QUEUE_HELD", "1");
    let inside = Run::start(inside).finish();
    assert!(inside.status.success(), "{:?}", inside.stderr);
    assert!(inside.stdout[1].starts_with(&slot), "{:?}", inside.stdout);
    assert_eq!(
        inside.stdout[3],
        "a run started here would start at once (inside a queued command)"
    );
    assert!(holder.finish().status.success());
}

fn side_without_setup_uses_only_numbered_slots() {
    let fixture = Fixture::new();
    let (run, _) = fixture.hold_with_options(&["--side"], &[]);
    let lines = status_lines(&fixture, false);
    assert_eq!(lines.len(), 4);
    assert!(lines[1].starts_with(&format!("slot 1: pid {} ", run.pid())));
    assert_eq!(lines[3], "a new run would wait for a free slot");
    assert!(run.finish().status.success());
    assert!(!fixture.path("queue/side.lock").exists());
    assert!(!fixture.path("queue/side.holder").exists());
}

fn setup_alone_adds_and_removes_the_side_slot() {
    let fixture = Fixture::new();
    let dir = fixture.queue();
    let setup = fixture.start(&["--setup", "2", "--side"]).finish();
    assert!(setup.status.success(), "{:?}", setup.stderr);
    assert_eq!(
        setup.stdout,
        [format!(
            "cargo-queue: {} has 2 slots and a side slot",
            dir.display()
        )]
    );
    let (side, _) = fixture.hold_with_options(&["--side"], &[]);
    let before = fixture.read("queue/side.holder");
    assert!(before.starts_with(&format!("{} ", side.pid())));
    let refused = fixture.start(&["--setup"]).finish();
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stderr[0].starts_with("cargo-queue: side slot is in use"));
    assert!(dir.join("2.lock").exists());
    assert_eq!(fixture.read("queue/side.holder"), before);
    let keep = fixture.start(&["--side", "--setup"]).finish();
    assert!(keep.status.success(), "{:?}", keep.stderr);
    assert_eq!(
        keep.stdout,
        [format!(
            "cargo-queue: {} has 1 slot and a side slot",
            dir.display()
        )]
    );
    assert!(!dir.join("2.lock").exists());
    assert_eq!(fixture.read("queue/side.holder"), before);
    assert!(side.finish().status.success());
    assert!(fs::read(dir.join("side.holder")).unwrap().is_empty());
    assert!(fs::read(dir.join("side.lock")).unwrap().is_empty());
    assert!(fixture.start(&["--setup"]).finish().status.success());
    assert!(!dir.join("side.lock").exists());
    assert!(!dir.join("side.holder").exists());
    assert_eq!(status_lines(&fixture, false).len(), 4);
}

fn the_side_slot_leaves_main_free_and_falls_back_when_busy() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .start(&["--setup", "--side"])
            .finish()
            .status
            .success()
    );
    assert!(fixture.start(&["--log"]).finish().status.success());
    let idle = status_lines(&fixture, false);
    assert_eq!(idle[1..3], ["slot 1: free", "side slot: free"]);
    assert!(idle[3].starts_with("memory: "));
    assert_eq!(
        idle[4..],
        ["a new run with --side would start", "a new run would start"]
    );
    let _read_only = ReadOnly::new(fixture.path("queue/side.lock"));
    let (side, held) = fixture.hold_with_options(&["--side"], &[]);
    let busy = status_lines(&fixture, false);
    assert_eq!(busy[1], "slot 1: free");
    let prefix = format!(
        "side slot: pid {} in {}: {} (held for ",
        side.pid(),
        held.cwd,
        child_exe()
    );
    assert!(busy[2].starts_with(&prefix), "{busy:?}");
    assert_eq!(busy[4..], idle[4..]);
    let nested = status_lines(&fixture, true);
    assert_eq!(nested.len(), 5);
    assert!(nested[2].starts_with(&prefix));
    assert_eq!(
        nested[4],
        "a run started here would start at once (inside a queued command)"
    );
    let (main, _) = fixture.hold_with_options(&["--side"], &[]);
    let full = status_lines(&fixture, false);
    assert!(full[1].starts_with(&format!("slot 1: pid {} ", main.pid())));
    assert!(full[2].starts_with(&prefix));
    assert_eq!(
        full[4..],
        [
            "a new run with --side would wait for a free slot",
            "a new run would wait for a free slot"
        ]
    );
    let mut nested = fixture.cargo_queue(&["queue", "--side", "test", "--side"]);
    nested
        .env("CARGO_QUEUE_HELD", "1")
        .env("CARGO", child_exe())
        .env(ROLE, "print-args");
    let nested = Run::start(nested).finish();
    assert!(nested.status.success());
    assert_eq!(nested.stdout, ["2", r#""test""#, r#""--side""#]);
    assert!(main.finish().status.success());
    let side_pid = side.pid().to_string();
    assert!(side.finish().status.success());
    let log = fixture.read("queue/runs.log");
    assert_eq!(log.lines().count(), 2);
    let fields: Vec<_> = log.lines().last().unwrap().split('\t').collect();
    assert_eq!(fields.len(), 7);
    assert_eq!(fields[4], side_pid);
    assert_eq!(fields[6], child_exe());
}

fn only_side_waiters_name_the_busy_side_slot() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .start(&["--setup", "--side"])
            .finish()
            .status
            .success()
    );
    let (side, _) = fixture.hold_with_options(&["--side"], &[]);
    let (main, _) = fixture.hold(&[]);
    let main_name = fixture
        .read("queue/1.holder")
        .lines()
        .nth(1)
        .unwrap()
        .to_owned();
    let side_name = fixture
        .read("queue/side.holder")
        .lines()
        .nth(1)
        .unwrap()
        .to_owned();
    let mut plain = fixture.start_child("exit", &["0"]);
    assert_eq!(
        plain.stderr_line(),
        format!("cargo-queue: waiting for {main_name}")
    );
    let mut light = Run::start(fixture.child_with_options(&["--side"], "exit", &["0"]));
    assert_eq!(
        light.stderr_line(),
        format!("cargo-queue: waiting for 2 runs: {main_name}; {side_name}")
    );
    assert!(main.finish().status.success());
    assert!(plain.finish().status.success());
    assert!(light.finish().status.success());
    assert!(side.finish().status.success());
}

fn status_setup_and_log_reject_trailing_arguments() {
    let fixture = Fixture::new();
    for (args, option, argument) in [
        (&["queue", "--status", "test"][..], "--status", "test"),
        (&["--setup", "2", "test"][..], "--setup", "test"),
        (&["--setup", "--side", "2"][..], "--setup", "2"),
        (&["--setup", "2", "--side", "extra"][..], "--setup", "extra"),
        (&["queue", "--log", "test"][..], "--log", "test"),
        (&["--status", "a\nb"][..], "--status", r"a\nb"),
        (&["--setup", "2", "a\r\nb"][..], "--setup", r"a\r\nb"),
    ] {
        let run = fixture.start(args).finish();
        assert_eq!(run.status.code(), Some(2), "{args:?}");
        assert!(run.stdout.is_empty(), "{args:?}: {:?}", run.stdout);
        assert_eq!(
            run.stderr,
            [format!(
                "cargo-queue: {option} takes no further arguments; `{argument}` was not run"
            )]
        );
    }
    assert!(!fixture.path("queue/gate.lock").exists());
    assert!(!fixture.lock().exists());
    assert!(!fixture.path("queue/runs.log").exists());
}

fn setup_takes_a_number_of_slots() {
    let fixture = Fixture::new();
    for slots in ["0", "two", "-1"] {
        let run = fixture.start(&["--setup", slots]).finish();
        assert_eq!(run.status.code(), Some(2), "{slots}");
        assert_eq!(
            run.stderr,
            [format!(
                "cargo-queue: --setup takes a number of slots from 1 up, not {slots}"
            )]
        );
    }
}

fn setup_names_the_wait_directory_it_cannot_create() {
    let fixture = Fixture::new();
    let wait = fixture.queue().join("wait");
    fs::write(&wait, "keep").unwrap();
    let run = fixture.start(&["--setup"]).finish();
    assert_eq!(run.status.code(), Some(1));
    let expected = format!("cargo-queue: cannot create {} (", wait.display());
    assert!(run.stderr[0].starts_with(&expected), "{:?}", run.stderr);
    assert_eq!(fs::read_to_string(wait).unwrap(), "keep");
    assert!(!fixture.lock().exists());
}

fn setup_sets_the_slots_and_runs_nothing() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let files = || {
        let mut files: Vec<_> = fs::read_dir(&queue)
            .expect("list the queue")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        files.sort();
        files
    };
    for _ in 0..2 {
        let run = fixture.start(&["queue", "--setup", "3"]).finish();
        assert!(run.status.success(), "{:?}", run.stderr);
        assert_eq!(
            run.stdout,
            [format!("cargo-queue: {} has 3 slots", queue.display())]
        );
    }
    assert_eq!(files(), ["1.lock", "2.lock", "3.lock", "gate.lock", "wait"]);

    // Slot 1 stays, so its run does not stand in the way.
    let (holder, _) = fixture.hold(&[]);
    let run = fixture.start(&["--setup"]).finish();
    assert_eq!(
        run.stdout,
        [format!("cargo-queue: {} has 1 slot", queue.display())]
    );
    assert_eq!(files(), ["1.holder", "1.lock", "gate.lock", "wait"]);
    assert!(holder.finish().status.success());
}
