//! The OS-specific parts of running the command, under one set of names.
//!
//! `incarnation(pid)` gives a word that tells the running process with this
//! pid from any other that has had the pid or will have it. It gives `None`
//! once the process has exited, even before it is reaped, and when the
//! system will not say. Linux, macOS and Windows keep that promise; on
//! other Unix systems every process with the pid looks the same, exited or
//! not.
//!
//! `owner_only(options)` makes a file these options create readable and
//! writable by its owner alone, where the system sets that when it creates a
//! file. On Windows a new file takes the access rules of its directory.
//!
//! `without_waiting(options)` makes opening with these options return at
//! once where it could wait for another process, as opening a named pipe for
//! writing waits for a reader on Unix.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{
    Supervision, background, exit_code, incarnation, memory, owner_only, side_memory,
    without_waiting,
};
#[cfg(windows)]
pub use windows::{
    Supervision, background, exit_code, incarnation, memory, owner_only, side_memory,
    without_waiting,
};

/// Whether the system has memory for another build beside running ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    Spare,
    Tight,
    /// The system would not say, as in a sandbox that hides it.
    Unknown,
}

impl Memory {
    /// Spare when at least a quarter of `total` is `available`.
    fn judge(available: u64, total: u64) -> Self {
        /// The share of memory, in percent, that must be free.
        const SPARE_PERCENT: u128 = 25;
        if total == 0 {
            Self::Unknown
        } else if u128::from(available) * 100 / u128::from(total) >= SPARE_PERCENT {
            Self::Spare
        } else {
            Self::Tight
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quarter_of_memory_is_enough() {
        assert_eq!(Memory::judge(25, 100), Memory::Spare);
        assert_eq!(Memory::judge(24, 100), Memory::Tight);
        assert_eq!(Memory::judge(4 << 30, 16 << 30), Memory::Spare);
        assert_eq!(Memory::judge(u64::MAX, u64::MAX), Memory::Spare);
        assert_eq!(Memory::judge(0, 0), Memory::Unknown);
    }

    #[test]
    fn a_running_process_keeps_its_incarnation() {
        let first = incarnation(std::process::id());
        assert!(first.is_some());
        assert_eq!(incarnation(std::process::id()), first);
    }

    /// Linux and Windows provide a reading. macOS checks it in `unix`.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn the_system_reports_its_memory() {
        assert_ne!(memory(), Memory::Unknown);
    }
}
