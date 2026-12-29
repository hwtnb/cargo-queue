//! Runs using the same queue directory share its lock files, one per run
//! that may go at once.
//!
//! The directory holds:
//! - `N.lock`, held by the run in slot N for as long as its command runs.
//!   All runs may use numbered slots. Only `--setup` removes them;
//! - `side.lock` and `side.holder`, an optional extra slot for runs with
//!   `--side`. Only `--setup` creates or removes that slot;
//! - `N.holder`, the note that run writes when it starts. Its first line is
//!   for other runs to check: the pid, an incarnation where the OS can
//!   distinguish processes with the same pid, and the start in seconds since
//!   the Unix epoch. Its second line names the run for the runs that wait.
//!   A note counts while that process runs, or while the pid exists on Unix
//!   systems that cannot distinguish incarnations. It is a separate file
//!   because Windows locks are mandatory: while one process holds a lock,
//!   no other process can read the locked file;
//! - `wait/N.wait`, a waiting run's note, numbered in the order runs
//!   first had to wait. The note records when the run joined the queue;
//! - `gate.lock`, held while one run decides whether it may start or
//!   `--setup` changes the slots, so no two of them act at once. A run lists
//!   and opens the slots anew each time it holds the gate, so it never acts
//!   on slots that `--setup` has removed;
//! - `runs.log`, only where the user created it, as `--log` does. Each run
//!   adds a line to it when its command has ended; no run creates or
//!   shortens it.
//!
//! Numbered slots go to earlier waiters first. To start beside a numbered
//! run, every numbered run must have recorded a start `ramp_up` ago or more,
//! and the chosen slot's memory check must pass. A run in the side slot
//! never holds up a numbered slot.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::platform::{self, Memory};

mod tickets;
use SlotId::{Numbered, Side};
use tickets::{Ticket, Tickets};

/// How often the queue is checked, and how long to wait between checks.
struct Timing {
    /// Between checks of a waiting run.
    poll: Duration,
    /// Between the messages of a waiting run.
    report: Duration,
    /// How long after a start no other run starts beside it, while the
    /// memory the new run needs is still growing.
    ramp_up: Duration,
    /// How long to leave an eligible slot free per earlier waiter.
    grace: Duration,
}

impl Timing {
    const REAL: Self = Self {
        poll: Duration::from_millis(250),
        report: Duration::from_secs(60),
        ramp_up: Duration::from_secs(30),
        grace: Duration::from_secs(2),
    };
}

