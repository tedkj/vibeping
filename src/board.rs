//! The board: every host of the list, its schedule and its numbers, shared between the engine's
//! one worker thread and the window. The schedule probes each host once per interval with the
//! start offsets spread evenly across it; at most `MAX_IN_FLIGHT` requests are out at once (a
//! probe that would exceed it waits and is counted late, one that is still waiting when the next
//! comes due is skipped: neither is ever counted lost, and no backlog grows). Results are taken
//! in the order the probes were sent, whatever order they end in.
//!
//! The prober is a trait: the real one is `icmp::Icmp` (asynchronous, APCs), the tests use
//! `FakeNet`, a scripted network on a clock they move by hand.

use crate::clock::{Clock, FakeClock};
use crate::hosts::{Entry, Family, Target, Unresolved};
use crate::stats::{Change, Loss, State, Stats};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Requests out at once, in total.
pub const MAX_IN_FLIGHT: usize = 256;
/// Probes per second at most: 100 hosts at the fastest interval.
pub const MAX_RATE: u32 = 500;
/// Echo payload: Windows ping's size.
pub const PAYLOAD: u16 = 32;
/// The intervals the window offers.
pub const INTERVALS_MS: [u32; 6] = [200, 500, 1000, 2000, 5000, 10_000];

// The largest board at the fastest interval stays within MAX_RATE: each host is probed once per
// interval, so raising MAX_HOSTS or adding a faster interval stops the build here instead.
const _: () = {
    let mut fastest = INTERVALS_MS[0];
    let mut i = 1;
    while i < INTERVALS_MS.len() {
        if INTERVALS_MS[i] < fastest {
            fastest = INTERVALS_MS[i];
        }
        i += 1;
    }
    let per_second = (crate::hosts::MAX_HOSTS as u64 * 1000).div_ceil(fastest as u64);
    assert!(per_second <= MAX_RATE as u64, "the largest board at the fastest interval would exceed MAX_RATE");
};
/// A probe that ends this much later than a sleep of the computer started is not counted.
const SLEEP_GRACE_MS: u64 = 1000;
/// A sleep shorter than this goes unremarked (a laptop's lid closed and opened at once still is).
const SLEEP_NOTE_MS: u64 = 2000;
/// A probe that has not ended this long after its own timeout never will: Windows gave no
/// completion. It ends uncounted, so its host's later results are not held for good.
/// Generous: a completion the engine's thread has not collected yet (a stalled machine) is no
/// reason to say Windows gave none.
const NO_END_GRACE_MS: u64 = 5000;

/// How long a probe may take: 2 s, or four intervals when that is longer, at most 10 s.
pub fn timeout_ms(interval_ms: u32) -> u32 {
    (interval_ms.saturating_mul(4)).clamp(2000, 10_000)
}

/// Which probe a result belongs to: the run (a Start), the host and its probe number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Tag {
    pub run: u32,
    pub host: u32,
    pub seq: u32,
}

/// A probe that ended: its round trip in microseconds (QPC, send to completion) or why not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Done {
    pub tag: Tag,
    pub result: Result<u32, Loss>,
}

/// Wakes the engine's alertable wait (Stop, a new interval): an event the real prober waits on.
pub struct Waker {
    event: isize,
}

impl Waker {
    pub fn new() -> Waker {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: an unnamed auto-reset event, closed in Drop.
        let h = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        Waker { event: h as isize }
    }
    pub fn handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.event as _
    }
    pub fn wake(&self) {
        // SAFETY: our own event (a null one if creation failed: SetEvent then just fails).
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.handle()) };
    }
}

impl Default for Waker {
    fn default() -> Self {
        Waker::new()
    }
}

impl Drop for Waker {
    fn drop(&mut self) {
        if self.event != 0 {
            // SAFETY: created in `new`, closed once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle()) };
        }
    }
}

/// Sends echo requests and hands back the ones that ended. Lives on the engine's thread.
pub trait Prober: Send {
    /// Send one probe. `Err`: it ended at once (it never left this computer); nothing is in
    /// flight for it then.
    fn send(&mut self, tag: Tag, to: Target, timeout_ms: u32) -> Result<(), Loss>;
    /// Wait up to `ms` (alertably), returning early when probes end or the waker is set.
    fn wait(&mut self, ms: u64) -> Vec<Done>;
    fn in_flight(&self) -> usize;
    /// Stop: wait for every request still out (at most `ms`) before anything is freed.
    fn drain(&mut self, ms: u64);
    /// The families whose ICMP handle could not be made since last asked, `(ipv6, Win32 error)`,
    /// each told once: their sends fail at once from then on with `icmp::NO_HANDLE`. Asked
    /// after each round of sends; the board stops the run only when none of its hosts can be
    /// probed.
    fn no_handle(&mut self) -> Vec<(bool, u32)> {
        Vec::new()
    }
}

