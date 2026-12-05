//! Unix: signals reach the command, and the sandbox and `--background`
//! behavior of Unix systems.

use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use libtest_mimic::Trial;

use crate::child::ROLE;
use crate::support::{Fixture, Run, TIMEOUT, child_exe, wait_until};

pub fn trials() -> Vec<Trial> {
    let trials = trials![
        an_exit_timeout_stops_the_command,
        an_output_timeout_stops_the_pipe_holder,
        the_command_receives_non_utf8_arguments,
        a_command_ended_by_a_signal_exits_with_128_plus_its_number,
        sigterm_reaches_the_command_and_the_lock_outlasts_it,
        a_signal_during_startup_never_leaves_the_command_running,
        a_stopped_command_keeps_the_lock,
        a_missing_lock_file_in_a_read_only_directory_is_explained,
        background,
    ];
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

/// Observes exit without reaping the group leader. Its PID cannot be reused
/// while a later output timeout can still signal the group by that number.
pub fn run_has_exited(pid: u32) -> bool {
    // SAFETY: A zeroed siginfo_t is valid and lets us detect no status.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    // SAFETY: `info` is writable and `pid` is the specific child we spawned.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &raw mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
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

pub fn kill_run_group(pid: u32) {
    let pgid = libc::pid_t::try_from(pid).expect("a process group ID");
    // SAFETY: Run started a group with this PID; its leader is still unreaped.
    let result = unsafe { libc::killpg(pgid, libc::SIGKILL) };
    if result != 0 {
        let error = io::Error::last_os_error();
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ESRCH),
            "kill cargo-queue group: {error}"
        );
    }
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

fn sigterm_reaches_the_command_and_the_lock_outlasts_it() {
    let fixture = Fixture::new();
    let script = "trap 'echo terminating; sleep 0.2; echo exited >> log; exit 0' TERM; \
                  echo started; while :; do sleep 0.05; done";
    let (mut holder, _) = start_script(&fixture, script);
    let mut waiter = fixture.start(&["--", "sh", "-c", "echo waiter >> log"]);
    assert!(
        waiter
            .stderr_line()
            .starts_with("cargo-queue: waiting for ")
    );

    send_signal(holder.pid(), "TERM");
    assert_eq!(holder.stdout_line(), "terminating");
    let held = holder.finish();
    // The trap's `exit 0`: cargo-queue waited for the command instead of dying.
    assert_eq!(held.status.code(), Some(0));
    assert!(waiter.finish().status.success());
    assert_eq!(fixture.read("log"), "exited\nwaiter\n");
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
