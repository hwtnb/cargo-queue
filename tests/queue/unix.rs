//! Unix: signals reach the command, and the sandbox and `--background`
//! behavior of Unix systems.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use libtest_mimic::Trial;

use crate::child::ROLE;
use crate::support::{Fixture, Run, TIMEOUT, child_exe, wait_until};

pub fn trials() -> Vec<Trial> {
    let trials = trials![
        dropping_an_unfinished_run_stops_its_command,
        an_exit_timeout_stops_the_command,
        an_output_timeout_stops_the_pipe_holder,
        the_command_receives_non_utf8_arguments,
        a_command_ended_by_a_signal_exits_with_128_plus_its_number,
        sigterm_reaches_the_command_and_the_lock_outlasts_it,
        killing_the_wrapper_frees_the_slot_while_its_command_still_runs,
        foreground_ctrl_c_reaches_the_command_once,
        pid_sigint_outside_the_foreground_reaches_the_command_once,
        ctrl_c_during_startup_never_leaves_the_command_running,
        a_signal_during_startup_never_leaves_the_command_running,
        a_stopped_command_keeps_the_lock,
        a_stopped_waiter_keeps_its_ticket_but_cannot_block_the_queue,
        a_run_without_a_ticket_yields_to_visible_waiters,
        an_unreadable_ticket_is_left_in_place,
        a_named_pipe_in_place_of_a_ticket_holds_no_run_up,
        an_unreadable_wait_directory_does_not_disable_slot_locks,
        a_side_run_can_use_a_read_only_queue,
        a_missing_lock_file_in_a_read_only_directory_is_explained,
        a_new_log_is_for_its_owner_alone,
        a_named_pipe_in_place_of_the_log_holds_no_run_up,
        a_log_refused_by_a_read_only_directory_says_where_to_create_it,
        background,
    ];
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let trials = trials
        .into_iter()
        .chain(trials![an_executable_without_a_shebang_fails_to_start])
        .collect();
    #[cfg(target_os = "macos")]
    let trials = trials
        .into_iter()
        .chain(trials![
            background_inherits_dyld_environment,
            background_preserves_exit_codes,
        ])
        .collect();
    trials
}

fn a_new_log_is_for_its_owner_alone() {
    let fixture = Fixture::new();
    let log = fixture.path("queue/runs.log");
    assert!(fixture.start(&["--log"]).finish().status.success());
    let mode = || {
        let permissions = fs::metadata(&log).expect("read the mode").permissions();
        permissions.mode() & 0o777
    };
    assert_eq!(mode(), 0o600);

    // A record the user opened to others stays as they left it.
    fs::set_permissions(&log, Permissions::from_mode(0o644)).expect("open the log to others");
    assert!(fixture.start(&["--log"]).finish().status.success());
    assert!(
        fixture
            .start_child("exit", &["0"])
            .finish()
            .status
            .success()
    );
    assert_eq!(mode(), 0o644);
    assert_eq!(fixture.read("queue/runs.log").lines().count(), 1);
}

fn make_pipe(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("a path without NUL");
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn a_named_pipe_in_place_of_the_log_holds_no_run_up() {
    let fixture = Fixture::new();
    let log = fixture.path("queue/runs.log");
    make_pipe(&log);

    // Opening the pipe for writing would wait for a reader that never comes.
    let run = fixture
        .start_child("exit", &["3"])
        .finish_with_timeout(TIMEOUT)
        .expect("the run ends without a reader");
    assert_eq!(run.status.code(), Some(3), "{:?}", run.stderr);
    let refused = fixture
        .start(&["--log"])
        .finish_with_timeout(TIMEOUT)
        .expect("--log ends without a reader");
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        refused.stderr,
        [format!(
            "cargo-queue: {} is not a regular file",
            log.display()
        )]
    );

    // With a reader the pipe opens, and is still no record to write to.
    let mut reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&log)
        .expect("open the pipe for reading");
    let run = fixture
        .start_child("exit", &["0"])
        .finish_with_timeout(TIMEOUT)
        .expect("the run ends with a reader");
    assert!(run.status.success(), "{:?}", run.stderr);
    let mut written = Vec::new();
    match reader.read_to_end(&mut written) {
        Ok(_) => {}
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}"),
    }
    assert!(written.is_empty(), "{written:?}");
}