/// Makes probers. `Icmp` for real, `FakeNet` for tests.
pub trait Network: Send + Sync {
    fn prober(&self, waker: Arc<Waker>) -> Result<Box<dyn Prober>, String>;
}

/// One line of the log as the board tells it; the controller adds the names.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// Monotonic ms (orders the log, measures durations).
    pub at_ms: u64,
    /// Wall clock ms (what the log's time column says).
    pub wall_ms: i64,
    pub host: Option<usize>,
    pub kind: NoteKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NoteKind {
    Started { hosts: usize, interval_ms: u32 },
    Stopped,
    Interval(u32),
    Down(Loss),
    Up { outage_ms: u64, rtt_us: u32 },
    Lost { n: u32, reason: Loss },
    AddressChanged { from: Target, to: Target },
    /// A name that had no address now has one.
    Resolved(Target),
    /// Re-resolve could not give an address; the old one, if any, is still pinged.
    ResolveFailed { why: Unresolved, keeps: Option<Target> },
    Slept(u64),
    MarkStart,
    /// One host's numbers at a mark: state, median, loss over the last 100.
    Snapshot { state: State, median_us: Option<u32>, loss: Option<f64>, outages: Option<(u32, u64)> },
    MarkEnd { window_ms: u64, outages: u32, total_ms: u64 },
    /// The engine could not start (no ICMP handle).
    Fatal(String),
    /// A probe never ended (Windows gave no completion): not counted. Once per run.
    NoEnd,
}

/// One probe as it was counted, with the change it made (the command line's report and its
/// samples file: `Board::tap`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Probe {
    pub host: usize,
    /// The address it was sent to (a re-resolve may have changed the host's since).
    pub to: Target,
    pub at_ms: u64,
    pub wall_ms: i64,
    pub result: Result<u32, Loss>,
    pub change: Option<Change>,
}

/// A probe out, waiting for its end or for an earlier one of its host.
#[derive(Clone, Copy, Debug)]
struct Pending {
    to: Target,
    at_ms: u64,
    wall_ms: i64,
    asleep_ms: u64,
    /// Its own timeout (a new interval changes the board's, not the one it was sent with).
    timeout_ms: u32,
    /// It waited for a slot and was counted late for it.
    late: bool,
    /// The second try of a send Windows refused (IP_NO_RESOURCES): refused again, it is a loss.
    retry: bool,
    result: Option<Option<Result<u32, Loss>>>,
}

#[derive(Clone, Debug)]
pub struct Host {
    pub entry: Entry,
    pub target: Option<Target>,
    /// Why there is no target (a name that gave no address).
    pub unresolved: Option<Unresolved>,
    /// A lookup of its name is under way.
    pub resolving: bool,
    pub stats: Stats,
    /// Bumped on every change the window may show.
    pub version: u64,
    next_due: u64,
    queued: bool,
    held: bool,
    /// Its next send is the one try again of a refused send.
    retry: bool,
    next_seq: u32,
    next_commit: u32,
    pending: BTreeMap<u32, Pending>,
    /// Probes still out when the board stopped, dropped uncounted.
    pub still_out: u64,
    /// Probes answered but dropped uncounted then: an earlier one was still out.
    pub answered_uncounted: u64,
}

impl Host {
    fn new(entry: Entry) -> Host {
        Host {
            target: entry.literal,
            entry,
            unresolved: None,
            resolving: false,
            stats: Stats::default(),
            version: 1,
            next_due: 0,
            queued: false,
            held: false,
            retry: false,
            next_seq: 0,
            next_commit: 0,
            pending: BTreeMap::new(),
            still_out: 0,
            answered_uncounted: 0,
        }
    }

    /// Its state, the board's part included (no address yet, never probed).
    pub fn state(&self) -> State {
        if self.target.is_none() {
            return State::Unresolved;
        }
        self.stats.state()
    }
}

