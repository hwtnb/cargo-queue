//! The command line: `[queue] [--background] [--side] (-- <command...> | <cargo arguments...>)`,
//! or one of `--setup [slots] [--side]`, `--status`, `--log`, `--help` and `--version`.
//!
//! Only the leading options belong to cargo-queue. Everything from the first
//! other argument on goes to Cargo unchanged, so `cargo queue test --help`
//! shows Cargo's help and `cargo queue --offline build` keeps working.

use std::ffi::OsString;
use std::iter;
use std::num::NonZeroU32;

/// What one run of cargo-queue was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Help,
    Version,
    /// Give the queue this many slots without running anything.
    Setup {
        slots: NonZeroU32,
        side: bool,
    },
    /// Show the queue as a new run would find it.
    Status,
    /// Start the record of runs without running anything.
    Log,
    Run(Request),
}

/// A command to run once the queue reaches it.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub priority: Priority,
    pub side: bool,
    pub program: Program,
    pub args: Vec<OsString>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Priority {
    Normal,
    Background,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Program {
    /// `$CARGO`, which Cargo sets for its subcommands, or else `cargo`.
    Cargo,
    /// A command given after `--`.
    Named(OsString),
}

#[derive(Debug, PartialEq, Eq)]
pub enum UsageError {
    /// The arguments name no command to run.
    NoCommand,
    /// What follows `--setup` is not a number of slots.
    Slots(OsString),
    /// An argument after a complete `--status`, `--setup` or `--log`
    /// invocation.
    TrailingArgument {
        option: OsString,
        argument: OsString,
    },
    /// A `+toolchain` after `queue`. Only rustup's `cargo` understands it,
    /// and only as its own first argument.
    Toolchain(OsString),
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, UsageError> {
    let mut args = args.into_iter().peekable();
    // `cargo queue ...` makes Cargo run `cargo-queue queue ...`.
    args.next_if(|arg| arg == "queue");
    let mut priority = Priority::Normal;
    let mut side = false;
    while let Some(arg) = args.next() {
        let (program, args) = match arg.to_str() {
            Some("--background") => {
                priority = Priority::Background;
                continue;
            }
            Some("--side") => {
                side = true;
                continue;
            }
            Some("-h" | "--help") => return Ok(Invocation::Help),
            Some("-V" | "--version") => return Ok(Invocation::Version),
            Some(option @ ("--status" | "--setup" | "--log")) => {
                let invocation = match option {
                    "--setup" => {
                        let slots = match args.next_if(|arg| arg != "--side") {
                            None => NonZeroU32::MIN,
                            Some(slots) => slots
                                .to_str()
                                .and_then(|slots| slots.parse().ok())
                                .ok_or(UsageError::Slots(slots))?,
                        };
                        if args.next_if(|arg| arg == "--side").is_some() {
                            side = true;
                        }
                        Invocation::Setup { slots, side }
                    }
                    "--status" => Invocation::Status,
                    _ => Invocation::Log,
                };
                return match args.next() {
                    None => Ok(invocation),
                    Some(argument) => Err(UsageError::TrailingArgument {
                        option: arg,
                        argument,
                    }),
                };
            }
            Some("--") => (
                Program::Named(args.next().ok_or(UsageError::NoCommand)?),
                args.collect(),
            ),
            Some(toolchain) if toolchain.starts_with('+') => {
                return Err(UsageError::Toolchain(arg));
            }
            _ => (Program::Cargo, iter::once(arg).chain(args).collect()),
        };
        return Ok(Invocation::Run(Request {
            priority,
            side,
            program,
            args,
        }));
    }
    Err(UsageError::NoCommand)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Invocation, UsageError> {
        parse(args.iter().map(OsString::from))
    }

    fn run(priority: Priority, program: Program, args: &[&str]) -> Result<Invocation, UsageError> {
        let args = args.iter().map(OsString::from).collect();
        Ok(Invocation::Run(Request {
            priority,
            side: false,
            program,
            args,
        }))
    }

    fn named(program: &str) -> Program {
        Program::Named(program.into())
    }

    #[test]
    fn arguments_without_a_command_are_a_usage_error() {
        for args in [
            &[][..],
            &["queue"],
            &["--background"],
            &["queue", "--background"],
            &["--side"],
            &["queue", "--background", "--side", "--"],
            &["--"],
        ] {
            assert_eq!(parse_strs(args), Err(UsageError::NoCommand), "{args:?}");
        }
    }

    #[test]
    fn a_toolchain_belongs_before_queue() {
        for args in [
            &["queue", "+nightly", "build"][..],
            &["--background", "+1.90.0", "test"],
        ] {
            let toolchain = OsString::from(args[1]);
            assert_eq!(
                parse_strs(args),
                Err(UsageError::Toolchain(toolchain)),
                "{args:?}"
            );
        }
        assert_eq!(
            parse_strs(&["--", "+x"]),
            run(Priority::Normal, named("+x"), &[])
        );
        assert_eq!(
            parse_strs(&["test", "+nightly"]),
            run(Priority::Normal, Program::Cargo, &["test", "+nightly"])
        );
    }

    #[test]
    fn leading_options_belong_to_cargo_queue() {
        use Invocation::{Help, Log, Status, Version};
        let setup = |slots, side| {
            Ok(Invocation::Setup {
                slots: NonZeroU32::new(slots).expect("a slot"),
                side,
            })
        };
        use Priority::{Background, Normal};
        let cases: &[(&[&str], Result<Invocation, UsageError>)] = &[
            (&["-h"], Ok(Help)),
            (&["queue", "--help"], Ok(Help)),
            (&["-V"], Ok(Version)),
            (&["queue", "--version"], Ok(Version)),
            (&["--background", "--help"], Ok(Help)),
            (&["--status"], Ok(Status)),
            (&["queue", "--status"], Ok(Status)),
            (&["--background", "--status"], Ok(Status)),
            (&["--help", "test"], Ok(Help)),
            (&["--version", "test"], Ok(Version)),
            (&["--log"], Ok(Log)),
            (&["queue", "--log"], Ok(Log)),
            (
                &["queue", "--log", "test"],
                Err(UsageError::TrailingArgument {
                    option: "--log".into(),
                    argument: "test".into(),
                }),
            ),
            (&["--setup"], setup(1, false)),
            (&["queue", "--setup", "3"], setup(3, false)),
            (&["--setup", "--side"], setup(1, true)),
            (&["--setup", "2", "--side"], setup(2, true)),
            (&["--side", "--setup"], setup(1, true)),
            (&["--side", "--setup", "2"], setup(2, true)),
            (&["--setup", "0"], Err(UsageError::Slots("0".into()))),
            (&["--setup", "many"], Err(UsageError::Slots("many".into()))),
            (
                &["queue", "--status", "test"],
                Err(UsageError::TrailingArgument {
                    option: "--status".into(),
                    argument: "test".into(),
                }),
            ),
            (
                &["--setup", "2", "test"],
                Err(UsageError::TrailingArgument {
                    option: "--setup".into(),
                    argument: "test".into(),
                }),
            ),
            (
                &["--background", "test"],
                run(Background, Program::Cargo, &["test"]),
            ),
            (
                &["queue", "--background", "--", "sh"],
                run(Background, named("sh"), &[]),
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(&parse_strs(args), expected, "{args:?}");
        }
        assert_eq!(
            parse_strs(&["build"]),
            run(Normal, Program::Cargo, &["build"])
        );
    }

    #[test]
    fn side_and_background_can_come_in_either_order() {
        for options in [["--side", "--background"], ["--background", "--side"]] {
            let [a, b] = options;
            for (args, program) in [
                (&["queue", a, b, "test"][..], Program::Cargo),
                (&[a, b, "--", "runner", "test"], named("runner")),
            ] {
                assert_eq!(
                    parse_strs(args),
                    Ok(Invocation::Run(Request {
                        priority: Priority::Background,
                        side: true,
                        program,
                        args: vec!["test".into()],
                    }))
                );
            }
        }
    }

    #[test]
    fn everything_after_the_first_other_argument_passes_through() {
        use Priority::Normal;
        let cases: &[(&[&str], Result<Invocation, UsageError>)] = &[
            (
                &["queue", "test", "--", "--nocapture"],
                run(Normal, Program::Cargo, &["test", "--", "--nocapture"]),
            ),
            (
                &["test", "--help"],
                run(Normal, Program::Cargo, &["test", "--help"]),
            ),
            (
                &["test", "--background"],
                run(Normal, Program::Cargo, &["test", "--background"]),
            ),
            (
                &["test", "--side"],
                run(Normal, Program::Cargo, &["test", "--side"]),
            ),
            (
                &["--", "cmd", "--side"],
                run(Normal, named("cmd"), &["--side"]),
            ),
            (
                &["--offline", "build"],
                run(Normal, Program::Cargo, &["--offline", "build"]),
            ),
            (&["queue", "queue"], run(Normal, Program::Cargo, &["queue"])),
            (
                &["--", "sh", "-c", "exit 3"],
                run(Normal, named("sh"), &["-c", "exit 3"]),
            ),
            (&["--", "--help"], run(Normal, named("--help"), &[])),
            (
                &["test", "--setup"],
                run(Normal, Program::Cargo, &["test", "--setup"]),
            ),
            (
                &["queue", "test", "--status"],
                run(Normal, Program::Cargo, &["test", "--status"]),
            ),
            (
                &["--", "cmd", "--status"],
                run(Normal, named("cmd"), &["--status"]),
            ),
            (
                &["test", "--log"],
                run(Normal, Program::Cargo, &["test", "--log"]),
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(&parse_strs(args), expected, "{args:?}");
        }
    }
}