fn a_log_refused_by_a_read_only_directory_says_where_to_create_it() {
    let fixture = Fixture::new();
    let _sealed = Sealed::new(fixture.path("queue"));
    let run = fixture.start(&["--log"]).finish();
    assert_eq!(run.status.code(), Some(1));
    let message = &run.stderr[0];
    let expected = format!(
        "cargo-queue: cannot create {} (",
        fixture.path("queue/runs.log").display()
    );
    assert!(message.starts_with(&expected), "{message}");
    assert!(
        message.ends_with("); run `cargo-queue --log` outside the sandbox"),
        "{message}"
    );
}

/// Observes exit without reaping the group leader. Its PID cannot be reused
/// while a later output timeout can still signal the group by that number.
pub fn run_has_exited(pid: u32) -> bool {
    run_has_event(pid, libc::WEXITED)
}

fn run_has_event(pid: u32, event: libc::c_int) -> bool {
    // SAFETY: A zeroed siginfo_t is valid and lets us detect no status.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    // SAFETY: `info` is writable and `pid` is the specific child we spawned.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &raw mut info,
            event | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == 0 {
        return info.si_signo == libc::SIGCHLD;
    }
    let error = io::Error::last_os_error();
    assert_eq!(
        error.kind(),
        io::ErrorKind::Interrupted,
        "poll cargo-queue: {error}"
    );
    false
}

pub fn kill_run_group(pid: u32) -> io::Result<()> {
    let pgid = libc::pid_t::try_from(pid).expect("a process group ID");
    // SAFETY: Run started a group with this PID; its leader is still unreaped.
    let result = unsafe { libc::killpg(pgid, libc::SIGKILL) };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(())
}

/// The connection stays open for the lifetime of the command. Closing the
/// test end also releases the command if the test fails.
pub fn hold_connection(path: &str) -> i32 {
    let mut stream = UnixStream::connect(path).expect("connect to the test");
    stream
        .set_read_timeout(Some(TIMEOUT))
        .expect("bound the role's lifetime");
    println!("ready");
    assert_eq!(stream.read(&mut [0]).expect("wait for the test"), 0);
    0
}

#[expect(
    clippy::zombie_processes,
    reason = "the pipe holder must outlive this command"
)]
pub fn leave_stdout_open(path: &str) -> i32 {
    Command::new(child_exe())
        .env(ROLE, "hold-connection")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the pipe holder");
    0
}

fn run_with_liveness_connection(fixture: &Fixture, role: &str) -> (Run, UnixStream) {
    let path = fixture.path("alive");
    let listener = UnixListener::bind(&path).expect("listen for the command");
    let mut run = fixture.start_child(role, &[path.to_str().expect("a UTF-8 path")]);
    assert_eq!(run.stdout_line(), "ready");
    let (stream, _) = listener.accept().expect("accept the command's connection");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("bound the cleanup check");
    (run, stream)
}

fn dropping_an_unfinished_run_stops_its_command() {
    for kill_wrapper in [false, true] {
        let fixture = Fixture::new();
        let (run, mut liveness) = run_with_liveness_connection(&fixture, "hold-connection");
        let pid = run.pid();
        if kill_wrapper {
            kill(pid);
            assert!(wait_until(Instant::now() + TIMEOUT, || run_has_exited(pid)));
        }

        // A timeout reading a line unwinds the test before it can call finish.
        drop(run);
        assert_eq!(liveness.read(&mut [0]).expect("the command should stop"), 0);
        assert!(!is_alive(&pid.to_string()), "cargo-queue was not reaped");
    }
}