pub struct Board {
    pub hosts: Vec<Host>,
    pub family: Family,
    pub interval_ms: u32,
    pub timeout_ms: u32,
    pub running: bool,
    /// Bumped by every Start: results of an earlier run do nothing.
    pub run: u32,
    pub started_ms: u64,
    pub started_wall: i64,
    pub stopped_ms: Option<u64>,
    /// The change window's start (monotonic ms), between Mark start and Mark end.
    pub mark: Option<u64>,
    pub mark_wall: i64,
    pub in_flight: usize,
    pub cap: usize,
    queue: VecDeque<usize>,
    /// Log lines not yet taken by the window.
    pub notes: Vec<Note>,
    last_asleep: Option<u64>,
    /// Counted losses that never left this computer, and the latest such reason.
    pub local_failures: u64,
    /// The newest such status and whether its host is IPv6 (the words differ).
    pub local_reason: Option<(u32, bool)>,
    /// A probe of this run never ended and that was logged (once per run).
    no_end_told: bool,
    /// Per family (IPv4, IPv6): the Win32 error its ICMP handle could not be made with, this run.
    pub no_handle: [Option<u32>; 2],
    /// Bumped on every change.
    pub version: u64,
    /// Every counted probe, in the order counted, while some reader takes them (the command line;
    /// the window keeps it None: its numbers are the hosts' own).
    pub tap: Option<Vec<Probe>>,
}

impl Board {
    pub fn new(entries: Vec<Entry>, family: Family, interval_ms: u32) -> Board {
        Board {
            hosts: entries.into_iter().map(Host::new).collect(),
            family,
            interval_ms,
            timeout_ms: timeout_ms(interval_ms),
            running: false,
            run: 0,
            started_ms: 0,
            started_wall: 0,
            stopped_ms: None,
            mark: None,
            mark_wall: 0,
            in_flight: 0,
            cap: MAX_IN_FLIGHT,
            queue: VecDeque::new(),
            notes: Vec::new(),
            last_asleep: None,
            local_failures: 0,
            local_reason: None,
            no_end_told: false,
            no_handle: [None; 2],
            version: 1,
            tap: None,
        }
    }

    fn note(&mut self, at_ms: u64, wall_ms: i64, host: Option<usize>, kind: NoteKind) {
        self.notes.push(Note { at_ms, wall_ms, host, kind });
        self.version += 1;
    }

    fn touch(&mut self, i: usize) {
        self.hosts[i].version += 1;
        self.version += 1;
    }

    /// Spread the hosts' first probes evenly across one interval from `now`.
    fn schedule(&mut self, now: u64) {
        let n = self.hosts.len().max(1) as u64;
        let iv = self.interval_ms as u64;
        for (k, h) in self.hosts.iter_mut().enumerate() {
            h.next_due = now + k as u64 * iv / n;
        }
    }

    /// A new run: every host's numbers start over (the log goes on).
    pub fn start(&mut self, now: u64, wall: i64) {
        self.run += 1;
        self.running = true;
        self.started_ms = now;
        self.started_wall = wall;
        self.stopped_ms = None;
        self.last_asleep = None; // a sleep before this run is not one in it
        self.mark = None;
        self.in_flight = 0;
        self.queue.clear();
        self.local_failures = 0;
        self.local_reason = None;
        self.no_end_told = false;
        self.no_handle = [None; 2];
        for h in &mut self.hosts {
            h.stats = Stats::default();
            h.stats.count_from(now, false);
            h.queued = false;
            h.held = false;
            h.retry = false;
            h.next_seq = 0;
            h.next_commit = 0;
            h.pending.clear();
            h.still_out = 0;
            h.answered_uncounted = 0;
            h.version += 1;
        }
        self.schedule(now);
        let (hosts, interval_ms) = (self.hosts.len(), self.interval_ms);
        self.note(now, wall, None, NoteKind::Started { hosts, interval_ms });
    }

    /// Stop measuring: probes still out end uncounted (neither lost nor answered), and a
    /// change window still open ends here.
    pub fn stop(&mut self, now: u64, wall: i64) {
        if !self.running {
            return;
        }
        if self.mark.is_some() {
            self.mark_end(now, wall);
        }
        self.running = false;
        self.stopped_ms = Some(now);
        self.queue.clear();
        self.in_flight = 0;
        for h in &mut self.hosts {
            h.still_out = h.pending.values().filter(|p| p.result.is_none()).count() as u64;
            h.answered_uncounted = h.pending.values().filter(|p| matches!(p.result, Some(Some(Ok(_))))).count() as u64;
            h.pending.clear();
            h.queued = false;
            h.held = false;
            h.retry = false;
            h.version += 1;
        }
        self.note(now, wall, None, NoteKind::Stopped);
    }

