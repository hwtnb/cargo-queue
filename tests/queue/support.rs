//! A private lock per test, and cargo-queue runs whose output arrives line by
//! line.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::child::ROLE;

/// Long enough for a loaded machine; reached only when a test fails.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// This test executable, which plays the commands' roles.
pub fn child_exe() -> String {
    let exe = env::current_exe().expect("this executable");
    exe.to_str().expect("a UTF-8 path").to_owned()
}

/// A private directory with its own queue under `queue/`.
pub struct Fixture {
    dir: TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("create a temporary directory");
        fs::create_dir(dir.path().join("queue")).expect("create the lock directory");
        Self { dir }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn queue(&self) -> PathBuf {
        self.path("queue")
    }

    /// The lock of the first slot, which a lone run takes.
    pub fn lock(&self) -> PathBuf {
        self.path("queue/1.lock")
    }

    pub fn holder(&self) -> PathBuf {
        self.path("queue/1.holder")
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// cargo-queue as called from outside any queued command.
    pub fn cargo_queue(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-queue"));
        command
            .args(args)
            .current_dir(self.dir.path())
            .env("CARGO_QUEUE_DIR", self.queue())
            // Set when the tests themselves run under `cargo queue test`, or
            // in the environment of whoever runs them.
            .env_remove("CARGO_QUEUE_HELD");
        command
    }

    pub fn start(&self, args: &[&str]) -> Run {
        Run::start(self.cargo_queue(args))
    }

    /// cargo-queue running this executable in `role`.
    pub fn child(&self, role: &str, args: &[&str]) -> Command {
        self.child_with_options(&[], role, args)
    }

    pub fn child_with_options(&self, options: &[&str], role: &str, args: &[&str]) -> Command {
        let exe = child_exe();
        let mut command = self.cargo_queue(options);
        command.arg("--").arg(exe).args(args).env(ROLE, role);
        command
    }

    pub fn start_child(&self, role: &str, args: &[&str]) -> Run {
        Run::start(self.child(role, args))
    }

    /// Starts a run whose command holds the lock until `Run::release`, and
    /// returns once that command runs.
    pub fn hold(&self, args: &[&str]) -> (Run, Held) {
        self.hold_with_options(&[], args)
    }

    pub fn hold_with_options(&self, options: &[&str], args: &[&str]) -> (Run, Held) {
        let mut run = Run::start(self.child_with_options(options, "hold", args));
        let pid = run.stdout_line().parse().expect("the command's pid");
        let cwd = run.stdout_line();
        (run, Held { pid, cwd })
    }
}

/// The command a `hold` run started.
pub struct Held {
    pub pid: u32,
    /// The working directory as the command, and so cargo-queue, sees it.
    pub cwd: String,
}

/// Marks a file read-only for as long as it lives.
pub struct ReadOnly(PathBuf);

impl ReadOnly {
    pub fn new(path: PathBuf) -> Self {
        set_readonly(&path, true);
        Self(path)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        // Windows cannot delete a read-only file with the temporary directory.
        set_readonly(&self.0, false);
    }
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = fs::metadata(path).expect("read permissions").permissions();
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions).expect("change permissions");
}

/// A running cargo-queue whose output arrives line by line.
pub struct Run {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Output,
    stderr: Output,
}

impl Run {
    pub fn start(mut command: Command) -> Self {
        #[cfg(unix)]
        command.process_group(0);
        command.stdin(Stdio::piped());
        Self::start_with_output_pipes(command)
    }

