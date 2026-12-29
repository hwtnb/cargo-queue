//! Unix: cargo-queue passes on SIGINT, SIGTERM and SIGHUP and stays until
//! the command exits. Once cargo-queue finishes starting the command, it
//! skips forwarding SIGINT only if it confirms that both processes share
//! their controlling terminal's foreground group at the time of the check.

use std::ffi::{OsString, c_int};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use tokio::process::{Child, Command};
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::failure::Failure;
use crate::platform::Memory;

/// Catches the termination signals that would otherwise end cargo-queue
/// while the command runs on without the lock.
pub struct Supervision {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

/// A caught signal number.
pub type Interruption = c_int;

impl Supervision {
    pub fn start() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    pub async fn finish_startup(&mut self, child: &Child) {
        // The current-thread runtime polls its signal driver when this
        // top-level future yields. A queued SIGINT may predate the child,
        // so pass it on even if the terminal may already have reached it.
        tokio::task::yield_now().await;
        tokio::select! {
            biased;
            Some(()) = self.interrupt.recv() => {
                if let Some(pid) = child.id() {
                    send_signal(pid as libc::pid_t, libc::SIGINT);
                }
            }
            () = std::future::ready(()) => {}
        }
    }

    pub async fn next_interruption(&mut self) -> Interruption {
        tokio::select! {
            biased;
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = self.hangup.recv() => libc::SIGHUP,
        }
    }

    pub fn forward(&self, child: &Child, signal: Interruption) {
        if let Some(pid) = child.id() {
            let pid = pid as libc::pid_t;
            if signal != libc::SIGINT || !shares_foreground_group(pid) {
                send_signal(pid, signal);
            }
        }
    }
}

fn send_signal(pid: libc::pid_t, signal: Interruption) {
    // SAFETY: kill takes plain integers. The callers use Child::id, which
    // stops returning a PID once wait has reaped the child.
    unsafe { libc::kill(pid, signal) };
}

fn shares_foreground_group(child: libc::pid_t) -> bool {
    let Ok(tty) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/tty")
    else {
        return false;
    };
    // SAFETY: The descriptor stays open and child is the spawned command.
    unsafe {
        let foreground = libc::tcgetpgrp(tty.as_raw_fd());
        foreground > 0 && foreground == libc::getpgrp() && foreground == libc::getpgid(child)
    }
}

#[cfg(test)]
#[test]
fn a_sigint_pending_before_spawn_is_forwarded_to_the_command() {
    struct RestoreMask(libc::sigset_t);

    impl Drop for RestoreMask {
        fn drop(&mut self) {
            // SAFETY: Restore the mask saved on this same test thread.
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
        }
    }

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut supervision = Supervision::start().unwrap();
            // SAFETY: The sets are initialized and the runtime stays on this
            // thread. Unblock SIGINT so the installed handler can receive it.
            let _mask = unsafe {
                let mut interrupt = std::mem::zeroed();
                let mut previous = std::mem::zeroed();
                libc::sigemptyset(&mut interrupt);
                libc::sigaddset(&mut interrupt, libc::SIGINT);
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &interrupt, &mut previous),
                    0
                );
                RestoreMask(previous)
            };
            // SAFETY: Tokio has installed a handler for SIGINT.
            assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);

            let mut command = Command::new("sleep");
            command.arg("5").kill_on_drop(true);
            let mut child = command.spawn().unwrap();
            supervision.finish_startup(&child).await;
            assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGINT));
        });
}

pub fn owner_only(options: &mut OpenOptions) {
    options.mode(0o600);
}

pub fn without_waiting(options: &mut OpenOptions) {
    options.custom_flags(libc::O_NONBLOCK);
}

/// The command's exit code, or 128 + N when signal N ended it, as shells
/// report it.
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| {
        128 + status
            .signal()
            .expect("a reaped child has either exited or been killed by a signal")
    })
}