    /// A new interval: the schedule starts over from now, the numbers go on.
    pub fn set_interval(&mut self, interval_ms: u32, now: u64, wall: i64) {
        if interval_ms == self.interval_ms {
            return;
        }
        self.interval_ms = interval_ms;
        self.timeout_ms = timeout_ms(interval_ms);
        if self.running {
            self.schedule(now);
            self.note(now, wall, None, NoteKind::Interval(interval_ms));
        }
        self.version += 1;
    }

    /// The computer slept since the last look: said once; probes that were out then end
    /// uncounted (`ended`), and the schedule picks up from now without a backlog (`due`).
    pub fn check_sleep(&mut self, asleep_ms: u64, now: u64, wall: i64) {
        let last = *self.last_asleep.get_or_insert(asleep_ms);
        if asleep_ms > last + SLEEP_NOTE_MS && self.running {
            self.note(now, wall, None, NoteKind::Slept(asleep_ms - last));
            for h in &mut self.hosts {
                h.stats.slept(now, asleep_ms - last);
            }
        }
        self.last_asleep = Some(asleep_ms);
    }

    /// The probes to send now, in the order they came due. Each host is probed once per
    /// interval; a host still waiting for a slot when its next probe comes due skips the older
    /// one. Increments the in-flight count for each (the caller sends them all).
    pub fn due(&mut self, now: u64, wall: i64, asleep_ms: u64) -> Vec<(Tag, Target, u32)> {
        if !self.running {
            return Vec::new();
        }
        self.end_the_never_ending(now, wall, asleep_ms);
        let iv = self.interval_ms.max(1) as u64;
        for i in 0..self.hosts.len() {
            let h = &mut self.hosts[i];
            if h.target.is_none() || h.next_due > now {
                continue;
            }
            if h.queued {
                h.stats.skipped += 1; // the older probe never went out: not lost
                h.held = true;
            } else {
                h.queued = true;
                h.held = false;
                self.queue.push_back(i);
            }
            h.next_due += iv;
            if h.next_due <= now {
                // Far behind (a sleep, a stalled machine): pick up the phase from now, no backlog.
                h.next_due += (now - h.next_due) / iv * iv + iv;
            }
        }
        let mut out = Vec::new();
        while self.in_flight < self.cap {
            let Some(i) = self.queue.pop_front() else { break };
            let run = self.run;
            let h = &mut self.hosts[i];
            h.queued = false;
            let retry = std::mem::take(&mut h.retry);
            let Some(to) = h.target else { continue };
            let late = h.held;
            if late {
                h.stats.late += 1;
                h.held = false;
            }
            let seq = h.next_seq;
            h.next_seq += 1;
            h.pending.insert(seq, Pending { to, at_ms: now, wall_ms: wall, asleep_ms, timeout_ms: self.timeout_ms, late, retry, result: None });
            self.in_flight += 1;
            out.push((Tag { run, host: i as u32, seq }, to, self.timeout_ms));
        }
        // Whoever is still queued waits for a slot: late when it goes.
        for &i in &self.queue {
            self.hosts[i].held = true;
        }
        out
    }

    /// A probe ended. Results are committed in each host's send order; a probe that was out
    /// while the computer slept ends uncounted.
    pub fn ended(&mut self, d: Done, asleep_ms: u64) {
        if d.tag.run != self.run || !self.running {
            return;
        }
        let i = d.tag.host as usize;
        let Some(h) = self.hosts.get_mut(i) else { return };
        let Some(p) = h.pending.get_mut(&d.tag.seq) else { return };
        if p.result.is_some() {
            return;
        }
        self.in_flight = self.in_flight.saturating_sub(1);
        let slept = asleep_ms > p.asleep_ms + SLEEP_GRACE_MS;
        p.result = Some(if slept { None } else { Some(d.result) });
        self.commit(i);
    }

    /// The probes that ended, taken in; then the count of requests out is the prober's own
    /// (`out`): a probe the board ended without its completion keeps its
    /// slot until that comes, if ever, and a late one gives it back.
    pub fn take_ended(&mut self, done: Vec<Done>, asleep_ms: u64, out: usize) {
        for d in done {
            self.ended(d, asleep_ms);
        }
        if self.running {
            self.in_flight = out;
        }
    }