/// How long a run tries for `gate.lock` before it counts as busy. Deciding
/// usually takes far less, but several waiters may take turns at the gate.
const GATE_PATIENCE: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub struct Queue {
    dir: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SlotId {
    Numbered(u32),
    Side,
}

impl SlotId {
    fn label(self) -> String {
        match self {
            Numbered(n) => format!("slot {n}"),
            Side => "side slot".to_owned(),
        }
    }

    fn file(self, extension: &str) -> String {
        match self {
            Numbered(n) => format!("{n}.{extension}"),
            Side => format!("side.{extension}"),
        }
    }
}

impl Queue {
    /// The queue in `CARGO_QUEUE_DIR`, or `~/.cache/cargo-queue`.
    pub fn from_env() -> io::Result<Self> {
        let dir = match env::var_os("CARGO_QUEUE_DIR").filter(|dir| !dir.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => env::home_dir()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "cannot find the home directory; set CARGO_QUEUE_DIR",
                    )
                })?
                .join(".cache")
                .join("cargo-queue"),
        };
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Sets the numbered slots and optional side slot, and creates the
    /// files a sandboxed run cannot.
    /// Changes nothing while a slot it would remove is in use: a slot left
    /// behind would stay in use by later runs.
    pub fn set_up(&self, slots: NonZeroU32, side: bool) -> io::Result<()> {
        let Some(_gate) = self.enter_gate()? else {
            return Err(io::Error::other(format!(
                "another run holds {}; try again",
                self.dir.join("gate.lock").display()
            )));
        };
        let surplus: Vec<_> = self
            .slot_numbers()?
            .into_iter()
            .filter(|&number| number > slots.get())
            .map(Numbered)
            .chain((!side).then_some(Side))
            .collect();
        let mut in_use = Vec::new();
        for &slot in &surplus {
            // Dropping the file releases the lock again; the gate keeps
            // other runs from taking the slot before it is removed.
            let Some(lock) = self.open_slot(slot)? else {
                continue;
            };
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => in_use.push(slot.label()),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        if !in_use.is_empty() {
            if in_use.len() > 1 {
                return Err(io::Error::other(format!(
                    "{} are in use, so nothing was changed; try again when their runs have ended",
                    in_use.join(" and ")
                )));
            }
            return Err(io::Error::other(format!(
                "{} is in use, so nothing was changed; try again when its run has ended",
                in_use[0]
            )));
        }
        self.replace_slots(&surplus, slots.get(), side)
            .map_err(|error| {
                let left = self.slot_numbers().map_or_else(
                    |_| "unknown slots".to_owned(),
                    |numbers| {
                        let numbers: Vec<_> = numbers.iter().map(u32::to_string).collect();
                        format!("slots {}", numbers.join(", "))
                    },
                );
                io::Error::new(
                    error.kind(),
                    format!("{error}; {} now has {left}", self.dir.display()),
                )
            })
    }

    fn replace_slots(&self, surplus: &[SlotId], slots: u32, side: bool) -> io::Result<()> {
        let wait = self.dir.join("wait");
        fs::create_dir_all(&wait).map_err(|error| {
            let message = format!("cannot create {} ({error})", wait.display());
            io::Error::new(error.kind(), message)
        })?;
        for &slot in surplus {
            for path in [self.lock_path(slot), self.holder_path(slot)] {
                match fs::remove_file(&path) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        let message = format!("cannot remove {} ({error})", path.display());
                        return Err(io::Error::new(error.kind(), message));
                    }
                    _ => {}
                }
            }
        }
        (1..=slots)
            .map(Numbered)
            .chain(side.then_some(Side))
            .try_for_each(|slot| self.create_slot(slot).map(drop))
    }

    /// Creates `runs.log` unless it exists, so that runs record themselves
    /// from now on, and returns where it is. A record already there stays
    /// as it is. A new one is for its owner alone, since it keeps the
    /// directories and commands of past runs.
    pub fn start_log(&self) -> io::Result<PathBuf> {
        let path = self.log_path();
        let existed = match fs::metadata(&path) {
            Ok(found) if found.is_file() => true,
            Ok(_) => return Err(not_a_regular_file(&path)),
            Err(_) => false,
        };
        let mut options = log_options();
        options.create(true);
        platform::owner_only(&mut options);
        match fs::create_dir_all(&self.dir).and_then(|()| options.open(&path)) {
            // The path may name something else by now; the opened file
            // settles it.
            Ok(log) if log.metadata()?.is_file() => Ok(path),
            Ok(_) => Err(not_a_regular_file(&path)),
            Err(error) => {
                let action = if existed { "write to" } else { "create" };
                // Only a refusal goes away outside a sandbox; a mistaken
                // path does not.
                let advice = match error.kind() {
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                        if !existed =>
                    {
                        "; run `cargo-queue --log` outside the sandbox"
                    }
                    _ => "",
                };
                let message = format!("cannot {action} {} ({error}){advice}", path.display());
                Err(io::Error::new(error.kind(), message))
            }
        }
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("runs.log")
    }

    /// Waits until this run may start, telling the user whom it waits for,
    /// then notes `name` for the runs that queue behind this one.
    pub fn wait_for_turn(&self, name: &str, side: bool) -> io::Result<Turn> {
        let side_memory: Option<&dyn Fn() -> Memory> = side.then_some(&platform::side_memory);
        self.wait(
            name,
            &Timing::REAL,
            platform::memory,
            side_memory,
            |message| {
                let _ = writeln!(io::stderr().lock(), "cargo-queue: {message}");
            },
        )
    }

    /// Checks the queue every `timing.poll` until this run may start, and
    /// reports whom it waits for: at first, every `timing.report` after, and
    /// how long it took.
    fn wait(
        &self,
        name: &str,
        timing: &Timing,
        mut memory: impl FnMut() -> Memory,
        side_memory: Option<&dyn Fn() -> Memory>,
        mut report: impl FnMut(String),
    ) -> io::Result<Turn> {
        let waiting = Instant::now();
        // The latest reason to wait; none yet while the gate stays busy.
        let mut blocked = None;
        let mut next_report = None;
        let queued = SystemTime::now();
        let mut ticket = Ticket::new(self);
        let turn = loop {
            match self.try_start(name, timing, &mut memory, side_memory, &mut ticket)? {
                Attempt::Started(slot) => {
                    break Turn {
                        _slot: slot,
                        log: self.log_path(),
                        queued,
                        waited: waiting.elapsed(),
                        started: Instant::now(),
                    };
                }
                Attempt::Blocked(reason) => blocked = Some(reason),
                Attempt::Busy => {}
            }
            let message = match next_report {
                None => Some(format!(
                    "waiting for {}",
                    self.describe(blocked.as_ref(), side_memory.is_some())?
                )),
                Some(at) if Instant::now() >= at => Some(format!(
                    "still waiting after {:.0}s for {}",
                    waiting.elapsed().as_secs_f64(),
                    self.describe(blocked.as_ref(), side_memory.is_some())?
                )),
                Some(_) => None,
            };
            if let Some(message) = message {
                report(message);
                next_report = Some(next_report.unwrap_or(waiting) + timing.report);
            }
            thread::sleep(timing.poll);
        };
        if next_report.is_some() {
            report(format!(
                "started after {:.0}s",
                waiting.elapsed().as_secs_f64()
            ));
        }
        Ok(turn)
    }

    /// Takes a slot and notes `name` in it if this run may start now.
    fn try_start(
        &self,
        name: &str,
        timing: &Timing,
        memory: &mut impl FnMut() -> Memory,
        side_memory: Option<&dyn Fn() -> Memory>,
        ticket: &mut Ticket<'_>,
    ) -> io::Result<Attempt> {
        let Some(_gate) = self.enter_gate()? else {
            // Skip one poll without losing the time already given to the
            // same head. A crowded gate could otherwise keep it first forever.
            if let Some((_, since)) = &mut ticket.stalled_head {
                let now = Instant::now();
                *since = since.checked_add(timing.poll).unwrap_or(now).min(now);
            }
            return Ok(Attempt::Busy);
        };
        let mut numbers = self.slot_numbers()?;
        if numbers.is_empty() {
            // A queue nobody has set up has one slot.
            self.create_slot(Numbered(1))?;
            numbers.insert(1);
        }
        let mut slots = self.scan(&numbers, side_memory.is_some(), Some(ticket))?;
        let decision = slots.judge(timing, memory, side_memory, Some(ticket));
        Ok(match decision {
            Ok(slot) => {
                ticket.leave();
                // Write the note before opening the gate so the next run
                // sees when this one started.
                Attempt::Started(Slot {
                    holder: write_holder(&self.holder_path(slot), name),
                    _lock: slots.free.remove(&slot).expect("a chosen slot is locked"),
                })
            }
            Err(reason) => {
                if !matches!(reason, Reason::Earlier { .. }) {
                    ticket.stalled_head = None;
                }
                ticket.join(slots.tickets, name);
                Attempt::Blocked(Blocked {
                    slots: slots.running.into_keys().collect(),
                    reason,
                })
            }
        })
    }

    /// Under the gate, keep the first free numbered slot and the free
    /// side slot locked until the decision. Plain runs never open the latter.
    fn scan(
        &self,
        numbers: &BTreeSet<u32>,
        side: bool,
        ticket: Option<&mut Ticket<'_>>,
    ) -> io::Result<Slots> {
        let mut free = BTreeMap::new();
        let mut running = BTreeMap::new();
        for slot in numbers
            .iter()
            .copied()
            .map(Numbered)
            .chain(side.then_some(Side))
        {
            let Some(lock) = self.open_slot(slot)? else {
                continue;
            };
            match lock.try_lock() {
                Ok(()) if free.is_empty() || slot == Side => {
                    free.insert(slot, lock);
                }
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    running.insert(slot, None);
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        // A full queue needs no start times. Status also needs the names
        // and ages to display, including that of the side run.
        for (&slot, note) in &mut running {
            if ticket.is_none() || (!free.is_empty() && slot != Side) {
                *note = self.note(slot);
            }
        }
        Ok(Slots {
            free,
            running,
            now: SystemTime::now(),
            tickets: Tickets::read(self, ticket),
        })
    }

    /// The queue as a new run would find it, for `--status`. Creates
    /// nothing and keeps no lock. A run started `inside` a queued command
    /// does not join the queue, so the last line says that instead.
    pub fn status(&self, inside: bool) -> io::Result<String> {
        self.report(
            Timing::REAL.ramp_up,
            platform::memory(),
            platform::side_memory,
            inside,
        )
    }

    fn report(
        &self,
        ramp_up: Duration,
        memory: Memory,
        side_memory: impl Fn() -> Memory,
        inside: bool,
    ) -> io::Result<String> {
        let mut lines = vec![format!("queue: {}", self.dir.display())];
        let memory_line = match memory {
            Memory::Spare => "memory: to spare",
            Memory::Tight => "memory: under pressure",
            Memory::Unknown => "memory: unavailable",
        };
        let inspection = self.inspect(&mut lines, ramp_up, memory, &side_memory)?;
        lines.push(memory_line.to_owned());
        if inside {
            lines.push(
                "a run started here would start at once (inside a queued command)".to_owned(),
            );
        } else {
            let verdict = match inspection {
                Inspection::NotSetUp => "would start if it can create the queue's files; \
                    where it cannot, run `cargo-queue --setup` outside the sandbox first"
                    .to_owned(),
                Inspection::Busy => "cannot be judged now: another run holds gate.lock".to_owned(),
                Inspection::Judged { plain, side } => {
                    if let Some(side) = side {
                        lines.push(format!("a new run with --side {}", verdict(side)));
                    }
                    verdict(plain)
                }
            };
            lines.push(format!("a new run {verdict}"));
        }
        Ok(lines.join("\n"))
    }

    /// Adds a line per slot to `lines` and judges a new run, as far as the
    /// queue can be read without creating anything.
    fn inspect(
        &self,
        lines: &mut Vec<String>,
        ramp_up: Duration,
        memory: Memory,
        side_memory: &dyn Fn() -> Memory,
    ) -> io::Result<Inspection> {
        let path = self.dir.join("gate.lock");
        let gate = match File::open(&path) {
            Ok(gate) => gate,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Inspection::NotSetUp);
            }
            Err(error) => return Err(cannot_open(&path, error)),
        };
        let Some(_gate) = keep_gate(gate)? else {
            return Ok(Inspection::Busy);
        };
        let numbers = self.slot_numbers()?;
        if numbers.is_empty() {
            return Ok(Inspection::NotSetUp);
        }
        let timing = Timing {
            ramp_up,
            ..Timing::REAL
        };
        let slots = self.scan(&numbers, true, None)?;
        for number in numbers {
            lines.push(slots.line(Numbered(number)));
        }
        let side = if slots.free.contains_key(&Side) || slots.running.contains_key(&Side) {
            lines.push(slots.line(Side));
            Some(slots.judge(&timing, || memory, Some(side_memory), None))
        } else {
            None
        };
        lines.extend(slots.tickets.line(slots.now));
        let plain = slots.judge(&timing, || memory, None, None);
        Ok(Inspection::Judged { plain, side })
    }

    /// Takes `gate.lock`, creating it if need be, unless another run keeps
    /// it for `GATE_PATIENCE`.
    fn enter_gate(&self) -> io::Result<Option<File>> {
        keep_gate(open_or_create(&self.dir.join("gate.lock"))?)
    }

    /// The note of the run in this slot, if it wrote one.
    fn note(&self, slot: SlotId) -> Option<Note> {
        Note::read(&fs::read_to_string(self.holder_path(slot)).ok()?)
    }

    /// Whom a run waits for and why, for its messages. Without a decision
    /// yet, the runs whose notes count stand in.
    fn describe(&self, blocked: Option<&Blocked>, side: bool) -> io::Result<String> {
        if let Some(blocked) = blocked
            && let Reason::Earlier { name, .. } = &blocked.reason
        {
            return Ok(format!("{name}{}", blocked.reason.suffix()));
        }
        let holders: Vec<String> = match blocked {
            Some(blocked) => blocked
                .slots
                .iter()
                .map(|&slot| {
                    self.note(slot)
                        .map_or_else(|| "another build".to_owned(), |note| note.name)
                })
                .collect(),
            None => self
                .slot_numbers()?
                .into_iter()
                .map(Numbered)
                .chain(side.then_some(Side))
                .filter_map(|slot| self.note(slot))
                .map(|note| note.name)
                .collect(),
        };
        let holders = match holders.as_slice() {
            [] => "another build".to_owned(),
            [holder] => holder.clone(),
            holders => format!("{} runs: {}", holders.len(), holders.join("; ")),
        };
        let reason = blocked.map_or("", |blocked| blocked.reason.suffix());
        Ok(format!("{holders}{reason}"))
    }

    /// The numbered slots that exist.
    fn slot_numbers(&self) -> io::Result<BTreeSet<u32>> {
        let mut numbers = BTreeSet::new();
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            let number = name
                .to_str()
                .and_then(|name| name.strip_suffix(".lock"))
                .and_then(|number| number.parse::<u32>().ok())
                .filter(|&number| number > 0 && name == format!("{number}.lock").as_str());
            numbers.extend(number);
        }
        Ok(numbers)
    }

    /// Only the side slot may be absent. Numbered slots were listed
    /// under the same gate that keeps setup from removing them.
    fn open_slot(&self, slot: SlotId) -> io::Result<Option<File>> {
        let path = self.lock_path(slot);
        match File::open(&path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if slot == Side && error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(cannot_open(&path, error)),
        }
    }

    fn create_slot(&self, slot: SlotId) -> io::Result<File> {
        open_or_create(&self.lock_path(slot))
    }

    fn lock_path(&self, slot: SlotId) -> PathBuf {
        self.dir.join(slot.file("lock"))
    }

    fn holder_path(&self, slot: SlotId) -> PathBuf {
        self.dir.join(slot.file("holder"))
    }
}

