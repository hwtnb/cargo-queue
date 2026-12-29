//! A place in the queue, for runs that can write one. The gate protects
//! registration and removal. Tickets stay unlocked so Windows readers can
//! see the notes.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use super::{Note, Queue, Reason, elapsed};
use crate::platform;

/// One run's place across polls, even if a sandbox prevents registration.
pub(super) struct Ticket<'a> {
    queue: &'a Queue,
    registered: Option<(u64, String)>,
    /// Without a ticket, remember who was already waiting. An empty
    /// snapshot matters too: nobody arriving later should take priority.
    yield_to: Option<BTreeMap<u64, String>>,
    pub(super) stalled_head: Option<(u64, Instant)>,
}

impl<'a> Ticket<'a> {
    pub(super) fn new(queue: &'a Queue) -> Self {
        Self {
            queue,
            registered: None,
            yield_to: None,
            stalled_head: None,
        }
    }

    pub(super) fn join(&mut self, tickets: Tickets, name: &str) {
        if self.registered.is_some() || tickets.unavailable {
            return;
        }
        self.registered = self.register(tickets.last, name);
        if self.registered.is_some() {
            self.yield_to = None;
        } else if self.yield_to.is_none() {
            self.yield_to = Some(
                tickets
                    .live
                    .into_iter()
                    .map(|(seq, (contents, _))| (seq, contents))
                    .collect(),
            );
        }
    }

    fn register(&self, last: u64, name: &str) -> Option<(u64, String)> {
        let seq = last.checked_add(1)?;
        let contents = Note::write(name)?;
        let dir = self.queue.dir.join("wait");
        fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{seq}.wait"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        platform::owner_only(&mut options);
        let mut file = options.open(&path).ok()?;
        if file.write_all(contents.as_bytes()).is_err() {
            drop(file);
            let _ = fs::remove_file(path);
            return None;
        }
        Some((seq, contents))
    }

    fn yields_to(&self, seq: u64, contents: &str) -> bool {
        if let Some((own, _)) = self.registered {
            seq < own
        } else if let Some(earlier) = &self.yield_to {
            earlier
                .get(&seq)
                .is_some_and(|original| original == contents)
        } else {
            true
        }
    }

    /// Called under the gate before releasing the next waiter. Numbers can
    /// be reused, so never unlink a replacement for a missing ticket.
    pub(super) fn leave(&mut self) {
        if let Some((seq, contents)) = self.registered.take() {
            let path = self.queue.dir.join("wait").join(format!("{seq}.wait"));
            if read_ticket(&path).is_ok_and(|found| found == contents) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        // An error ended the wait. If the gate stays busy, the next run
        // can discard the note once this process exits.
        if self.registered.is_some()
            && let Ok(Some(_gate)) = self.queue.enter_gate()
        {
            self.leave();
        }
    }
}

#[derive(Default)]
pub(super) struct Tickets {
    last: u64,
    live: BTreeMap<u64, (String, Note)>,
    unavailable: bool,
}

impl Tickets {
    /// Scan while holding the gate. Only a real run may clean up. Missing
    /// directories are normal on queues set up by earlier versions.
    pub(super) fn read(queue: &Queue, ticket: Option<&mut Ticket<'_>>) -> Self {
        let mut tickets = Self::default();
        let entries = match fs::read_dir(queue.dir.join("wait")) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() == io::ErrorKind::NotFound {
                    if let Some(ticket) = ticket {
                        ticket.registered = None;
                    }
                } else {
                    tickets.unavailable = true;
                }
                return tickets;
            }
        };
        // A ticket can disappear between polls. If its number has since
        // been reused, join at the back like any other unregistered run.
        let registered = ticket.as_ref().and_then(|t| t.registered.as_ref());
        let mut found = false;
        for entry in entries {
            let Ok(entry) = entry else {
                tickets.unavailable = true;
                continue;
            };
            let name = entry.file_name();
            let Some(seq) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".wait"))
                .and_then(|number| number.parse::<u64>().ok())
                .filter(|&seq| seq > 0 && name == format!("{seq}.wait").as_str())
            else {
                continue;
            };
            tickets.last = tickets.last.max(seq);
            let path = entry.path();
            match read_ticket(&path) {
                Ok(contents) => {
                    if let Some(note) = Note::read(&contents) {
                        found |= registered
                            .is_some_and(|(number, own)| seq == *number && &contents == own);
                        tickets.live.insert(seq, (contents, note));
                        continue;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {}
                Err(_) => {
                    // A read failure proves neither death nor replacement.
                    // Keep our place too, or we could register a second time.
                    found |= registered.is_some_and(|(number, _)| seq == *number);
                    continue;
                }
            }
            if ticket.is_some() {
                let _ = fs::remove_file(path);
            }
        }
        if !found
            && !tickets.unavailable
            && let Some(ticket) = ticket
        {
            ticket.registered = None;
        }
        tickets
    }

    /// A new run (including the one judged by --status) yields even to a
    /// very old note. Only its own observations can establish a stall.
    pub(super) fn earlier(
        &self,
        ticket: Option<&mut Ticket<'_>>,
        grace: Duration,
    ) -> Option<Reason> {
        let mut earlier = self.live.iter().filter_map(|(&seq, (contents, note))| {
            ticket
                .as_ref()
                .is_none_or(|run| run.yields_to(seq, contents))
                .then_some((seq, note))
        });
        let (seq, head) = earlier.next()?;
        let ahead = 1 + earlier.count();
        if let Some(ticket) = ticket {
            match ticket.stalled_head {
                Some((first, since)) if first == seq => {
                    // Give each earlier waiter a chance before skipping it.
                    let delay = grace.saturating_mul(u32::try_from(ahead).unwrap_or(u32::MAX));
                    if since.elapsed() >= delay {
                        return None;
                    }
                }
                _ => ticket.stalled_head = Some((seq, Instant::now())),
            }
        }
        Some(Reason::Earlier {
            name: head.name.clone(),
            count: ahead,
        })
    }

    pub(super) fn line(&self, now: SystemTime) -> Option<String> {
        if self.unavailable {
            return Some("waiting: unavailable".to_owned());
        }
        let (_, (_, head)) = self.live.first_key_value()?;
        let name = &head.name;
        let waited = now.duration_since(head.started).ok().map(elapsed);
        Some(match (self.live.len(), waited) {
            (1, Some(time)) => format!("waiting: 1 run, for {time}: {name}"),
            (1, None) => format!("waiting: 1 run: {name}"),
            (n, Some(time)) => format!("waiting: {n} runs, the first for {time}: {name}"),
            (n, None) => format!("waiting: {n} runs, the first: {name}"),
        })
    }
}

fn read_ticket(path: &Path) -> io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    platform::without_waiting(&mut options);
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(super::not_a_regular_file(path));
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}