    /// A send refused with IP_NO_RESOURCES (no slot, or Windows itself short): it
    /// never went out, so it is undone (not a loss) and its host waits at the head of the queue
    /// for the next round, late for it. Once only: a retry refused again is a loss with its
    /// reason (`false`, the caller ends it). False too when it is not the host's newest probe
    /// (nothing is undone then).
    pub fn refused(&mut self, tag: Tag) -> bool {
        if tag.run != self.run || !self.running {
            return false;
        }
        let i = tag.host as usize;
        let Some(h) = self.hosts.get_mut(i) else { return false };
        if h.next_seq != tag.seq.wrapping_add(1) || h.pending.get(&tag.seq).is_none_or(|p| p.result.is_some() || p.retry) {
            return false;
        }
        let p = h.pending.remove(&tag.seq).unwrap();
        h.next_seq = tag.seq;
        if p.late {
            h.stats.late -= 1; // counted again when it goes
        }
        self.in_flight = self.in_flight.saturating_sub(1);
        h.retry = true;
        if !h.queued {
            h.queued = true;
            h.held = true;
            self.queue.push_front(i);
        }
        true
    }

    /// Probes out longer than their timeout and `NO_END_GRACE_MS` end uncounted: Windows gave no
    /// completion, and without an end every later result of the host would wait for good. The
    /// slot stays taken: the prober keeps its buffer, the API may still write it, and
    /// `pump` takes the count of requests out from the prober, so a late completion frees it. One
    /// log line per run; one out across a sleep ends as the sleep rule says, without it.
    fn end_the_never_ending(&mut self, now: u64, wall: i64, asleep_ms: u64) {
        for i in 0..self.hosts.len() {
            let mut ended = 0;
            let mut tell = false;
            for p in self.hosts[i].pending.values_mut() {
                if p.result.is_none() && now >= p.at_ms + p.timeout_ms as u64 + NO_END_GRACE_MS {
                    p.result = Some(None);
                    ended += 1;
                    tell |= asleep_ms <= p.asleep_ms + SLEEP_GRACE_MS;
                }
            }
            if ended == 0 {
                continue;
            }
            if tell && !self.no_end_told {
                self.no_end_told = true;
                self.note(now, wall, Some(i), NoteKind::NoEnd);
            }
            self.commit(i);
        }
    }

    /// Host `i`'s results that are complete, committed in send order.
    fn commit(&mut self, i: usize) {
        let mut changes = Vec::new();
        let h = &mut self.hosts[i];
        let tap = &mut self.tap;
        while let Some(p) = h.pending.get(&h.next_commit).copied() {
            let Some(r) = p.result else { break };
            h.pending.remove(&h.next_commit);
            h.next_commit += 1;
            if let Some(r) = r {
                // A result waiting for an earlier probe can still be discarded at stop.
                if let Err(Loss::Local(st)) = r {
                    self.local_failures += 1;
                    self.local_reason = Some((st, p.to.ip.is_ipv6()));
                }
                let change = h.stats.record(p.at_ms, p.wall_ms, r);
                if let Some(t) = tap.as_mut() {
                    t.push(Probe { host: i, to: p.to, at_ms: p.at_ms, wall_ms: p.wall_ms, result: r, change });
                }
                changes.extend(change);
            }
        }
        self.touch(i);
        for c in changes {
            let (at, wall, kind) = match c {
                Change::Down { at_ms, wall_ms, reason } => (at_ms, wall_ms, NoteKind::Down(reason)),
                Change::Up { at_ms, wall_ms, outage_ms, rtt_us } => (at_ms, wall_ms, NoteKind::Up { outage_ms, rtt_us }),
                Change::Lost { n, at_ms, wall_ms, reason } => (at_ms, wall_ms, NoteKind::Lost { n, reason }),
            };
            self.note(at, wall, Some(i), kind);
        }
    }

    /// When the engine must look again: the next probe due (it also wakes when probes end).
    pub fn next_wake(&self, now: u64) -> u64 {
        if !self.running {
            return now + 1000;
        }
        let next = self.hosts.iter().filter(|h| h.target.is_some()).map(|h| h.next_due).min().unwrap_or(now + 1000);
        next.max(now)
    }

    /// A lookup's answer for host `i` (`rerun`: Re-resolve, which reports what changed).
    pub fn resolved(&mut self, i: usize, r: Result<Target, Unresolved>, rerun: bool, now: u64, wall: i64) {
        let Some(h) = self.hosts.get_mut(i) else { return };
        h.resolving = false;
        let old = h.target;
        match r {
            Ok(t) => {
                h.unresolved = None;
                h.target = Some(t);
                if old.is_none() && self.running {
                    // It joins the schedule now (the others keep theirs).
                    h.next_due = now;
                }
                match old {
                    Some(o) if o != t => self.note(now, wall, Some(i), NoteKind::AddressChanged { from: o, to: t }),
                    None if rerun => self.note(now, wall, Some(i), NoteKind::Resolved(t)),
                    _ => {}
                }
            }
            Err(why) => {
                // A failed lookup never drops an address that worked: a DNS hiccup must not
                // stop the watching. Without one, the tile says why.
                if old.is_none() {
                    h.unresolved = Some(why.clone());
                }
                if rerun {
                    self.note(now, wall, Some(i), NoteKind::ResolveFailed { why, keeps: old });
                }
            }
        }
        self.touch(i);
    }