fn an_exit_timeout_stops_the_command() {
    let fixture = Fixture::new();
    let (run, mut liveness) = run_with_liveness_connection(&fixture, "hold-connection");
    let pid = run.pid();
    let result = run.finish_with_timeout(Duration::ZERO);
    assert_eq!(result.err().as_deref(), Some("cargo-queue did not finish"));
    assert!(!is_alive(&pid.to_string()), "cargo-queue was not reaped");
    assert_eq!(liveness.read(&mut [0]).expect("the command should stop"), 0);
}

fn an_output_timeout_stops_the_pipe_holder() {
    let fixture = Fixture::new();
    let (run, mut liveness) = run_with_liveness_connection(&fixture, "leave-stdout-open");
    let pid = run.pid();
    assert!(wait_until(Instant::now() + TIMEOUT, || run_has_exited(pid)));

    let result = run.finish_with_timeout(Duration::from_millis(100));
    assert_eq!(
        result.err().as_deref(),
        Some("cargo-queue stdout stayed open after exit")
    );
    assert!(!is_alive(&pid.to_string()), "cargo-queue was not reaped");
    assert_eq!(
        liveness
            .read(&mut [0])
            .expect("the pipe holder should stop"),
        0
    );
}

fn the_command_receives_non_utf8_arguments() {
    let fixture = Fixture::new();
    let mut command = fixture.child("print-args", &[]);
    command.arg(OsStr::from_bytes(b"non-\xff-utf8"));
    let run = Run::start(command).finish();
    assert!(run.status.success(), "{:?}", run.stderr);
    assert_eq!(run.stdout, ["1", r#""non-\xFF-utf8""#]);
}

pub fn kill(pid: u32) {
    send_signal(pid, "KILL");
}

fn send_signal(pid: impl ToString, signal: &str) {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} failed");
}

fn is_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .expect("run kill")
        .success()
}

/// Starts `script` under cargo-queue and returns once it printed its first
/// line.
fn start_script(fixture: &Fixture, script: &str) -> (Run, String) {
    let mut run = fixture.start(&["--", "sh", "-c", script]);
    let first = run.stdout_line();
    (run, first)
}

fn a_command_ended_by_a_signal_exits_with_128_plus_its_number() {
    let fixture = Fixture::new();
    let run = fixture.start(&["--", "sh", "-c", "kill -TERM $$"]).finish();
    assert_eq!(run.status.code(), Some(128 + 15));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn an_executable_without_a_shebang_fails_to_start() {
    let fixture = Fixture::new();
    let script = fixture.path("no-shebang");
    fs::write(&script, "exit 7\n").expect("write a script without a shebang");
    fs::set_permissions(&script, Permissions::from_mode(0o755))
        .expect("make the script executable");

    // On Linux GNU, adding a pre_exec hook makes Rust fall back to execvp,
    // which would run this file through a shell and return 7 instead.
    let run = fixture.start(&["--", "./no-shebang"]).finish();
    assert_eq!(run.status.code(), Some(126), "{:?}", run.stderr);
}

/// Keep the waiter from taking the slot while we check its lock.
fn hold_gate(fixture: &Fixture) -> File {
    let gate = File::open(fixture.queue().join("gate.lock")).expect("open the gate");
    assert!(wait_until(Instant::now() + TIMEOUT, || {
        match gate.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(error)) => panic!("lock the gate: {error}"),
        }
    }));
    gate
}

fn check_locks_released(fixture: &Fixture) {
    for path in [fixture.queue().join("gate.lock"), fixture.lock()] {
        File::open(&path)
            .expect("open the lock")
            .try_lock()
            .unwrap_or_else(|error| panic!("lock {} after both runs: {error}", path.display()));
    }
}