/// Starts the program directly and lowers its priority in the child.
#[cfg(target_os = "macos")]
pub fn background(program: OsString) -> Result<Command, Failure> {
    let mut command = Command::new(program);
    // SAFETY: The hook only calls into the kernel and uses stack and static
    // data. It does not allocate or acquire locks after the fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG) != 0 {
                warn_priority_unchanged(libc::STDERR_FILENO);
            }
            Ok(())
        });
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn warn_priority_unchanged(fd: c_int) {
    const WARNING: &[u8] = b"cargo-queue: warning: cannot lower the priority; \
        the command runs at normal priority\n";
    let mut output = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // Skip an already-full pipe. A concurrent writer can still fill it
    // between poll and write.
    // SAFETY: poll is async-signal-safe and receives one writable pollfd.
    let ready = unsafe { libc::poll(&mut output, 1, 0) };
    if ready != 1
        || output.revents & libc::POLLOUT == 0
        || output.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
    {
        return;
    }

    let ignore = libc::sigaction {
        sa_sigaction: libc::SIG_IGN,
        sa_mask: 0,
        sa_flags: 0,
    };
    let mut previous = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // Rust resets SIGPIPE before the hook. Ignore it during this write so
    // a closed stderr reader cannot stop the command from starting.
    // SAFETY: The first sigaction fills `previous` on success, and write
    // reads only the bytes in WARNING. Both calls are async-signal-safe.
    unsafe {
        if libc::sigaction(libc::SIGPIPE, &ignore, previous.as_mut_ptr()) == 0 {
            libc::write(fd, WARNING.as_ptr().cast(), WARNING.len());
            libc::sigaction(libc::SIGPIPE, previous.as_ptr(), std::ptr::null_mut());
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn background(_program: OsString) -> Result<Command, Failure> {
    Err(Failure::new(
        Failure::USAGE,
        "--background is supported only on macOS and Windows",
    ))
}

/// When the process started, to the microsecond.
#[cfg(target_os = "macos")]
pub fn incarnation(pid: u32) -> Option<String> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).expect("a small structure");
    // SAFETY: `info` is a writable buffer of `size` bytes. With argument 0,
    // a process that has exited is not found even before it is reaped.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call filled the whole structure.
    let info = unsafe { info.assume_init() };
    Some(format!(
        "{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

/// The boot and the clock tick in which the process started.
#[cfg(target_os = "linux")]
pub fn incarnation(pid: u32) -> Option<String> {
    use std::fs;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let started = linux::start_tick(&stat)?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{started}", boot.trim()))
}

/// Other systems are only asked whether the pid exists, so every process
/// with it counts as the same one, even one that has exited and is not yet
/// reaped. That affects which tickets count and what waiting runs print.
/// Memory is never spare here.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn incarnation(pid: u32) -> Option<String> {
    // Zero would address this process group, not a process.
    let pid = libc::pid_t::try_from(pid).ok().filter(|&pid| pid > 0)?;
    // SAFETY: kill takes plain integers, and signal 0 only checks that the
    // process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    // EPERM: the process exists but belongs to someone else.
    (found || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
        .then(|| "exists".to_owned())
}

#[cfg(not(target_os = "macos"))]
pub use memory as side_memory;

/// The side slot uses Mach even outside a sandbox, so it needs no sysctl.
#[cfg(target_os = "macos")]
#[allow(
    deprecated,
    reason = "libc still provides the Mach host and task ports"
)]
pub fn side_memory() -> Memory {
    // libc exposes the statistics call but not the matching port release.
    unsafe extern "C" {
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }

    // SAFETY: All fields are integers. Older kernels may fill only the
    // first part of this structure, so initialize the rest too.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: mach_host_self returns a send right in this task. The
    // writable buffer holds count integer_t words. Release that right
    // after the call even if the kernel refused the request.
    let result = unsafe {
        let host = libc::mach_host_self();
        if host == 0 {
            return Memory::Unknown;
        }
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &raw mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        result
    };
    let required = std::mem::offset_of!(libc::vm_statistics64, compressor_page_count)
        + size_of::<libc::natural_t>();
    if result != libc::KERN_SUCCESS || (count as usize) < required / size_of::<libc::integer_t>() {
        return Memory::Unknown;
    }
    classify_side_memory(
        stats.free_count,
        stats.active_count,
        stats.inactive_count,
        stats.compressor_page_count,
    )
}

#[cfg(target_os = "macos")]
fn classify_side_memory(free: u32, active: u32, inactive: u32, compressor: u32) -> Memory {
    // Mach already includes speculative pages in free_count.
    let outside = u128::from(free) + u128::from(active) + u128::from(inactive);
    let total = outside + u128::from(compressor);
    if total == 0 {
        Memory::Unknown
    } else if outside * 100 / total >= 40 {
        Memory::Spare
    } else {
        Memory::Tight
    }
}

/// Spare when memory pressure is normal and at least a quarter of memory is
/// free; the Codex sandbox hides both.
#[cfg(target_os = "macos")]
pub fn memory() -> Memory {
    classify_macos_memory(
        sysctl(c"kern.memorystatus_vm_pressure_level"),
        // The free percentage that `memory_pressure` prints.
        sysctl(c"kern.memorystatus_level"),
    )
}

#[cfg(target_os = "macos")]
fn classify_macos_memory(pressure: Option<libc::c_int>, free: Option<libc::c_int>) -> Memory {
    /// `kern.memorystatus_vm_pressure_level` when memory is not under
    /// pressure; 2 means warn and 4 critical.
    const NORMAL: libc::c_int = 1;
    let (Some(pressure), Some(free)) = (pressure, free.and_then(|free| u64::try_from(free).ok()))
    else {
        return Memory::Unknown;
    };
    if pressure == NORMAL {
        Memory::judge(free, 100)
    } else {
        Memory::Tight
    }
}

#[cfg(target_os = "macos")]
fn sysctl(name: &std::ffi::CStr) -> Option<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = size_of_val(&value);
    // SAFETY: `name` is NUL-terminated, `value` and `size` describe a buffer
    // of the right size for an integer value, and nothing is written.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && size == size_of_val(&value)).then_some(value)
}

/// Spare when at least a quarter of memory is available and tasks have
/// barely stalled on memory lately. Without pressure stall information, as
/// on older kernels, available memory alone decides.
#[cfg(target_os = "linux")]
pub fn memory() -> Memory {
    use std::fs;
    let Some((available, total)) = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|info| linux::available_and_total(&info))
    else {
        return Memory::Unknown;
    };
    let stalled = fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|pressure| linux::stalled_percent(&pressure));
    match Memory::judge(available, total) {
        Memory::Spare if stalled.is_some_and(|stalled| stalled >= linux::STALL_LIMIT) => {
            Memory::Tight
        }
        memory => memory,
    }
}