    /// Mark start of change window: one line, then each host's baseline line; the baselines
    /// start over from the replies before now.
    pub fn mark_start(&mut self, now: u64, wall: i64) {
        self.mark = Some(now);
        self.mark_wall = wall;
        self.note(now, wall, None, NoteKind::MarkStart);
        for i in 0..self.hosts.len() {
            let h = &self.hosts[i];
            let kind = NoteKind::Snapshot { state: h.state(), median_us: h.stats.median_us(), loss: h.stats.loss(), outages: None };
            self.note(now, wall, Some(i), kind);
            self.hosts[i].stats.mark();
            self.hosts[i].stats.count_from(now, true);
            self.touch(i);
        }
    }

    /// Mark end: the same snapshot, plus each host's outages inside the window and their total.
    pub fn mark_end(&mut self, now: u64, wall: i64) {
        let Some(from) = self.mark.take() else { return };
        let (mut outages, mut total) = (0, 0);
        let mut lines = Vec::new();
        for (i, h) in self.hosts.iter().enumerate() {
            let o = h.stats.outages_in(from, now);
            outages += o.0;
            total += o.1;
            lines.push((i, NoteKind::Snapshot { state: h.state(), median_us: h.stats.median_us(), loss: h.stats.loss(), outages: Some(o) }));
        }
        self.note(now, wall, None, NoteKind::MarkEnd { window_ms: now.saturating_sub(from), outages, total_ms: total });
        for (i, k) in lines {
            self.note(now, wall, Some(i), k);
        }
    }

    pub fn take_notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes)
    }

    /// Since when the summary counts outages: the change window's start, else the run's.
    pub fn since_ms(&self) -> u64 {
        self.mark.unwrap_or(self.started_ms)
    }

    /// The same moment on the wall clock (as it read then).
    pub fn since_wall(&self) -> i64 {
        if self.mark.is_some() { self.mark_wall } else { self.started_wall }
    }
}

/// A lock a panic elsewhere does not turn into a second one.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One turn of the engine: take what ended, send what is due, and say how long to wait.
pub fn pump(board: &Mutex<Board>, prober: &mut dyn Prober, clock: &dyn Clock, done: Vec<Done>) -> u64 {
    let (now, wall, asleep) = (clock.now_ms(), clock.wall_ms(), clock.asleep_ms());
    let sends = {
        let mut b = lock(board);
        b.check_sleep(asleep, now, wall);
        b.take_ended(done, asleep, prober.in_flight());
        b.due(now, wall, asleep)
    };
    let mut failed = Vec::new();
    for (tag, to, timeout) in sends {
        if let Err(l) = prober.send(tag, to, timeout) {
            failed.push(Done { tag, result: Err(l) });
        }
    }
    let mut b = lock(board);
    let lost = prober.no_handle();
    for &(v6, e) in &lost {
        b.no_handle[v6 as usize] = Some(e);
    }
    if let Some(&(v6, e)) = lost.last() {
        // No host of the run can be probed: it stops with words, and no host counts a loss for
        // it. One family's handle alone stops only its hosts: their probes fail at once, told
        // as such.
        let dead = b.no_handle;
        // A name still resolving counts as alive: it may give the other family.
        if b.running && b.hosts.iter().all(|h| !h.resolving && h.target.is_none_or(|t| dead[t.ip.is_ipv6() as usize].is_some())) {
            let (now, wall) = (clock.now_ms(), clock.wall_ms());
            b.note(now, wall, None, NoteKind::Fatal(crate::icmp::no_handle(e, v6)));
            b.stop(now, wall);
        }
    }
    // Refused with IP_NO_RESOURCES: never went out, so the host tries once more next round,
    // first in line as it was; refused again, a loss with its reason.
    let (no_slot, failed): (Vec<Done>, Vec<Done>) = failed.into_iter().partition(|d| d.result == Err(Loss::Local(crate::icmp::NO_RESOURCES)));
    for d in no_slot.into_iter().rev() {
        if !b.refused(d.tag) {
            b.ended(d, asleep);
        }
    }
    for d in failed {
        b.ended(d, asleep);
    }
    b.next_wake(now).saturating_sub(clock.now_ms())
}

