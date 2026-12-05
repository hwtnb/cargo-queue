//! Windows: the job object and `--background`.
//!
//! Ctrl-C is not tested. Generating it needs a console shared with the test,
//! and the event would reach the test runner too.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Command, Stdio};

use libtest_mimic::Trial;
use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass, OpenProcess,
    PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use crate::child::ROLE;
use crate::support::{Fixture, Run, TIMEOUT, child_exe};

pub fn trials() -> Vec<Trial> {
    trials![
        terminating_cargo_queue_ends_the_command,
        background_lowers_the_priority_class,
    ]
}

/// Terminates the process without letting it clean up, ignoring one that has
/// already exited.
pub fn kill(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The `print-priority` role.
pub fn print_priority() -> i32 {
    // SAFETY: the current-process pseudo handle is always valid.
    let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
    let name = if class == BELOW_NORMAL_PRIORITY_CLASS {
        "below normal"
    } else {
        "other"
    };
    println!("{name}");
    0
}

fn terminating_cargo_queue_ends_the_command() {
    let fixture = Fixture::new();
    let (holder, held) = fixture.hold(&[]);
    // SAFETY: OpenProcess takes plain values and returns null on failure.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, held.pid) };
    assert!(
        !process.is_null(),
        "open the running command: {}",
        io::Error::last_os_error()
    );
    // SAFETY: OpenProcess returned a valid, owned handle.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };

    kill(holder.pid());
    let millis = u32::try_from(TIMEOUT.as_millis()).expect("a timeout of seconds");
    // SAFETY: `process` is a valid handle opened with SYNCHRONIZE access.
    let waited = unsafe { WaitForSingleObject(process.as_raw_handle(), millis) };
    assert_ne!(
        waited,
        WAIT_FAILED,
        "wait for the command: {}",
        io::Error::last_os_error()
    );
    assert_eq!(waited, WAIT_OBJECT_0, "the command outlived cargo-queue");
    assert!(
        !holder.finish().status.success(),
        "cargo-queue was not terminated"
    );
    let next = fixture.start_child("exit", &["0"]).finish();
    assert!(next.status.success());
    assert!(next.stderr.is_empty(), "{:?}", next.stderr);
}

fn background_lowers_the_priority_class() {
    let fixture = Fixture::new();
    let exe = child_exe();
    let mut command = fixture.cargo_queue(&["--background", "--", &exe]);
    command.env(ROLE, "print-priority");
    let run = Run::start(command).finish();
    assert!(run.status.success(), "{:?}", run.stderr);
    assert_eq!(run.stdout, ["below normal"]);
}