/// Holds a slot; another run may take it once this is dropped.
pub struct Turn {
    _slot: Slot,
    /// `runs.log` in the queue directory, whether or not it exists.
    log: PathBuf,
    /// When this run joined the queue.
    queued: SystemTime,
    /// How long it was in the queue before it took the slot.
    waited: Duration,
    /// When it took the slot.
    started: Instant,
}

impl Turn {
    /// Adds this run to `runs.log` if the user keeps one: how its command,
    /// started in `directory`, ended. Recording is best effort, like the
    /// holder note; a run that cannot write the line goes unrecorded.
    pub fn record(&self, code: i32, directory: &str, command: &str) {
        let line = record_line(
            self.queued,
            self.waited,
            self.started.elapsed(),
            code,
            directory,
            command,
        );
        // Appending without creating: the file's presence is the switch.
        // Only a regular file is a record, whatever the path named a moment
        // ago, so the opened file is what gets checked.
        if let Ok(mut log) = log_options().open(&self.log)
            && log.metadata().is_ok_and(|log| log.is_file())
        {
            // One write, so lines of runs that end together stay whole.
            let _ = log.write_all(line.as_bytes());
        }
    }
}

/// A line of `runs.log`: the tab-separated time the run joined the queue in
/// seconds since the Unix epoch, seconds waited, seconds from taking the
/// slot until the command ended, exit code, pid, directory and command.
/// The times are to the millisecond, finer than the pause between a waiting
/// run's checks, so the order in which runs joined and started can be told.
fn record_line(
    queued: SystemTime,
    waited: Duration,
    ran: Duration,
    code: i32,
    directory: &str,
    command: &str,
) -> String {
    let queued = queued.duration_since(UNIX_EPOCH).unwrap_or_default();
    format!(
        "{}.{:03}\t{:.3}\t{:.3}\t{code}\t{}\t{}\t{}\n",
        queued.as_secs(),
        queued.subsec_millis(),
        waited.as_secs_f64(),
        ran.as_secs_f64(),
        process::id(),
        Note::one_line(directory),
        Note::one_line(command),
    )
}

/// A slot's lock and the note beside it.
struct Slot {
    /// The note this run wrote, or `None` when it could not write one.
    holder: Option<File>,
    _lock: File,
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Runs before the fields drop and release the lock, so a later holder
        // that cannot write a note is never shown as this command.
        if let Some(holder) = &self.holder {
            let _ = holder.set_len(0);
        }
    }
}

/// A note that counts, as the process that wrote it runs.
struct Note {
    /// The run as waiting runs print it.
    name: String,
    /// When the run wrote it.
    started: SystemTime,
}

impl Note {
    /// The note this process leaves, unless the system will not say which
    /// process it is.
    fn write(name: &str) -> Option<String> {
        let pid = process::id();
        let incarnation = platform::incarnation(pid)?;
        let started = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let name = Self::one_line(name);
        Some(format!(
            "{pid} {incarnation} {}\n{name}\n",
            started.as_secs()
        ))
    }

    /// The note in `contents` if its writer still runs. Any other note was
    /// left by a run that ended without clearing it, and the run in the slot
    /// now could not write its own.
    fn read(contents: &str) -> Option<Self> {
        let (writer, name) = contents.split_once('\n')?;
        let mut writer = writer.split(' ');
        let pid = writer.next()?.parse().ok()?;
        let incarnation = writer.next()?;
        let started = UNIX_EPOCH.checked_add(Duration::from_secs(writer.next()?.parse().ok()?))?;
        (platform::incarnation(pid).as_deref() == Some(incarnation)).then(|| Self {
            name: Self::one_line(name.strip_suffix('\n').unwrap_or(name)),
            started,
        })
    }

    fn one_line(name: &str) -> String {
        name.replace(char::is_control, " ")
    }
}

/// The slots and tickets seen in one pass under the gate. Status judges
/// both kinds of run from this same snapshot.
struct Slots {
    free: BTreeMap<SlotId, File>,
    running: BTreeMap<SlotId, Option<Note>>,
    tickets: Tickets,
    now: SystemTime,
}

impl Slots {
    fn judge(
        &self,
        timing: &Timing,
        memory: impl FnOnce() -> Memory,
        side_memory: Option<&dyn Fn() -> Memory>,
        ticket: Option<&mut Ticket<'_>>,
    ) -> Result<SlotId, Reason> {
        let main = self.free.keys().copied().find(|slot| *slot != Side);
        let side = side_memory.filter(|_| self.free.contains_key(&Side));
        if main.is_none() && side.is_none() {
            return Err(Reason::Full);
        }

        let mut latest = None;
        for (&slot, note) in &self.running {
            if slot != Side {
                let start = note.as_ref().ok_or(Reason::Unrecorded)?.started;
                latest = latest.max(Some(start));
            }
        }
        let slot = if let Some(start) = latest {
            // A start time ahead of the clock counts as just now.
            if self.now.duration_since(start).unwrap_or_default() < timing.ramp_up {
                return Err(Reason::Starting);
            }
            // A side run beside a numbered run takes nothing from waiters
            // for numbered slots. If it cannot, try the normal queue.
            let reason = match side.map(|check| check()) {
                Some(Memory::Spare) => return Ok(Side),
                Some(Memory::Tight) => Reason::Tight,
                Some(Memory::Unknown) => Reason::Unknown,
                None => Reason::Full,
            };
            let number = main.ok_or(reason)?;
            match memory() {
                Memory::Spare => number,
                Memory::Tight => return Err(Reason::Tight),
                Memory::Unknown => return Err(Reason::Unknown),
            }
        } else if side.is_some() {
            Side
        } else {
            main.ok_or(Reason::Full)?
        };
        // With no numbered run, even a side run must yield. Otherwise it
        // could start just as the oldest waiter takes the idle main slot.
        match self.tickets.earlier(ticket, timing.grace) {
            Some(reason) => Err(reason),
            None => Ok(slot),
        }
    }

    fn line(&self, slot: SlotId) -> String {
        let state = match self.running.get(&slot) {
            None => "free".to_owned(),
            Some(None) => "in use by a run that left no note".to_owned(),
            Some(Some(note)) => match self.now.duration_since(note.started) {
                Ok(held) => format!("{} (held for {})", note.name, elapsed(held)),
                Err(_) => note.name.clone(),
            },
        };
        format!("{}: {state}", slot.label())
    }
}

/// How far `--status` could look.
enum Inspection {
    NotSetUp,
    Busy,
    Judged {
        plain: Result<SlotId, Reason>,
        side: Option<Result<SlotId, Reason>>,
    },
}

fn verdict(result: Result<SlotId, Reason>) -> String {
    match result {
        Ok(_) => "would start".to_owned(),
        Err(Reason::Full) => "would wait for a free slot".to_owned(),
        Err(Reason::Earlier { count: 1, .. }) => "would wait for an earlier run".to_owned(),
        Err(Reason::Earlier { count, .. }) => format!("would wait for {count} earlier runs"),
        Err(reason) => format!("would wait{}", reason.suffix()),
    }
}

enum Attempt {
    Started(Slot),
    Blocked(Blocked),
    /// Another run has kept `gate.lock` for too long, so nothing was checked.
    Busy,
}

/// Why a run cannot start yet, and the slots of the runs it waits for.
struct Blocked {
    slots: Vec<SlotId>,
    reason: Reason,
}

enum Reason {
    /// A slot could be taken now, but another run has waited longer.
    Earlier { name: String, count: usize },
    /// Every slot this run may take is in use.
    Full,
    /// Another run did not record when it started, so it may have only
    /// just started.
    Unrecorded,
    /// Another run started too recently to tell how much memory it needs.
    Starting,
    /// A slot is free, but memory is not.
    Tight,
    /// A slot is free, but the system does not tell how much memory is.
    Unknown,
}

impl Reason {
    fn suffix(&self) -> &'static str {
        match self {
            Self::Earlier { .. } => " (it joined the queue earlier)",
            Self::Full => "",
            Self::Unrecorded => " (another run did not record when it started)",
            Self::Starting => " (another run is still starting)",
            Self::Tight => " (memory is under pressure)",
            Self::Unknown => " (memory information is unavailable)",
        }
    }
}