/// The engine of one run: a worker thread that owns the prober (requests and their APCs
/// belong to the thread that sent them), or, for tests, a prober stepped by hand.
pub struct Engine {
    stop: Arc<AtomicBool>,
    waker: Arc<Waker>,
    thread: Option<std::thread::JoinHandle<()>>,
    manual: Option<Manual>,
}

struct Manual {
    board: Arc<Mutex<Board>>,
    prober: Box<dyn Prober>,
    clock: Arc<FakeClock>,
    done: Vec<Done>,
}

impl Engine {
    /// Start probing `board` (already `start`ed) on a worker thread.
    pub fn spawn(board: Arc<Mutex<Board>>, net: Arc<dyn Network>, clock: Arc<dyn Clock>) -> Engine {
        let stop = Arc::new(AtomicBool::new(false));
        let waker = Arc::new(Waker::new());
        let (s, w, b2, c2) = (stop.clone(), waker.clone(), board.clone(), clock.clone());
        let thread = std::thread::Builder::new()
            .name("probes".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut prober = match net.prober(w) {
                    Ok(p) => p,
                    Err(e) => {
                        let mut b = lock(&board);
                        let (now, wall) = (clock.now_ms(), clock.wall_ms());
                        b.note(now, wall, None, NoteKind::Fatal(e));
                        b.stop(now, wall);
                        return;
                    }
                };
                let mut done = Vec::new();
                while !s.load(Ordering::SeqCst) {
                    let wait = pump(&board, &mut *prober, &*clock, std::mem::take(&mut done));
                    if s.load(Ordering::SeqCst) {
                        break;
                    }
                    done = prober.wait(wait.min(1000));
                }
                // Stop: nothing more is sent; every request still out ends (or times out) before
                // its buffer goes.
                let t = lock(&board).timeout_ms as u64;
                prober.drain(t + 1000);
            })
            .map_err(|e| {
                let mut b = lock(&b2);
                let (now, wall) = (c2.now_ms(), c2.wall_ms());
                b.note(now, wall, None, NoteKind::Fatal(format!("no thread for the probes ({e})")));
                b.stop(now, wall);
            })
            .ok();
        Engine { stop, waker, thread, manual: None }
    }

    /// For tests: the board probed by `prober` only when `step` says, on `clock`.
    pub fn manual(board: Arc<Mutex<Board>>, prober: Box<dyn Prober>, clock: Arc<FakeClock>) -> Engine {
        Engine { stop: Arc::new(AtomicBool::new(false)), waker: Arc::new(Waker::new()), thread: None, manual: Some(Manual { board, prober, clock, done: Vec::new() }) }
    }

    /// Tests: let `ms` of fake time pass, probing as the schedule says: what comes due from
    /// now until just before `now + ms` is sent, and what ended by then is taken.
    pub fn step(&mut self, ms: u64) {
        let Some(m) = self.manual.as_mut() else { return };
        let end = m.clock.now_ms() + ms;
        loop {
            let now = m.clock.now_ms();
            if now >= end || self.stop.load(Ordering::SeqCst) {
                let asleep = m.clock.asleep_ms();
                lock(&m.board).take_ended(std::mem::take(&mut m.done), asleep, m.prober.in_flight());
                break;
            }
            let wait = pump(&m.board, &mut *m.prober, &*m.clock, std::mem::take(&mut m.done));
            let now = m.clock.now_ms();
            m.done = m.prober.wait(wait.max(1).min(end.saturating_sub(now).max(1)));
        }
    }

    pub fn in_flight(&self) -> usize {
        self.manual.as_ref().map_or(0, |m| m.prober.in_flight())
    }

    /// Look at the schedule again now (a new interval).
    pub fn wake(&self) {
        self.waker.wake();
    }

    /// Stop sending. The worker drains on its own (at most the timeout and a second) and ends;
    /// nobody waits for it here.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.waker.wake();
    }

    /// Stop and wait for the worker to end (exit, tests).
    pub fn join(mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------- the fake network ----------

/// How a fake address behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behaviour {
    /// Answers after this many microseconds.
    Answer(u32),
    /// Never answers (the probe times out).
    Silent,
    /// A router answers "unreachable".
    Unreachable(u32, IpAddr),
    /// Fails on this computer at once (no route, the adapter disabled).
    Fail(u32),
}