fn sigterm_reaches_the_command_and_the_lock_outlasts_it() {
    let fixture = Fixture::new();
    // The trap waits for EOF from finish(). EOF without TERM fails the command.
    let script = "trap 'echo terminating; read -r release; echo exited >> log; exit 0' TERM; \
                  echo started; read -r release; exit 86";
    let (mut holder, started) = start_script(&fixture, script);
    assert_eq!(started, "started");
    let waiter = waiting_command(&fixture);
    let gate = hold_gate(&fixture);
    send_signal(holder.pid(), "TERM");
    assert_eq!(holder.stdout_line(), "terminating");
    let during_term = File::open(fixture.lock())
        .expect("open the slot")
        .try_lock();
    drop(gate);

    let held = holder.finish();
    let waited = waiter.finish();
    assert!(
        matches!(during_term, Err(TryLockError::WouldBlock)),
        "expected WouldBlock during SIGTERM, got {during_term:?}"
    );
    // The trap's `exit 0`: cargo-queue waited for the command instead of dying.
    assert_eq!(held.status.code(), Some(0));
    assert!(waited.status.success());
    assert_eq!(fixture.read("log"), "exited\nwaiter\n");
    check_locks_released(&fixture);
}

fn killing_the_wrapper_frees_the_slot_while_its_command_still_runs() {
    let fixture = Fixture::new();
    assert!(fixture.start(&["--log"]).finish().status.success());
    let (holder, _) = fixture.hold(&["log", "first"]);
    let mut waiter = fixture.start_child("hold", &["log", "second"]);
    assert!(
        waiter
            .stderr_line()
            .starts_with("cargo-queue: waiting for ")
    );

    let gate = hold_gate(&fixture);
    let slot = File::open(fixture.lock()).expect("open the slot");
    let killed = holder.pid();
    kill(killed);
    let deadline = Instant::now() + TIMEOUT;
    assert!(wait_until(deadline, || run_has_exited(killed)));
    let stale = fixture.read("queue/1.holder");
    assert!(stale.starts_with(&format!("{killed} ")), "{stale}");
    slot.try_lock()
        .expect("the killed wrapper released the slot");
    slot.unlock().expect("let the waiter take the slot");
    drop(gate);

    let pid = waiter.pid().to_string();
    waiter
        .stdout_line()
        .parse::<u32>()
        .expect("the waiter's command pid");
    let note = fixture.read("queue/1.holder");
    assert!(note.starts_with(&format!("{pid} ")), "{note}");
    assert!(matches!(slot.try_lock(), Err(TryLockError::WouldBlock)));
    // Only now give the first command EOF. It can still write while the
    // second command holds the slot.
    assert!(!fixture.path("log").exists());
    assert_eq!(holder.finish().status.signal(), Some(libc::SIGKILL));
    assert_eq!(fixture.read("log"), "first\n");
    assert!(waiter.finish().status.success());
    assert_eq!(fixture.read("log"), "first\nsecond\n");
    let log = fixture.read("queue/runs.log");
    assert_eq!(log.lines().count(), 1, "{log}");
    let fields: Vec<_> = log.split('\t').collect();
    assert_eq!(fields.len(), 7, "{log}");
    assert_eq!(fields[3..5], ["0", pid.as_str()], "{log}");
    check_locks_released(&fixture);
}

/// Keeps stdout and stderr on pipes so Ctrl-C reaches the process group
/// through the terminal without mixing terminal input with the test output.
fn start_in_terminal(mut command: Command) -> (Run, File) {
    // SAFETY: openpty writes two descriptors into valid storage; passing
    // null for the optional outputs uses the terminal's default settings.
    let (master, slave) = unsafe {
        let mut master = -1;
        let mut slave = -1;
        if libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        ) != 0
        {
            panic!("open a pseudo-terminal: {}", io::Error::last_os_error());
        }
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    // SAFETY: Both descriptors remain open. The terminal attributes are
    // initialized by tcgetattr before they are read or changed.
    unsafe {
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        }
        let fd = slave.as_raw_fd();
        let mut settings = std::mem::zeroed::<libc::termios>();
        assert_eq!(libc::tcgetattr(fd, &mut settings), 0);
        // macOS drains the terminal on session exit. Keep Ctrl-C from
        // echoing into the master, which these tests only write to.
        settings.c_lflag = (settings.c_lflag | libc::ISIG) & !libc::ECHO;
        settings.c_cc[libc::VINTR] = 3;
        assert_eq!(libc::tcsetattr(fd, libc::TCSANOW, &settings), 0);
    }
    command.stdin(slave);
    // SAFETY: The hook only calls into the kernel. The child has already
    // opened the slave as stdin. TIOCSCTTY makes this the foreground group.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (Run::start_with_output_pipes(command), master)
}