/// Locks the opened `gate.lock` unless another run keeps it for
/// `GATE_PATIENCE`.
fn keep_gate(gate: File) -> io::Result<Option<File>> {
    let deadline = Instant::now() + GATE_PATIENCE;
    loop {
        match gate.try_lock() {
            Ok(()) => return Ok(Some(gate)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// A length of time as `--status` prints it, such as `45s`, `3m12s` or
/// `2h05m`.
fn elapsed(time: Duration) -> String {
    let seconds = time.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Opens a lock file read-only, which is all locking needs, so a sandbox
/// that denies writes to it still queues. Only a missing file needs writes.
fn open_or_create(path: &Path) -> io::Result<File> {
    match File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => create(path).map_err(|error| {
            let message = format!(
                "cannot create {} ({error}); run `cargo-queue --setup` once outside the sandbox",
                path.display()
            );
            io::Error::new(error.kind(), message)
        }),
        result => result.map_err(|error| cannot_open(path, error)),
    }
}

fn create(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// How `runs.log` is opened: for appending, and without waiting, since a
/// named pipe in its place would wait for a reader while a run holds its
/// slot.
fn log_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.append(true);
    platform::without_waiting(&mut options);
    options
}

fn not_a_regular_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a regular file", path.display()),
    )
}

fn cannot_open(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot open {} ({error})", path.display()),
    )
}

/// Writes the note if this run may; a sandboxed run leaves waiters to print
/// "another build" instead.
fn write_holder(path: &Path, name: &str) -> Option<File> {
    let mut file = File::create(path).ok()?;
    file.write_all(Note::write(name)?.as_bytes()).ok()?;
    Some(file)
}

#[cfg(test)]
mod tests {
    use std::process::{self, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread::JoinHandle;

    use tempfile::TempDir;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);
    /// Longer than any test, so a run that started stays starting.
    const FOREVER: Duration = Duration::from_secs(3600);

    fn queue_dir() -> TempDir {
        tempfile::tempdir().expect("create a temporary directory")
    }

    /// A queue nobody has set up.
    fn bare_queue(dir: &TempDir) -> Queue {
        Queue {
            dir: dir.path().join("queue"),
        }
    }

    fn queue(dir: &TempDir, slots: u32) -> Queue {
        let queue = bare_queue(dir);
        set_up(&queue, slots).expect("set up the queue");
        queue
    }

    fn set_up(queue: &Queue, slots: u32) -> io::Result<()> {
        queue.set_up(NonZeroU32::new(slots).expect("at least one slot"), false)
    }

    fn with_side(dir: &TempDir, slots: u32) -> Queue {
        let queue = bare_queue(dir);
        queue.set_up(NonZeroU32::new(slots).unwrap(), true).unwrap();
        queue
    }

    fn files(queue: &Queue) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(&queue.dir)
            .expect("list the queue")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .into_string()
                    .expect("a UTF-8 name")
            })
            .collect();
        names.sort();
        names
    }

    fn timing(ramp_up: Duration) -> Timing {
        Timing {
            poll: Duration::from_millis(1),
            report: Duration::from_millis(10),
            ramp_up,
            ..Timing::REAL
        }
    }

    /// A run as cargo-queue names it in its note.
    fn name(command: &str) -> String {
        format!("pid {} in /work: {command}", process::id())
    }

    /// A run that has to start without waiting.
    fn start(queue: &Queue, command: &str) -> Turn {
        let report = |message| panic!("{command} had to wait: {message}");
        queue
            .wait(
                &name(command),
                &timing(Duration::ZERO),
                || Memory::Spare,
                None,
                report,
            )
            .expect("a turn")
    }

    /// A run that may wait, in its own thread.
    fn wait(queue: &Queue, command: &str, ramp_up: Duration, memory: Memory) -> Waiter {
        let (sender, messages) = mpsc::channel();
        let queue = queue.clone();
        let name = name(command);
        let run = thread::spawn(move || {
            queue.wait(
                &name,
                &timing(ramp_up),
                || memory,
                None,
                |message| {
                    sender.send(message).expect("collect the message");
                },
            )
        });
        Waiter {
            run,
            messages,
            deadline: Instant::now() + TIMEOUT,
        }
    }

    /// The name in slot `number`'s note, whoever wrote it.
    fn holder(queue: &Queue, number: u32) -> String {
        let note = fs::read_to_string(queue.holder_path(Numbered(number))).expect("read the note");
        note.lines().nth(1).unwrap_or_default().to_owned()
    }

    /// Makes the run in slot `number` look as if it started long ago.
    fn age(queue: &Queue, number: u32) {
        let path = queue.holder_path(Numbered(number));
        let note = fs::read_to_string(&path).expect("read the note");
        let (writer, name) = note.split_once('\n').expect("a note of two lines");
        let (process, _started) = writer.rsplit_once(' ').expect("a start");
        fs::write(path, format!("{process} 0\n{name}")).expect("backdate the note");
    }

    /// The pid of a process that has exited.
    fn ended_pid() -> u32 {
        let mut child = Command::new(env::current_exe().expect("this executable"))
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .expect("start a process");
        child.wait().expect("wait for it");
        child.id()
    }

    struct Waiter {
        run: JoinHandle<io::Result<Turn>>,
        messages: Receiver<String>,
        /// When the test gives up, however many messages still arrive.
        deadline: Instant,
    }

    impl Waiter {
        fn message(&self) -> String {
            let left = self.deadline.saturating_duration_since(Instant::now());
            self.messages.recv_timeout(left).expect("a message")
        }

        /// Skips messages until one ends with `suffix`.
        fn until(&self, suffix: &str) {
            while !self.message().ends_with(suffix) {}
        }

        /// Waits for the turn, whatever the run printed.
        fn turn(self) -> Turn {
            while !self.run.is_finished() {
                assert!(Instant::now() < self.deadline, "the run did not start");
                thread::sleep(Duration::from_millis(1));
            }
            self.run.join().expect("the waiter").expect("a turn")
        }

        /// Waits for the turn and checks that the run reported its start.
        fn reported_turn(self) -> Turn {
            loop {
                let message = self.message();
                if !message.starts_with("still waiting after ") {
                    assert!(message.starts_with("started after "), "{message}");
                    return self.turn();
                }
            }
        }
    }

    /// One poll without sleeping, so tests can choose which waiter goes next.
    fn poll(queue: &Queue, command: &str, ticket: &mut Ticket<'_>) -> Attempt {
        queue
            .try_start(
                command,
                &Timing::REAL,
                &mut || Memory::Unknown,
                None,
                ticket,
            )
            .expect("check the queue")
    }

    #[test]
    fn side_waits_for_all_numbered_starts_and_uses_its_own_memory_check() {
        let dir = queue_dir();
        let queue = with_side(&dir, 2);
        let _one = start(&queue, "one");
        let _two = start(&queue, "two");
        age(&queue, 1);
        let mut earlier = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "earlier", &mut earlier),
            Attempt::Blocked(_)
        ));
        let mut run = Ticket::new(&queue);
        let check = |run: &mut Ticket<'_>, side| {
            queue
                .try_start(
                    "light",
                    &timing(FOREVER),
                    &mut || panic!("main is full"),
                    Some(&|| side),
                    run,
                )
                .unwrap()
        };
        let report = |side| {
            queue
                .report(FOREVER, Memory::Spare, || side, false)
                .unwrap()
        };
        for (side, reason) in [
            (Memory::Spare, "another run is still starting"),
            (Memory::Tight, "memory is under pressure"),
            (Memory::Unknown, "memory information is unavailable"),
        ] {
            let status = report(side);
            assert!(status.ends_with(&format!(
                "a new run with --side would wait ({reason})\na new run would wait for a free slot"
            )), "{status}");
            let Attempt::Blocked(blocked) = check(&mut run, side) else {
                panic!("expected to wait: {reason}");
            };
            assert_eq!(
                queue.describe(Some(&blocked), true).unwrap(),
                format!("2 runs: {}; {} ({reason})", name("one"), name("two"))
            );
            age(&queue, 2);
        }
        let path = queue.holder_path(Numbered(1));
        let note = fs::read(&path).unwrap();
        fs::write(&path, "").unwrap();
        assert!(matches!(
            check(&mut run, Memory::Spare),
            Attempt::Blocked(Blocked {
                reason: Reason::Unrecorded,
                ..
            })
        ));
        fs::write(&path, note).unwrap();

        let first = queue.dir.join("wait/1.wait");
        let second = queue.dir.join("wait/2.wait");
        assert!(second.exists());
        let status = queue
            .report(FOREVER, Memory::Tight, || Memory::Spare, false)
            .unwrap();
        assert!(
            status.contains("side slot: free\nwaiting: 2 runs, the first for "),
            "{status}"
        );
        assert!(status.ends_with("memory: under pressure\na new run with --side would start\na new run would wait for a free slot"), "{status}");
        let Attempt::Started(_slot) = check(&mut run, Memory::Spare) else {
            panic!("the open side slot should pass the earlier ticket");
        };
        assert_eq!(queue.note(Side).unwrap().name, "light");
        assert!(first.exists());
        assert!(!second.exists());
    }

    #[test]
    fn a_waiter_can_switch_to_the_side_slot_while_a_numbered_slot_is_free() {
        let dir = queue_dir();
        let queue = with_side(&dir, 2);
        let _main = start(&queue, "main");
        age(&queue, 1);
        let mut older = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "older", &mut older),
            Attempt::Blocked(_)
        ));
        let mut run = Ticket::new(&queue);
        let check = |run: &mut Ticket<'_>, side| {
            queue
                .try_start(
                    "light",
                    &Timing::REAL,
                    &mut || Memory::Spare,
                    Some(&|| side),
                    run,
                )
                .unwrap()
        };
        assert!(matches!(
            check(&mut run, Memory::Unknown),
            Attempt::Blocked(Blocked {
                reason: Reason::Earlier { .. },
                ..
            })
        ));
        let status = queue
            .report(Timing::REAL.ramp_up, Memory::Spare, || Memory::Spare, false)
            .unwrap();
        assert!(
            status.ends_with(
                "a new run with --side would start\na new run would wait for 2 earlier runs"
            ),
            "{status}"
        );
        let Attempt::Started(_side) = check(&mut run, Memory::Spare) else {
            panic!("the side slot is open now");
        };
        assert_eq!(queue.note(Side).unwrap().name, "light");
        assert!(queue.note(Numbered(2)).is_none());
        assert!(queue.dir.join("wait/1.wait").exists());
        assert!(!queue.dir.join("wait/2.wait").exists());
    }

    #[test]
    fn a_closed_side_gate_falls_back_to_the_numbered_queue_in_order() {
        let dir = queue_dir();
        let queue = with_side(&dir, 2);
        let _one = start(&queue, "one");
        age(&queue, 1);
        let mut run = Ticket::new(&queue);
        let check = |run: &mut Ticket<'_>, main| {
            queue
                .try_start(
                    "light",
                    &Timing::REAL,
                    &mut || main,
                    Some(&|| Memory::Tight),
                    run,
                )
                .unwrap()
        };
        let report = || {
            queue
                .report(Duration::ZERO, Memory::Spare, || Memory::Tight, false)
                .unwrap()
        };
        assert!(report().ends_with("a new run with --side would start\na new run would start"));
        let mut earlier = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "earlier", &mut earlier),
            Attempt::Blocked(_)
        ));
        assert!(report().ends_with(
            "a new run with --side would wait for an earlier run\n\
             a new run would wait for an earlier run"
        ));
        assert!(matches!(
            check(&mut run, Memory::Spare),
            Attempt::Blocked(Blocked {
                reason: Reason::Earlier { .. },
                ..
            })
        ));
        assert!(run.stalled_head.is_some());
        assert!(matches!(
            check(&mut run, Memory::Tight),
            Attempt::Blocked(Blocked {
                reason: Reason::Tight,
                ..
            })
        ));
        assert!(run.stalled_head.is_none());
        drop(earlier);
        let Attempt::Started(_slot) = check(&mut run, Memory::Spare) else {
            panic!("a numbered slot is available");
        };
        assert_eq!(holder(&queue, 2), "light");
        assert!(!queue.holder_path(Side).exists());
        assert!(!queue.dir.join("wait/2.wait").exists());
    }

    #[test]
    fn a_side_run_yields_when_the_last_numbered_run_ends() {
        let dir = queue_dir();
        let queue = with_side(&dir, 1);
        let holder = start(&queue, "main");
        let mut older = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "older", &mut older),
            Attempt::Blocked(_)
        ));
        drop(holder);
        let status = queue.status(false).unwrap();
        assert!(
            status.contains("slot 1: free\nside slot: free\nwaiting: 1 run,"),
            "{status}"
        );
        assert!(status.ends_with("a new run with --side would wait for an earlier run\na new run would wait for an earlier run"), "{status}");
        let mut run = Ticket::new(&queue);
        let check = |run: &mut Ticket<'_>| {
            queue
                .try_start(
                    "light",
                    &Timing::REAL,
                    &mut || panic!("idle"),
                    Some(&|| panic!("idle")),
                    run,
                )
                .unwrap()
        };
        let Attempt::Blocked(blocked) = check(&mut run) else {
            panic!("the earlier run has first choice");
        };
        assert_eq!(
            queue.describe(Some(&blocked), true).unwrap(),
            "older (it joined the queue earlier)"
        );
        assert!(queue.status(false).unwrap().ends_with("a new run with --side would wait for 2 earlier runs\na new run would wait for 2 earlier runs"));
        drop(older);
        let Attempt::Started(_slot) = check(&mut run) else {
            panic!("now first")
        };
        assert_eq!(queue.note(Side).unwrap().name, "light");
        assert!(queue.note(Numbered(1)).is_none());
    }

    #[test]
    fn setup_checks_all_surplus_slots_before_removing_any() {
        let dir = queue_dir();
        let queue = with_side(&dir, 3);
        let side = queue.wait_for_turn("light", true).unwrap();
        let _one = start(&queue, "one");
        let two = start(&queue, "two");
        let before = files(&queue);
        let error = set_up(&queue, 1).unwrap_err().to_string();
        assert!(
            error.contains("slot 2") && error.contains("side slot"),
            "{error}"
        );
        assert_eq!(files(&queue), before);
        drop(two);
        let error = set_up(&queue, 1).unwrap_err().to_string();
        assert!(error.starts_with("side slot is in use"), "{error}");
        assert_eq!(files(&queue), before);
        queue.set_up(NonZeroU32::MIN, true).unwrap();
        assert_eq!(queue.note(Side).unwrap().name, "light");
        drop(side);
        set_up(&queue, 1).unwrap();
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
    }

    #[test]
    fn a_run_cannot_take_the_slot_back_ahead_of_a_waiter() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let first = start(&queue, "first");
        let mut second = Ticket::new(&queue);
        let mut again = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, &name("second"), &mut second),
            Attempt::Blocked(Blocked {
                reason: Reason::Full,
                ..
            })
        ));
        let wait = queue.dir.join("wait");
        let head = wait.join("1.wait");
        let next = wait.join("2.wait");
        let note = fs::read_to_string(&head).expect("the first ticket");
        drop(first);
        let status = || queue.status(false).expect("a report");
        assert!(status().ends_with("a new run would wait for an earlier run"));
        for _ in 0..2 {
            let Attempt::Blocked(blocked) = poll(&queue, &name("first"), &mut again) else {
                panic!("the earlier waiter must go first");
            };
            assert_eq!(
                queue.describe(Some(&blocked), false).unwrap(),
                format!("{} (it joined the queue earlier)", name("second"))
            );
            assert_eq!(fs::read_to_string(&head).unwrap(), note);
            assert!(next.exists());
            assert!(!wait.join("3.wait").exists());
        }
        assert!(status().ends_with("a new run would wait for 2 earlier runs"));
        let Attempt::Started(slot) = poll(&queue, &name("second"), &mut second) else {
            panic!("the first waiter must be able to start");
        };
        assert!(!head.exists());
        assert!(next.exists());
        drop(slot);
        assert!(matches!(
            poll(&queue, &name("first"), &mut again),
            Attempt::Started(_)
        ));
        assert!(!next.exists());
    }

    #[test]
    fn an_unticketed_run_yields_only_to_the_waiters_it_found() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let holder = start(&queue, "holder");
        let wait = queue.dir.join("wait");
        // Exhaust the sequence numbers to prevent registration on every OS.
        let full = wait.join(format!("{}.wait", u64::MAX));
        fs::create_dir(&full).unwrap();
        let mut empty = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "empty", &mut empty),
            Attempt::Blocked(_)
        ));

        let first = wait.join("1.wait");
        fs::write(&first, Note::write("first").unwrap()).unwrap();
        let mut run = Ticket::new(&queue);
        let mut stalled = Ticket::new(&queue);
        for ticket in [&mut run, &mut stalled] {
            assert!(matches!(poll(&queue, "run", ticket), Attempt::Blocked(_)));
        }
        drop(holder);
        assert!(matches!(
            poll(&queue, "empty", &mut empty),
            Attempt::Started(_)
        ));

        let later = wait.join("2.wait");
        fs::write(&later, Note::write("later").unwrap()).unwrap();
        for ticket in [&mut run, &mut stalled] {
            let Attempt::Blocked(blocked) = poll(&queue, "run", ticket) else {
                panic!("the original waiter still has priority");
            };
            assert_eq!(
                queue.describe(Some(&blocked), false).unwrap(),
                "first (it joined the queue earlier)"
            );
        }
        // The later ticket cannot add to the grace period.
        stalled.stalled_head = Some((1, Instant::now() - Timing::REAL.grace));
        assert!(matches!(
            poll(&queue, "run", &mut stalled),
            Attempt::Started(_)
        ));

        // Even the same number belongs to a different waiter after reuse.
        fs::remove_file(&first).unwrap();
        fs::remove_file(later).unwrap();
        fs::remove_dir(full).unwrap();
        fs::write(&first, Note::write("replacement").unwrap()).unwrap();
        assert!(matches!(poll(&queue, "run", &mut run), Attempt::Started(_)));
        assert!(first.exists());
    }

    #[test]
    fn followers_of_a_stopped_head_get_successive_turns() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let head = queue.dir.join("wait/1.wait");
        fs::write(&head, Note::write("head").unwrap()).unwrap();
        let mut second = Ticket::new(&queue);
        let mut third = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "second", &mut second),
            Attempt::Blocked(_)
        ));
        assert!(matches!(
            poll(&queue, "third", &mut third),
            Attempt::Blocked(_)
        ));

        assert_eq!(Timing::REAL.grace, Duration::from_secs(2));
        let stalled = Some((1, Instant::now() - Timing::REAL.grace));
        second.stalled_head = stalled;
        third.stalled_head = stalled;
        // Poll out of order right after the first grace period.
        assert!(matches!(
            poll(&queue, "third", &mut third),
            Attempt::Blocked(_)
        ));
        let Attempt::Started(slot) = poll(&queue, "second", &mut second) else {
            panic!("the second waiter should start after one grace period");
        };
        assert!(matches!(
            poll(&queue, "third", &mut third),
            Attempt::Blocked(_)
        ));
        assert!(third.stalled_head.is_none());
        drop(slot);
        assert!(matches!(
            poll(&queue, "third", &mut third),
            Attempt::Blocked(_)
        ));
        third.stalled_head = Some((1, Instant::now() - Timing::REAL.grace));
        assert!(matches!(
            poll(&queue, "third", &mut third),
            Attempt::Started(_)
        ));
        assert!(head.exists());
    }

    #[test]
    fn a_busy_gate_pauses_the_grace_period() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        fs::write(queue.dir.join("wait/1.wait"), Note::write("head").unwrap()).unwrap();
        let mut run = Ticket::new(&queue);
        // Leave ample time for the assertions without sleeping between polls.
        let timing = Timing {
            poll: Duration::from_secs(5),
            grace: Duration::from_secs(10),
            ..Timing::REAL
        };
        let check = |ticket: &mut Ticket<'_>| {
            queue
                .try_start("run", &timing, &mut || Memory::Unknown, None, ticket)
                .unwrap()
        };
        assert!(matches!(check(&mut run), Attempt::Blocked(_)));
        let since = Instant::now() - timing.grace;
        run.stalled_head = Some((1, since));
        let gate = queue.enter_gate().unwrap().expect("the gate");
        assert!(matches!(check(&mut run), Attempt::Busy));
        assert_eq!(run.stalled_head, Some((1, since + timing.poll)));
        drop(gate);
        assert!(matches!(check(&mut run), Attempt::Blocked(_)));
        assert_eq!(run.stalled_head, Some((1, since + timing.poll)));

        // A busy poll just after the head changed cannot put the start
        // of its grace period in the future.
        let _gate = queue.enter_gate().unwrap().expect("the gate");
        let before = Instant::now();
        run.stalled_head = Some((1, before));
        assert!(matches!(check(&mut run), Attempt::Busy));
        let (head, paused) = run.stalled_head.expect("the same head");
        assert_eq!(head, 1);
        assert!((before..=Instant::now()).contains(&paused));
    }

    #[test]
    fn a_run_whose_ticket_disappears_rejoins_at_the_back() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let holder = start(&queue, "holder");
        let mut run = Ticket::new(&queue);
        assert!(matches!(poll(&queue, "run", &mut run), Attempt::Blocked(_)));
        let wait = queue.dir.join("wait");
        fs::write(wait.join("2.wait"), Note::write("other").unwrap()).unwrap();
        fs::remove_file(wait.join("1.wait")).unwrap();
        drop(holder);
        assert!(matches!(poll(&queue, "run", &mut run), Attempt::Blocked(_)));
        let note = fs::read_to_string(wait.join("3.wait")).expect("a new ticket");
        assert_eq!(Note::read(&note).unwrap().name, "run");
    }

    #[test]
    fn an_unreadable_own_ticket_does_not_cause_a_second_registration() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let _holder = start(&queue, "holder");
        let mut run = Ticket::new(&queue);
        assert!(matches!(poll(&queue, "run", &mut run), Attempt::Blocked(_)));
        let wait = queue.dir.join("wait");
        let own = wait.join("1.wait");
        fs::remove_file(&own).unwrap();
        fs::create_dir(&own).unwrap();
        assert!(matches!(poll(&queue, "run", &mut run), Attempt::Blocked(_)));
        assert!(own.is_dir());
        assert!(!wait.join("2.wait").exists());
    }

    #[test]
    fn numbering_passes_both_unreadable_and_dead_tickets() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let _holder = start(&queue, "holder");
        let wait = queue.dir.join("wait");
        let unreadable = wait.join("7.wait");
        fs::create_dir(&unreadable).unwrap();
        let mut first = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "first", &mut first),
            Attempt::Blocked(_)
        ));
        assert!(unreadable.is_dir());
        assert!(wait.join("8.wait").is_file());

        // A ticket removed during this scan still counts for numbering.
        let dead = wait.join("9.wait");
        fs::write(&dead, format!("{} gone 0\ndead\n", ended_pid())).unwrap();
        let mut second = Ticket::new(&queue);
        assert!(matches!(
            poll(&queue, "second", &mut second),
            Attempt::Blocked(_)
        ));
        assert!(!dead.exists());
        assert!(wait.join("10.wait").is_file());
    }

    #[test]
    fn only_time_with_the_same_head_and_an_eligible_slot_counts() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let first = start(&queue, "first");
        let wait = queue.dir.join("wait");
        let head = wait.join("1.wait");
        let next = wait.join("2.wait");
        fs::write(&head, Note::write("head").unwrap()).unwrap();
        fs::write(&next, Note::write("next").unwrap()).unwrap();
        let mut last = Ticket::new(&queue);
        let poll = |ticket: &mut Ticket<'_>, ramp_up, memory| {
            queue
                .try_start("last", &timing(ramp_up), &mut || memory, None, ticket)
                .unwrap()
        };
        let eligible = |ticket: &mut Ticket<'_>| poll(ticket, Duration::ZERO, Memory::Spare);
        let stall = |seq| Some((seq, Instant::now() - Timing::REAL.grace));
        for (ramp_up, memory) in [
            (FOREVER, Memory::Spare),
            (Duration::ZERO, Memory::Tight),
            (Duration::ZERO, Memory::Unknown),
        ] {
            assert!(matches!(eligible(&mut last), Attempt::Blocked(_)));
            assert_eq!(last.stalled_head.unwrap().0, 1);
            last.stalled_head = stall(1);
            assert!(matches!(
                poll(&mut last, ramp_up, memory),
                Attempt::Blocked(_)
            ));
            assert!(last.stalled_head.is_none());
        }
        drop(first);
        last.stalled_head = stall(1);
        fs::remove_file(head).unwrap();
        assert!(matches!(eligible(&mut last), Attempt::Blocked(_)));
        assert_eq!(last.stalled_head.unwrap().0, 2);
        last.stalled_head = stall(2);
        assert!(matches!(eligible(&mut last), Attempt::Started(_)));
        assert!(next.exists());
        assert!(!wait.join("3.wait").exists());
    }

    #[test]
    fn an_abandoned_wait_removes_only_its_own_ticket() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let _first = start(&queue, "first");
        let join = || {
            let mut ticket = Ticket::new(&queue);
            let attempt = queue
                .try_start(
                    "second",
                    &Timing::REAL,
                    &mut || Memory::Spare,
                    None,
                    &mut ticket,
                )
                .unwrap();
            assert!(matches!(attempt, Attempt::Blocked(_)));
            ticket
        };
        let path = queue.dir.join("wait/1.wait");
        let ticket = join();
        assert!(path.exists());
        drop(ticket);
        assert!(!path.exists());
        let ticket = join();
        let other = Note::write("replacement").unwrap();
        fs::write(&path, &other).unwrap();
        drop(ticket);
        assert_eq!(fs::read_to_string(path).unwrap(), other);
    }

    #[test]
    fn waiting_times_do_not_determine_ticket_order() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let dir = queue.dir.join("wait");
        let note = Note::write("head\nname").unwrap();
        let joined = Note::read(&note).unwrap().started;
        fs::write(dir.join("9.wait"), &note).unwrap();
        let line = |now| Tickets::read(&queue, None).line(now).unwrap();
        let before = joined - Duration::from_secs(1);
        let after = joined + Duration::from_secs(245);
        assert_eq!(line(before), "waiting: 1 run: head name");
        assert_eq!(line(after), "waiting: 1 run, for 4m05s: head name");
        let writer = note.lines().next().unwrap().rsplit_once(' ').unwrap().0;
        fs::write(dir.join("10.wait"), format!("{writer} 0\nlater\n")).unwrap();
        assert_eq!(line(before), "waiting: 2 runs, the first: head name");
        assert_eq!(
            line(after),
            "waiting: 2 runs, the first for 4m05s: head name"
        );

        let waiter = wait(&queue, "last", Duration::ZERO, Memory::Spare);
        let reason = "head name (it joined the queue earlier)";
        assert_eq!(waiter.message(), format!("waiting for {reason}"));
        let still = waiter.message();
        assert!(still.starts_with("still waiting after "), "{still}");
        assert!(still.ends_with(&format!("s for {reason}")), "{still}");
        assert!(dir.join("11.wait").is_file());
        fs::remove_file(dir.join("9.wait")).unwrap();
        fs::remove_file(dir.join("10.wait")).unwrap();
        let _run = waiter.reported_turn();
    }

    #[test]
    fn a_waiting_run_keeps_naming_the_current_holder() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let first = start(&queue, "first");
        let waiter = wait(&queue, "second", Duration::ZERO, Memory::Spare);
        assert_eq!(waiter.message(), format!("waiting for {}", name("first")));
        let still = waiter.message();
        assert!(still.starts_with("still waiting after "), "{still}");
        assert!(
            still.ends_with(&format!("s for {}", name("first"))),
            "{still}"
        );

        let renamed = Note::write(&name("renamed")).expect("a note");
        fs::write(queue.holder_path(Numbered(1)), renamed).expect("change the note");
        waiter.until(&format!("s for {}", name("renamed")));
        drop(first);
        let _second = waiter.reported_turn();
        assert_eq!(holder(&queue, 1), name("second"));
    }

    #[test]
    fn a_lone_run_starts_whatever_the_memory() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let mut unknown = || Memory::Unknown;
        let attempt = queue
            .try_start(
                &name("first"),
                &timing(FOREVER),
                &mut unknown,
                None,
                &mut Ticket::new(&queue),
            )
            .expect("an attempt");
        assert!(matches!(attempt, Attempt::Started(_)));
        assert_eq!(holder(&queue, 1), name("first"));
    }

    #[test]
    fn a_run_starts_beside_another_only_with_memory_to_spare() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let first = start(&queue, "first");
        let tight = wait(&queue, "second", Duration::ZERO, Memory::Tight);
        assert_eq!(
            tight.message(),
            format!("waiting for {} (memory is under pressure)", name("first"))
        );
        let unknown = wait(&queue, "third", Duration::ZERO, Memory::Unknown);
        assert_eq!(
            unknown.message(),
            format!(
                "waiting for {} (memory information is unavailable)",
                name("first")
            )
        );
        drop(first);
        // One of them now runs alone; the other cannot start beside it.
        let (sender, started) = mpsc::channel();
        for waiter in [tight, unknown] {
            let sender = sender.clone();
            thread::spawn(move || sender.send(waiter.turn()));
        }
        let alone = started.recv_timeout(TIMEOUT).expect("one turn");
        assert!(started.recv_timeout(Duration::from_millis(50)).is_err());
        drop(alone);
        drop(started.recv_timeout(TIMEOUT).expect("the other turn"));

        let _fourth = start(&queue, "fourth");
        let _fifth = wait(&queue, "fifth", Duration::ZERO, Memory::Spare).turn();
        assert_eq!(holder(&queue, 2), name("fifth"));
    }

    #[test]
    fn a_run_waits_while_another_is_still_starting() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let _first = start(&queue, "first");
        let waiter = wait(&queue, "second", FOREVER, Memory::Spare);
        assert_eq!(
            waiter.message(),
            format!(
                "waiting for {} (another run is still starting)",
                name("first")
            )
        );
        age(&queue, 1);
        let _second = waiter.reported_turn();
        assert_eq!(holder(&queue, 2), name("second"));
    }

    /// A sandboxed run cannot write its note, so nothing tells when it
    /// started; even one that has run for long keeps others from starting.
    #[test]
    fn no_run_starts_beside_one_without_a_note() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let first = start(&queue, "first");
        fs::write(queue.holder_path(Numbered(1)), "").expect("clear the note");
        let waiter = wait(&queue, "second", Duration::ZERO, Memory::Spare);
        assert_eq!(
            waiter.message(),
            "waiting for another build (another run did not record when it started)"
        );
        drop(first);
        let _second = waiter.reported_turn();
        assert_eq!(holder(&queue, 1), name("second"));
    }

    /// A note is only a file, so anything may be in it.
    #[test]
    fn a_note_that_cannot_be_read_counts_for_nothing() {
        let pid = process::id();
        let own = platform::incarnation(pid).expect("this process");
        assert!(Note::read(&format!("{pid} {own} 0\nname\n")).is_some());
        for broken in [
            String::new(),
            format!("{pid} {own} 0"),
            format!("{pid} {own}\nname\n"),
            format!("{pid} {own} soon\nname\n"),
            format!("{pid} {own} {}\nname\n", u64::MAX),
            format!("pid {pid} in /work: name\n"),
        ] {
            assert!(Note::read(&broken).is_none(), "{broken:?}");
        }
    }

    #[test]
    fn notes_replace_control_characters_in_the_name() {
        let name = "a\nb\rc\x1bd\t";
        let expected = "a b c d ";
        let contents = Note::write(name).expect("this process's note");
        let (writer, display) = contents.split_once('\n').expect("a writer line");
        assert_eq!(display, format!("{expected}\n"));
        assert_eq!(Note::read(&contents).expect("a new note").name, expected);

        let old = format!("{writer}\n{name}\n");
        assert_eq!(Note::read(&old).expect("an old note").name, expected);
    }

    /// A run that ended without clearing its note leaves it for a sandboxed
    /// run that takes the slot next and cannot write its own; the note
    /// neither names that run nor records its start. Nor does it when a
    /// later process has the pid of the run that wrote it.
    #[test]
    fn a_note_from_a_run_that_ended_counts_for_nothing() {
        let own = platform::incarnation(process::id()).expect("this process");
        let stale = [
            format!("{} {own} 0\npid 1 in /work: gone\n", ended_pid()),
            format!("{} another-{own} 0\npid 1 in /work: gone\n", process::id()),
        ];
        for stale in stale {
            let dir = queue_dir();
            let queue = queue(&dir, 2);
            let first = start(&queue, "first");
            fs::write(queue.holder_path(Numbered(1)), stale).expect("leave a stale note");
            let waiter = wait(&queue, "second", Duration::ZERO, Memory::Spare);
            assert_eq!(
                waiter.message(),
                "waiting for another build (another run did not record when it started)"
            );
            drop(first);
            let _second = waiter.reported_turn();
        }
    }

    #[test]
    fn a_full_queue_names_every_run() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let first = start(&queue, "first");
        let _second = wait(&queue, "second", Duration::ZERO, Memory::Spare).turn();

        let third = wait(&queue, "third", Duration::ZERO, Memory::Spare);
        assert_eq!(
            third.message(),
            format!("waiting for 2 runs: {}; {}", name("first"), name("second"))
        );
        drop(first);
        let _third = third.reported_turn();
        assert_eq!(holder(&queue, 1), name("third"));
    }

    #[test]
    fn a_queue_nobody_set_up_has_one_slot() {
        let dir = queue_dir();
        let queue = bare_queue(&dir);
        let first = start(&queue, "first");
        let waiter = wait(&queue, "second", Duration::ZERO, Memory::Spare);
        assert_eq!(waiter.message(), format!("waiting for {}", name("first")));
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
        drop(first);
        let _second = waiter.reported_turn();
    }

    #[test]
    fn setup_makes_the_slots_it_is_asked_for() {
        let dir = queue_dir();
        let queue = bare_queue(&dir);
        fs::create_dir(&queue.dir).expect("create the queue");
        fs::write(queue.lock_path(Numbered(3)), "").expect("leave a gap before slot 3");
        set_up(&queue, 4).expect("grow the queue");
        assert_eq!(
            files(&queue),
            ["1.lock", "2.lock", "3.lock", "4.lock", "gate.lock", "wait"]
        );

        let first = start(&queue, "first");
        drop(wait(&queue, "second", Duration::ZERO, Memory::Spare).turn());
        set_up(&queue, 1).expect("shrink the queue");
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
        assert_eq!(holder(&queue, 1), name("first"));
        drop(first);
    }

    /// Setup and a waiting run take the gate in turns; whichever comes
    /// first, the run never takes a slot that setup has removed.
    #[test]
    fn a_waiting_run_uses_only_the_slots_setup_leaves() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let first = start(&queue, "first");
        let waiter = wait(&queue, "second", FOREVER, Memory::Spare);
        waiter.until("(another run is still starting)");

        let ticket = queue.dir.join("wait/1.wait");
        let before = fs::read_to_string(&ticket).expect("registered before setup");
        // The waiting run keeps taking the gate, so setup may find it busy.
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match set_up(&queue, 1) {
                Err(error)
                    if error.to_string().ends_with("gate.lock; try again")
                        && Instant::now() < deadline => {}
                result => break result.expect("shrink the queue beside a waiting run"),
            }
        }
        age(&queue, 1);
        waiter.until(&format!("s for {}", name("first")));
        assert_eq!(fs::read_to_string(&ticket).unwrap(), before);
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
        drop(first);
        let _second = waiter.reported_turn();
        assert!(!ticket.exists());
        assert_eq!(holder(&queue, 1), name("second"));
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
    }

    /// The other order: the run takes the slot before setup looks.
    #[test]
    fn setup_finds_the_slot_a_waiting_run_took_meanwhile() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let _first = start(&queue, "first");
        let waiter = wait(&queue, "second", FOREVER, Memory::Spare);
        waiter.until("(another run is still starting)");
        age(&queue, 1);
        let second = waiter.reported_turn();

        let error = set_up(&queue, 1).expect_err("slot 2 is in use");
        assert!(error.to_string().starts_with("slot 2 is in use"), "{error}");
        assert_eq!(holder(&queue, 2), name("second"));
        drop(second);
    }

    #[test]
    fn setup_does_not_wait_for_a_busy_gate() {
        let dir = queue_dir();
        let queue = queue(&dir, 2);
        let gate = open_or_create(&queue.dir.join("gate.lock")).expect("open the gate");
        gate.lock().expect("hold the gate");
        let error = set_up(&queue, 1).expect_err("the gate is busy");
        assert!(
            error.to_string().ends_with("gate.lock; try again"),
            "{error}"
        );
        assert!(queue.lock_path(Numbered(2)).exists());
    }

    /// A slot left behind would keep letting a second run go.
    #[test]
    fn setup_changes_nothing_while_a_slot_it_would_remove_is_in_use() {
        let dir = queue_dir();
        let queue = queue(&dir, 3);
        let _first = start(&queue, "first");
        let second = wait(&queue, "second", Duration::ZERO, Memory::Spare).turn();
        let before = files(&queue);

        let error = set_up(&queue, 1).expect_err("slot 2 is in use");
        assert_eq!(
            error.to_string(),
            "slot 2 is in use, so nothing was changed; try again when its run has ended"
        );
        assert_eq!(files(&queue), before);
        drop(second);
        set_up(&queue, 1).expect("shrink the queue");
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
    }

    #[test]
    fn status_tells_what_a_new_run_would_find() {
        let dir = queue_dir();
        let queue = bare_queue(&dir);
        let at = format!("queue: {}", queue.dir.display());
        let report = |memory| {
            queue
                .report(Duration::ZERO, memory, || panic!("no side slot"), false)
                .expect("a report")
        };
        assert_eq!(
            report(Memory::Unknown),
            format!(
                "{at}\nmemory: unavailable\n\
                 a new run would start if it can create the queue's files; \
                 where it cannot, run `cargo-queue --setup` outside the sandbox first"
            )
        );
        assert!(!queue.dir.exists(), "status creates nothing");

        set_up(&queue, 2).expect("set up the queue");
        assert_eq!(
            report(Memory::Tight),
            format!(
                "{at}\nslot 1: free\nslot 2: free\nmemory: under pressure\n\
                 a new run would start"
            )
        );

        let first = start(&queue, "first");
        age(&queue, 1);
        let held = format!("slot 1: {} (held for ", name("first"));
        let tight = report(Memory::Tight);
        let lines: Vec<_> = tight.lines().collect();
        assert!(lines[1].starts_with(&held), "{tight}");
        assert_eq!(
            lines[2..],
            [
                "slot 2: free",
                "memory: under pressure",
                "a new run would wait (memory is under pressure)"
            ]
        );
        assert!(report(Memory::Spare).ends_with("memory: to spare\na new run would start"));
        let before = files(&queue);
        // The run that follows finds what status told, and status left
        // nothing behind to stand in its way.
        let second = wait(&queue, "second", Duration::ZERO, Memory::Spare).turn();
        assert_eq!(
            before,
            ["1.holder", "1.lock", "2.lock", "gate.lock", "wait"]
        );
        assert!(report(Memory::Spare).ends_with("a new run would wait for a free slot"));
        // Inside a queued command the same queue is shown, but a run
        // started there does not wait for it.
        let inside = queue
            .report(
                Duration::ZERO,
                Memory::Spare,
                || panic!("no side slot"),
                true,
            )
            .expect("a report");
        assert_eq!(inside.lines().count(), 5, "{inside}");
        assert!(
            inside.ends_with(
                "memory: to spare\n\
                 a run started here would start at once (inside a queued command)"
            ),
            "{inside}"
        );

        fs::write(queue.holder_path(Numbered(2)), "").expect("clear the note");
        drop(first);
        assert!(report(Memory::Spare).ends_with(
            "slot 1: free\nslot 2: in use by a run that left no note\nmemory: to spare\n\
                 a new run would wait (another run did not record when it started)"
        ));
        drop(second);
    }

    #[test]
    fn a_record_line_lists_the_run_in_tab_separated_fields() {
        let line = record_line(
            UNIX_EPOCH + Duration::from_millis(1_796_968_840_123),
            Duration::from_millis(187_260),
            Duration::from_millis(5_540),
            0,
            "/home/me/b",
            "cargo build --release -j 1",
        );
        assert_eq!(
            line,
            format!(
                "1796968840.123\t187.260\t5.540\t0\t{}\t/home/me/b\tcargo build --release -j 1\n",
                process::id()
            )
        );
    }

    #[test]
    fn runs_are_recorded_only_in_a_log_the_user_keeps() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let unrecorded = start(&queue, "first");
        unrecorded.record(0, "/work", "first");
        assert_eq!(files(&queue), ["1.holder", "1.lock", "gate.lock", "wait"]);
        drop(unrecorded);

        let log = queue.dir.join("runs.log");
        fs::write(&log, "kept\n").expect("start the log");
        let recorded = start(&queue, "second");
        // Control characters would break the line and its fields.
        recorded.record(101, "/a\tb", "cargo test\nx");
        drop(recorded);
        let contents = fs::read_to_string(&log).expect("read the log");
        let lines: Vec<_> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "{contents}");
        assert_eq!(lines[0], "kept");
        let fields: Vec<_> = lines[1].split('\t').collect();
        assert_eq!(fields.len(), 7, "{contents}");
        let queued: f64 = fields[0].parse().expect("when the run joined the queue");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("a time after the epoch")
            .as_secs_f64();
        assert!(
            (-1.0..TIMEOUT.as_secs_f64()).contains(&(now - queued)),
            "{queued}"
        );
        for seconds in &fields[1..3] {
            let seconds: f64 = seconds.parse().expect("a number of seconds");
            assert!((0.0..TIMEOUT.as_secs_f64()).contains(&seconds), "{seconds}");
        }
        let pid = process::id().to_string();
        assert_eq!(fields[3..], ["101", pid.as_str(), "/a b", "cargo test x"]);
    }

    #[test]
    fn starting_the_log_keeps_a_record_already_there() {
        let dir = queue_dir();
        let queue = bare_queue(&dir);
        let log = queue.start_log().expect("start the log");
        assert_eq!(log, queue.dir.join("runs.log"));
        assert_eq!(files(&queue), ["runs.log"]);

        let run = start(&queue, "first");
        run.record(0, "/work", "first");
        drop(run);
        let recorded = fs::read_to_string(&log).expect("read the log");
        assert_eq!(recorded.lines().count(), 1, "{recorded}");
        assert_eq!(queue.start_log().expect("start it again"), log);
        assert_eq!(fs::read_to_string(&log).expect("read the log"), recorded);
    }

    #[test]
    fn only_a_regular_file_is_a_log() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let log = queue.dir.join("runs.log");
        fs::create_dir(&log).expect("put a directory in the log's place");
        let run = start(&queue, "first");
        run.record(0, "/work", "first");
        drop(run);
        let error = queue.start_log().expect_err("a directory is no log");
        assert_eq!(
            error.to_string(),
            format!("{} is not a regular file", log.display())
        );
    }

    #[test]
    fn a_mistaken_path_is_not_blamed_on_a_sandbox() {
        let dir = queue_dir();
        // A file where the queue directory would go, so nothing can be
        // created below it on any system.
        fs::write(dir.path().join("queue"), "").expect("block the queue directory");
        let queue = bare_queue(&dir);
        let error = queue.start_log().expect_err("no directory, no log");
        let message = error.to_string();
        let log = queue.dir.join("runs.log");
        assert!(
            message.starts_with(&format!("cannot create {} (", log.display())),
            "{message}"
        );
        assert!(message.ends_with(')'), "{message}");
    }

    #[test]
    fn status_does_not_guess_while_the_gate_is_busy() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let gate = open_or_create(&queue.dir.join("gate.lock")).expect("open the gate");
        gate.lock().expect("hold the gate");
        assert_eq!(
            queue
                .report(
                    Duration::ZERO,
                    Memory::Spare,
                    || panic!("no side slot"),
                    false
                )
                .expect("a report"),
            format!(
                "queue: {}\nmemory: to spare\n\
                 a new run cannot be judged now: another run holds gate.lock",
                queue.dir.display()
            )
        );
    }

    #[test]
    fn elapsed_time_reads_in_its_largest_units() {
        let cases = [
            (0, "0s"),
            (59, "59s"),
            (192, "3m12s"),
            (3600, "1h00m"),
            (7500, "2h05m"),
        ];
        for (seconds, shown) in cases {
            assert_eq!(elapsed(Duration::from_secs(seconds)), shown);
        }
    }

    /// A run stopped while it decides keeps the gate; the others still say
    /// whom they wait for.
    #[test]
    fn a_busy_gate_does_not_silence_waiting_runs() {
        let dir = queue_dir();
        let queue = queue(&dir, 1);
        let first = start(&queue, "first");
        let gate = open_or_create(&queue.dir.join("gate.lock")).expect("open the gate");
        gate.lock().expect("hold the gate");

        let waiter = wait(&queue, "second", Duration::ZERO, Memory::Spare);
        assert_eq!(waiter.message(), format!("waiting for {}", name("first")));
        waiter.until(&format!("s for {}", name("first")));
        drop(first);
        waiter.until("s for another build");
        drop(gate);
        let _second = waiter.reported_turn();
    }
}