    /// A Unix terminal test creates a session, which already gives it a
    /// dedicated process group for timeout cleanup.
    pub fn start_with_output_pipes(mut command: Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start cargo-queue");
        let stdin = child.stdin.take();
        let stdout = Output::read(child.stdout.take().expect("piped stdout"));
        let stderr = Output::read(child.stderr.take().expect("piped stderr"));
        Self {
            child: Some(child),
            stdin,
            stdout,
            stderr,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("unfinished run").id()
    }

    pub fn stdout_line(&mut self) -> String {
        self.stdout.line().expect("a line on stdout")
    }

    pub fn stderr_line(&mut self) -> String {
        self.stderr.line().expect("a line on stderr")
    }

    /// Closes stdin, which lets a `hold` command finish.
    pub fn release(&mut self) {
        self.stdin.take();
    }

    /// Waits for the run to end and returns its status and remaining output.
    pub fn finish(self) -> Finished {
        self.finish_with_timeout(TIMEOUT)
            .unwrap_or_else(|message| panic!("{message}"))
    }

    pub fn finish_with_timeout(mut self, timeout: Duration) -> Result<Finished, String> {
        let deadline = Instant::now() + timeout;
        self.release();
        let mut child = self.child.take().expect("unfinished run");
        if !wait_until(deadline, || {
            #[cfg(unix)]
            {
                crate::os::run_has_exited(child.id())
            }
            #[cfg(windows)]
            {
                child.try_wait().expect("poll cargo-queue").is_some()
            }
        }) {
            stop_run(&mut child);
            child.wait().expect("reap cargo-queue");
            return Err("cargo-queue did not finish".to_owned());
        }
        let stdout = self.stdout.drain_until(deadline);
        let stderr = self.stderr.drain_until(deadline);
        if matches!(stdout, Err(OutputError::Timeout))
            || matches!(stderr, Err(OutputError::Timeout))
        {
            stop_run(&mut child);
        }
        let status = child.wait().expect("reap cargo-queue");
        match (stdout, stderr) {
            (Ok(stdout), Ok(stderr)) => Ok(Finished {
                status,
                stdout,
                stderr,
            }),
            (Err(stdout), Ok(_)) => Err(stdout.message("stdout")),
            (Ok(_), Err(stderr)) => Err(stderr.message("stderr")),
            (Err(stdout), Err(stderr)) => Err(format!(
                "{}; {}",
                stdout.message("stdout"),
                stderr.message("stderr")
            )),
        }
    }
}

// A timeout waiting for a line can unwind the test before finish(). Stop
// the group before the fixture disappears, even if its leader already exited.
#[cfg(unix)]
impl Drop for Run {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child
            && crate::os::kill_run_group(child.id()).is_ok()
        {
            let _ = child.wait();
        }
    }
}

fn stop_run(child: &mut Child) {
    #[cfg(unix)]
    crate::os::kill_run_group(child.id()).expect("kill cargo-queue group");
    #[cfg(windows)]
    child.kill().expect("kill cargo-queue");
}

pub fn wait_for_exit(child: &mut Child) -> ExitStatus {
    if !wait_until(Instant::now() + TIMEOUT, || {
        child.try_wait().expect("poll cargo-queue").is_some()
    }) {
        child.kill().expect("kill cargo-queue after timeout");
        child.wait().expect("reap cargo-queue after timeout");
        panic!("cargo-queue did not finish");
    }
    child.wait().expect("reap cargo-queue")
}

pub fn wait_until(deadline: Instant, mut ready: impl FnMut() -> bool) -> bool {
    loop {
        if ready() {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

pub struct Finished {
    pub status: ExitStatus,
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
}

struct Output {
    lines: Receiver<String>,
    done: Receiver<io::Result<()>>,
}

enum OutputError {
    Timeout,
    Read(io::Error),
}

impl OutputError {
    fn message(&self, stream: &str) -> String {
        match self {
            Self::Timeout => format!("cargo-queue {stream} stayed open after exit"),
            Self::Read(error) => format!("read cargo-queue {stream}: {error}"),
        }
    }
}

impl Output {
    fn read(stream: impl Read + Send + 'static) -> Self {
        let (send_line, lines) = mpsc::channel();
        let (send_done, done) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(error) => {
                        let _ = send_done.send(Err(error));
                        return;
                    }
                };
                if send_line.send(line).is_err() {
                    return;
                }
            }
            drop(send_line);
            let _ = send_done.send(Ok(()));
        });
        Self { lines, done }
    }

    fn line(&self) -> Result<String, mpsc::RecvTimeoutError> {
        self.lines.recv_timeout(TIMEOUT)
    }

    fn drain_until(&self, deadline: Instant) -> Result<Vec<String>, OutputError> {
        // EOF is signaled separately, so a stream with buffered lines can be
        // recognized as closed even after waiting on the other stream.
        match self
            .done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(Ok(())) => Ok(self.lines.iter().collect()),
            Ok(Err(error)) => Err(OutputError::Read(error)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(OutputError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("output reader stopped before EOF"),
        }
    }
}