const INTERRUPT_SCRIPT: &str = r#"
    trap 'echo interrupted >> log; echo interrupted; interrupted=1' INT
    trap 'echo supervised' TERM
    echo ready
    attempt=0
    while [ "$attempt" -lt 1000 ]; do
        if [ -n "$interrupted" ] && [ -f release ]; then
            sleep 0.25
            echo exited >> log
            exit 0
        fi
        attempt=$((attempt + 1))
        sleep 0.03
    done
    exit 86"#;

fn waiting_command(fixture: &Fixture) -> Run {
    let mut waiter = fixture.start_child("append", &["log", "waiter"]);
    assert!(
        waiter
            .stderr_line()
            .starts_with("cargo-queue: waiting for ")
    );
    waiter
}

fn check_single_interrupt(fixture: &Fixture, holder: Run, waiter: Run) {
    fs::write(fixture.path("release"), "").expect("let the command exit");
    let finished = holder.finish();
    assert!(finished.status.success(), "{:?}", finished.stderr);
    assert!(waiter.finish().status.success());
    assert_eq!(fixture.read("log"), "interrupted\nexited\nwaiter\n");
}

fn foreground_ctrl_c_reaches_the_command_once() {
    let fixture = Fixture::new();
    let command = fixture.cargo_queue(&["--", "sh", "-c", INTERRUPT_SCRIPT]);
    let (mut holder, mut terminal) = start_in_terminal(command);
    assert_eq!(holder.stdout_line(), "ready");
    let waiter = waiting_command(&fixture);

    // The child can print before spawn returns in the wrapper. Wait for
    // a forwarded SIGTERM to make sure supervision has reached the loop.
    send_signal(holder.pid(), "TERM");
    assert_eq!(holder.stdout_line(), "supervised");

    // Let the child handle the terminal's signal before the wrapper makes
    // its forwarding decision, so two SIGINTs cannot merge into one.
    let pid = holder.pid();
    let resume = ResumeOnDrop(pid);
    send_signal(pid, "STOP");
    assert!(wait_until(Instant::now() + TIMEOUT, || {
        run_has_event(pid, libc::WSTOPPED)
    }));
    terminal.write_all(b"\x03").expect("type Ctrl-C");
    assert_eq!(holder.stdout_line(), "interrupted");
    drop(resume);
    // Supervision checks a ready SIGINT before forwarding a ready SIGTERM.
    send_signal(pid, "TERM");
    assert_eq!(holder.stdout_line(), "supervised");
    check_single_interrupt(&fixture, holder, waiter);
}

struct ResumeOnDrop(u32);

impl Drop for ResumeOnDrop {
    fn drop(&mut self) {
        // SAFETY: The test still owns the unreaped cargo-queue process.
        unsafe { libc::kill(self.0 as libc::pid_t, libc::SIGCONT) };
    }
}

fn pid_sigint_outside_the_foreground_reaches_the_command_once() {
    let fixture = Fixture::new();
    let (mut holder, ready) = start_script(&fixture, INTERRUPT_SCRIPT);
    assert_eq!(ready, "ready");
    let waiter = waiting_command(&fixture);

    send_signal(holder.pid(), "INT");
    assert_eq!(holder.stdout_line(), "interrupted");
    check_single_interrupt(&fixture, holder, waiter);
}