/// A scripted network on a clock the test moves. Unknown addresses are silent. `down`
/// (adapter disabled) makes every send fail at once with IP_GENERAL_FAILURE.
#[derive(Clone)]
pub struct FakeNet {
    pub clock: Arc<FakeClock>,
    pub hosts: Arc<Mutex<HashMap<IpAddr, Behaviour>>>,
    pub down: Arc<AtomicBool>,
    /// Every send, in order (address, at ms).
    pub sent: Arc<Mutex<Vec<(IpAddr, u64)>>>,
    /// The most requests ever out at once.
    pub peak: Arc<Mutex<usize>>,
    /// Windows' ICMP handles cannot be made: this error (both families).
    pub no_handle: Arc<Mutex<Option<u32>>>,
    /// Only the ICMPv6 handle cannot be made: this error.
    pub no_handle6: Arc<Mutex<Option<u32>>>,
}

impl FakeNet {
    pub fn new(clock: Arc<FakeClock>) -> FakeNet {
        FakeNet {
            clock,
            hosts: Default::default(),
            down: Default::default(),
            sent: Default::default(),
            peak: Default::default(),
            no_handle: Default::default(),
            no_handle6: Default::default(),
        }
    }

    pub fn set(&self, ip: &str, b: Behaviour) {
        lock(&self.hosts).insert(ip.parse().unwrap(), b);
    }

    pub fn fake_prober(&self) -> FakeProber {
        FakeProber { net: self.clone(), out: Vec::new(), told: [false; 2], lost: Vec::new() }
    }
}

impl Network for FakeNet {
    fn prober(&self, _waker: Arc<Waker>) -> Result<Box<dyn Prober>, String> {
        Ok(Box::new(self.fake_prober()))
    }
}

pub struct FakeProber {
    net: FakeNet,
    /// (ends at ms, the result)
    out: Vec<(u64, Done)>,
    /// Per family: its missing handle was told (once, as the real prober does).
    told: [bool; 2],
    lost: Vec<(bool, u32)>,
}

impl Prober for FakeProber {
    fn send(&mut self, tag: Tag, to: Target, timeout_ms: u32) -> Result<(), Loss> {
        let now = self.net.clock.now_ms();
        let v6 = to.ip.is_ipv6();
        let no_handle = if v6 { lock(&self.net.no_handle6).or(*lock(&self.net.no_handle)) } else { *lock(&self.net.no_handle) };
        if let Some(e) = no_handle {
            if !self.told[v6 as usize] {
                self.told[v6 as usize] = true;
                self.lost.push((v6, e));
            }
            return Err(Loss::Local(crate::icmp::NO_HANDLE | e));
        }
        lock(&self.net.sent).push((to.ip, now));
        if self.net.down.load(Ordering::SeqCst) {
            return Err(Loss::Local(crate::icmp::GENERAL_FAILURE));
        }
        let b = lock(&self.net.hosts).get(&to.ip).copied().unwrap_or(Behaviour::Silent);
        let (after_ms, result) = match b {
            Behaviour::Answer(us) if us / 1000 < timeout_ms => ((us as u64).div_ceil(1000), Ok(us)),
            Behaviour::Answer(_) | Behaviour::Silent => (timeout_ms as u64, Err(Loss::Timeout)),
            Behaviour::Unreachable(st, from) => (1, Err(Loss::Unreachable { status: st, from })),
            Behaviour::Fail(st) => return Err(Loss::Local(st)),
        };
        self.out.push((now + after_ms, Done { tag, result }));
        let mut peak = lock(&self.net.peak);
        *peak = (*peak).max(self.out.len());
        Ok(())
    }

    fn wait(&mut self, ms: u64) -> Vec<Done> {
        let now = self.net.clock.now_ms();
        let first = self.out.iter().map(|o| o.0).min();
        let until = match first {
            Some(f) if f <= now + ms => f.max(now),
            _ => now + ms,
        };
        if until > now {
            self.net.clock.advance(until - now);
        }
        let mut done = Vec::new();
        self.out.retain(|(at, d)| {
            if *at <= until {
                done.push(*d);
                false
            } else {
                true
            }
        });
        done.sort_by_key(|d| (d.tag.host, d.tag.seq));
        done
    }

    fn in_flight(&self) -> usize {
        self.out.len()
    }

    fn drain(&mut self, _ms: u64) {
        self.out.clear();
    }

    fn no_handle(&mut self) -> Vec<(bool, u32)> {
        std::mem::take(&mut self.lost)
    }
}