#[cfg(target_os = "linux")]
mod linux {
    /// The share of the last ten seconds, in percent, in which some task
    /// waited for memory, from which no build starts beside others.
    pub const STALL_LIMIT: f64 = 10.0;

    /// `MemAvailable` and `MemTotal` from `/proc/meminfo`, in kB.
    pub fn available_and_total(meminfo: &str) -> Option<(u64, u64)> {
        let field = |name: &str| {
            meminfo.lines().find_map(|line| {
                let value = line.strip_prefix(name)?.strip_prefix(':')?;
                value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
            })
        };
        Some((field("MemAvailable")?, field("MemTotal")?))
    }

    /// The start time in `/proc/<pid>/stat`, in clock ticks since boot,
    /// unless the process has exited. The fields follow the command name,
    /// which may itself hold spaces and parentheses.
    pub fn start_tick(stat: &str) -> Option<&str> {
        /// Where the state and the start time are among those fields.
        const STATE: usize = 0;
        const START_TIME: usize = 19;
        let (_, rest) = stat.rsplit_once(") ")?;
        let fields: Vec<_> = rest.split(' ').collect();
        let exited = matches!(*fields.get(STATE)?, "Z" | "X" | "x");
        fields.get(START_TIME).copied().filter(|_| !exited)
    }

    /// `avg10` of the `some` line in `/proc/pressure/memory`.
    pub fn stalled_percent(pressure: &str) -> Option<f64> {
        let some = pressure
            .lines()
            .find_map(|line| line.strip_prefix("some "))?;
        some.split_whitespace()
            .find_map(|field| field.strip_prefix("avg10="))?
            .parse()
            .ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_available_memory() {
            let meminfo = "MemTotal:       16000000 kB\nMemFree:          100000 kB\n\
                           MemAvailable:    4000000 kB\n";
            assert_eq!(available_and_total(meminfo), Some((4_000_000, 16_000_000)));
            assert_eq!(available_and_total("MemTotal: 100 kB\n"), None);
        }

        #[test]
        fn reads_the_recent_memory_stall() {
            let pressure = "some avg10=12.50 avg60=3.00 avg300=1.00 total=100\n\
                            full avg10=2.00 avg60=1.00 avg300=0.50 total=50\n";
            assert_eq!(stalled_percent(pressure), Some(12.5));
            assert_eq!(stalled_percent(""), None);
        }

        #[test]
        fn reads_when_a_running_process_started() {
            let rest = "1 42 42 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 8675309 1000 200";
            assert_eq!(start_tick(&format!("42 (cargo) S {rest}")), Some("8675309"));
            assert_eq!(
                start_tick(&format!("42 (a) (b c) R {rest}")),
                Some("8675309")
            );
            assert_eq!(start_tick(&format!("42 (cargo) Z {rest}")), None);
            assert_eq!(start_tick(&format!("42 (cargo) X {rest}")), None);
            assert_eq!(start_tick("42 (cargo) S 1 42"), None);
            assert_eq!(start_tick(""), None);
        }
    }
}

/// Other systems are not read, so no build starts beside a numbered run.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn memory() -> Memory {
    Memory::Unknown
}

#[cfg(all(test, target_os = "macos"))]
mod priority_warning_tests {
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::warn_priority_unchanged;

    fn command_with_warning(program: &str) -> Command {
        let mut command = Command::new(program);
        // SAFETY: The hook uses only async-signal-safe operations. Running
        // it in a child keeps its SIGPIPE changes out of the test harness.
        unsafe {
            command.pre_exec(|| {
                warn_priority_unchanged(libc::STDERR_FILENO);
                Ok(())
            });
        }
        command
    }