/// Samples Ctrl-C across launch, with the exact pre-fork case covered by
/// the supervision unit test.
fn ctrl_c_during_startup_never_leaves_the_command_running() {
    let fixture = Fixture::new();
    let mut interrupted_command = false;
    for attempt in 0.. {
        if attempt >= 10 && interrupted_command {
            break;
        }
        assert!(attempt < 100, "no Ctrl-C arrived after startup");
        let pidfile = format!("pty-pid-{attempt}");
        let script = format!("echo $$ > {pidfile}; exec sleep 30");
        let command = fixture.cargo_queue(&["--", "sh", "-c", &script]);
        let (run, mut terminal) = start_in_terminal(command);
        thread::sleep(Duration::from_millis(5 * attempt));
        terminal
            .write_all(b"\x03")
            .expect("type Ctrl-C during launch");
        let status = run.finish().status;
        match (status.signal(), status.code()) {
            (Some(libc::SIGINT), _) => {}
            (_, Some(130)) => interrupted_command = true,
            _ => panic!("attempt {attempt}: {status:?}"),
        }
        let pid = fixture.read(&pidfile);
        assert!(pid.trim().is_empty() || !is_alive(pid.trim()));
    }
}

/// Sends SIGTERM at spread-out moments of startup. Measured on an M-series
/// Mac, a signal sent at once always ends cargo-queue before it catches
/// signals, and one sent 10 ms later always reaches the command. The window
/// between catching signals and starting the command lasts microseconds, so
/// this test cannot single it out; `supervise` keeps that order by design.
/// A loaded machine starts more slowly, so the delays keep growing until a
/// signal has reached the command at least once.
fn a_signal_during_startup_never_leaves_the_command_running() {
    let fixture = Fixture::new();
    let mut forwarded = 0;
    for attempt in 0.. {
        if attempt >= 20 && forwarded > 0 {
            break;
        }
        assert!(attempt < 100, "no signal arrived after startup");
        let pidfile = format!("pid-{attempt}");
        let script = format!("echo $$ > {pidfile}; exec sleep 30");
        let run = fixture.start(&["--", "sh", "-c", &script]);
        thread::sleep(Duration::from_millis(5 * attempt));
        send_signal(run.pid(), "TERM");
        let status = run.finish().status;
        // Either cargo-queue died before it caught signals, and so before it
        // started the command, or the command received the signal.
        match (status.signal(), status.code()) {
            (Some(15), _) => {}
            (_, Some(143)) => forwarded += 1,
            _ => panic!("attempt {attempt}: {status:?}"),
        }
        let pid = fixture.read(&pidfile);
        let pid = pid.trim();
        assert!(
            pid.is_empty() || !is_alive(pid),
            "attempt {attempt}: command {pid} outlived cargo-queue"
        );
    }
}

fn a_stopped_command_keeps_the_lock() {
    let fixture = Fixture::new();
    let (holder, held) = fixture.hold(&[]);
    send_signal(held.pid, "STOP");
    let mut waiter = fixture.start_child("exit", &["0"]);
    assert!(
        waiter
            .stderr_line()
            .starts_with("cargo-queue: waiting for ")
    );
    send_signal(held.pid, "CONT");
    assert!(holder.finish().status.success());
    assert!(waiter.finish().status.success());
}

fn a_stopped_waiter_keeps_its_ticket_but_cannot_block_the_queue() {
    check_stopped_waiter(false);
}

fn a_run_without_a_ticket_yields_to_visible_waiters() {
    check_stopped_waiter(true);
}

fn check_stopped_waiter(read_only: bool) {
    let fixture = Fixture::new();
    let (holder, held) = fixture.hold(&[]);
    let head = waiting_command(&fixture);
    // Stop between polls. A stopped gate holder would prevent all checks.
    let gate = hold_gate(&fixture);
    let resume = ResumeOnDrop(head.pid());
    send_signal(head.pid(), "STOP");
    assert!(wait_until(Instant::now() + TIMEOUT, || run_has_event(
        head.pid(),
        libc::WSTOPPED
    )));
    drop(gate);
    assert!(holder.finish().status.success());

    let ticket = fixture.path("queue/wait/1.wait");
    let note = fs::read(&ticket).unwrap();
    let sealed = read_only.then(|| Sealed::new(fixture.path("queue/wait")));
    let status = fixture.start(&["--status"]).finish();
    assert!(status.status.success());
    assert_eq!(status.stdout[1], "slot 1: free");
    assert_eq!(status.stdout[4], "a new run would wait for an earlier run");
    let start = Instant::now();
    let mut next = fixture.start_child("append", &["log", "next"]);
    assert_eq!(
        next.stderr_line(),
        format!(
            "cargo-queue: waiting for pid {} in {}: {} log waiter (it joined the queue earlier)",
            head.pid(),
            held.cwd,
            child_exe()
        )
    );
    let second = fixture.path("queue/wait/2.wait");
    assert_eq!(second.is_file(), !read_only);
    assert!(next.finish().status.success());
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert_eq!(fs::read(&ticket).unwrap(), note);
    assert!(!second.exists());
    drop(sealed);
    drop(resume);
    assert!(head.finish().status.success());
    assert!(!ticket.exists());
    assert_eq!(fixture.read("log"), "next\nwaiter\n");
}

fn an_unreadable_ticket_is_left_in_place() {
    let fixture = Fixture::new();
    let (holder, _) = fixture.hold(&[]);
    let first = waiting_command(&fixture);
    let ticket = fixture.path("queue/wait/1.wait");
    let note = fs::read(&ticket).unwrap();
    let mode = fs::metadata(&ticket).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
    fs::set_permissions(&ticket, Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        fs::read(&ticket).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let mut next = fixture.start_child("append", &["log", "next"]);
    assert!(next.stderr_line().starts_with("cargo-queue: waiting for "));
    assert!(wait_until(Instant::now() + TIMEOUT, || fixture
        .path("queue/wait/2.wait")
        .exists()));
    fs::set_permissions(&ticket, mode).expect("the unreadable ticket must survive");
    assert_eq!(fs::read(ticket).unwrap(), note);
    assert!(holder.finish().status.success());
    assert!(first.finish().status.success());
    assert!(next.finish().status.success());
    assert_eq!(fixture.read("log"), "waiter\nnext\n");
}

fn a_named_pipe_in_place_of_a_ticket_holds_no_run_up() {
    let fixture = Fixture::new();
    assert!(fixture.start(&["--setup"]).finish().status.success());
    let pipe = fixture.path("queue/wait/1.wait");
    make_pipe(&pipe);
    let status = fixture.start(&["--status"]).finish();
    assert!(status.status.success());
    assert_eq!(status.stdout[3], "a new run would start");
    let run = fixture.start_child("exit", &["3"]).finish();
    assert_eq!(run.status.code(), Some(3));
    assert!(fs::metadata(pipe).unwrap().file_type().is_fifo());
}

fn an_unreadable_wait_directory_does_not_disable_slot_locks() {
    let fixture = Fixture::new();
    assert!(fixture.start(&["--setup"]).finish().status.success());
    let dir = fixture.path("queue/wait");
    let _sealed = Sealed::new(dir.clone());
    fs::set_permissions(&dir, Permissions::from_mode(0o000)).expect("deny directory access");
    assert!(fs::read_dir(dir).is_err());
    let (holder, _) = fixture.hold(&["log", "holder"]);
    let status = fixture.start(&["--status"]).finish();
    assert!(status.status.success());
    assert_eq!(status.stdout[2], "waiting: unavailable");
    assert_eq!(status.stdout[4], "a new run would wait for a free slot");
    let waiter = waiting_command(&fixture);
    assert!(holder.finish().status.success());
    assert!(waiter.finish().status.success());
    assert_eq!(fixture.read("log"), "holder\nwaiter\n");
}

fn a_side_run_can_use_a_read_only_queue() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .start(&["--setup", "--side"])
            .finish()
            .status
            .success()
    );
    let _sealed = Sealed::new(fixture.queue());
    let (side, _) = fixture.hold_with_options(&["--side"], &[]);
    assert!(!fixture.path("queue/side.holder").exists());
    let status = fixture.start(&["--status"]).finish();
    assert!(status.status.success());
    assert_eq!(status.stdout[1], "slot 1: free");
    assert_eq!(
        status.stdout[2],
        "side slot: in use by a run that left no note"
    );
    assert_eq!(status.stdout[4], "a new run with --side would start");
    assert_eq!(status.stdout[5], "a new run would start");
    let (main, _) = fixture.hold(&[]);
    assert!(main.finish().status.success());
    assert!(side.finish().status.success());
}