    #[test]
    fn warns_when_stderr_is_writable() {
        let output = command_with_warning("/usr/bin/true")
            .output()
            .expect("run the command");
        assert!(output.status.success());
        assert_eq!(
            output.stderr.as_slice(),
            b"cargo-queue: warning: cannot lower the priority; the command runs at normal priority\n"
        );
    }

    #[test]
    fn a_closed_stderr_reader_does_not_stop_the_command() {
        let (reader, writer) = io::pipe().expect("create stderr pipe");
        drop(reader);
        let status = command_with_warning("/usr/bin/true")
            .stderr(writer)
            .status()
            .expect("run the command");
        assert!(status.success());
    }

    #[test]
    fn a_full_stderr_pipe_does_not_delay_the_command() {
        let (reader, mut writer) = io::pipe().expect("create stderr pipe");
        let fd = writer.as_raw_fd();
        // SAFETY: The test owns both pipe ends, and fd is the open writer.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(flags, -1, "{}", io::Error::last_os_error());
        // SAFETY: fd stays open and F_SETFL takes integer flags.
        let set = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
        let error = io::copy(&mut io::repeat(0), &mut writer).expect_err("fill stderr pipe");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        let error = writer.write(&[0]).expect_err("stderr pipe is full");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        // SAFETY: fd is still open and flags came from F_GETFL on it.
        let restored = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
        assert_eq!(restored, 0, "{}", io::Error::last_os_error());

        let (send, receive) = mpsc::channel();
        let launch = thread::spawn(move || {
            let status = command_with_warning("/usr/bin/true")
                .stderr(writer)
                .status();
            send.send(status).expect("report the command's status");
        });
        let result = receive.recv_timeout(Duration::from_secs(10));
        // Close the reader before joining so a blocked write can finish if
        // the test fails.
        drop(reader);
        launch.join().expect("join the launcher");
        let status = result
            .expect("command exited without draining stderr")
            .expect("run the command");
        assert!(status.success());
    }

    #[test]
    fn restores_sigpipe_before_starting_the_command() {
        let output = command_with_warning("/bin/sh")
            .args(["-c", "exec /bin/kill -s PIPE \"$$\""])
            .output()
            .expect("run the command");
        assert!(!output.stderr.is_empty(), "the warning must be written");
        assert_eq!(output.status.signal(), Some(libc::SIGPIPE));
    }
}

/// Only these systems tell a process that has exited from a running one.
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::env;
    use std::process::{Command, Stdio};

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn the_side_slot_needs_forty_percent_outside_the_compressor() {
        assert_eq!(classify_side_memory(0, 0, 0, 0), Memory::Unknown);
        assert_eq!(classify_side_memory(0, 0, 0, 1), Memory::Tight);
        assert_eq!(classify_side_memory(9, 20, 10, 61), Memory::Tight);
        assert_eq!(classify_side_memory(10, 20, 10, 60), Memory::Spare);
        assert_eq!(
            classify_side_memory(u32::MAX, 1, 1, u32::MAX),
            Memory::Spare
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mach_reports_memory_for_the_side_slot() {
        assert_ne!(side_memory(), Memory::Unknown);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_memory_is_spare_only_at_normal_pressure_with_a_quarter_free() {
        assert_eq!(classify_macos_memory(Some(1), Some(25)), Memory::Spare);
        assert_eq!(classify_macos_memory(Some(1), Some(24)), Memory::Tight);
        assert_eq!(classify_macos_memory(Some(2), Some(50)), Memory::Tight);
        assert_eq!(classify_macos_memory(Some(4), Some(50)), Memory::Tight);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_memory_is_unknown_without_both_readings() {
        assert_eq!(classify_macos_memory(None, Some(50)), Memory::Unknown);
        assert_eq!(classify_macos_memory(Some(1), None), Memory::Unknown);
        assert_eq!(classify_macos_memory(Some(1), Some(-1)), Memory::Unknown);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_reports_its_memory() {
        let reading = memory();
        // Check the OS keys independently so a wrong key in memory() also
        // fails the test. A sandbox may make the keys unreadable.
        let status = Command::new("/usr/sbin/sysctl")
            .args([
                "-n",
                "kern.memorystatus_vm_pressure_level",
                "kern.memorystatus_level",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run sysctl");
        if status.success() {
            assert_ne!(reading, Memory::Unknown);
        }
    }

    #[test]
    fn a_process_that_exited_has_no_incarnation_before_it_is_reaped() {
        let mut child = Command::new(env::current_exe().expect("this executable"))
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .expect("start a process");
        let pid = libc::id_t::from(child.id());
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `info` is a writable siginfo_t; WNOWAIT leaves the child
        // for `child.wait` to reap.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", io::Error::last_os_error());
        assert_eq!(incarnation(child.id()), None);
        child.wait().expect("reap it");
    }
}