fn a_missing_lock_file_in_a_read_only_directory_is_explained() {
    let fixture = Fixture::new();
    let _sealed = Sealed::new(fixture.path("queue"));
    let run = fixture.start(&["--", "true"]).finish();
    assert_eq!(run.status.code(), Some(1));
    let message = &run.stderr[0];
    let expected = format!("cargo-queue: cannot create {}", fixture.queue().display());
    assert!(message.starts_with(&expected), "{message}");
    assert!(
        message.ends_with("run `cargo-queue --setup` once outside the sandbox"),
        "{message}"
    );
}

/// Makes a directory read-only, as a sandbox does, for as long as it lives.
struct Sealed(PathBuf);

impl Sealed {
    fn new(dir: PathBuf) -> Self {
        fs::set_permissions(&dir, Permissions::from_mode(0o555)).expect("seal the directory");
        Self(dir)
    }
}

impl Drop for Sealed {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, Permissions::from_mode(0o755));
    }
}

#[cfg(target_os = "macos")]
fn background() {
    let fixture = Fixture::new();
    // The scheduling priority `ps` shows drops at background priority.
    let priority = |options: &[&str]| {
        let script = ["--", "sh", "-c", "ps -o pri= -p $$"];
        let run = fixture.start(&[options, &script].concat()).finish();
        assert!(run.status.success(), "{:?}", run.stderr);
        run.stdout[0]
            .trim()
            .parse::<u32>()
            .expect("a scheduling priority")
    };
    let normal = priority(&[]);
    let background = priority(&["--background"]);
    assert!(background < normal, "{background} is not below {normal}");
}

#[cfg(target_os = "macos")]
fn background_inherits_dyld_environment() {
    let fixture = Fixture::new();
    let exe = child_exe();
    let key = "DYLD_FALLBACK_LIBRARY_PATH";
    let value = fixture.path("fallback-libraries");
    let mut command = fixture.cargo_queue(&["--background", "--", &exe, key]);
    command.env(ROLE, "print-env").env(key, &value);
    let run = Run::start(command).finish();
    assert!(run.status.success(), "{:?}", run.stderr);
    assert_eq!(run.stdout, [value.to_str().expect("a UTF-8 path")]);
}

#[cfg(target_os = "macos")]
fn background_preserves_exit_codes() {
    let fixture = Fixture::new();
    let exe = child_exe();
    let mut command = fixture.cargo_queue(&["--background", "--", &exe, "7"]);
    command.env(ROLE, "exit");
    let run = Run::start(command).finish();
    assert_eq!(run.status.code(), Some(7), "{:?}", run.stderr);

    // The fixture has a queue directory and no file named `missing`.
    for (program, expected) in [("./missing", 127), ("./queue", 126)] {
        let run = fixture.start(&["--background", "--", program]).finish();
        assert_eq!(run.status.code(), Some(expected), "{:?}", run.stderr);
    }
}

#[cfg(not(target_os = "macos"))]
fn background() {
    let fixture = Fixture::new();
    let run = fixture.start(&["--background", "--", "true"]).finish();
    assert_eq!(run.status.code(), Some(2));
    assert_eq!(
        run.stderr,
        ["cargo-queue: --background is supported only on macOS and Windows"]
    );
}
