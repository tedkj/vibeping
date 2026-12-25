//! One host's numbers, pure: the probes it answered and lost (in the order they were sent),
//! loss over the last 100, medians, its state and the events a change of state makes (down, up
//! with the outage's length, a short loss). No clock and no I/O: the board hands every result
//! in with the moment its probe was sent.

use std::collections::VecDeque;
use std::net::IpAddr;

/// Probes kept for the sparkline and the detail chart (10 minutes at 1 s).
pub const HISTORY: usize = 600;
/// Loss is over this many probes.
pub const LOSS_N: usize = 100;
/// The median shown is of the replies among this many probes.
pub const MEDIAN_N: usize = 20;
/// Lost in a row: down.
pub const DOWN_N: usize = 3;
/// Any loss among this many probes: dropping.
pub const DROP_N: usize = 20;
/// Slow: the median of this many replies...
pub const SLOW_N: usize = 5;
/// ...against a baseline of this many.
pub const BASELINE_N: usize = 30;
/// Finished outages kept per host (a host flapping every second for over an hour).
pub const OUTAGES_KEPT: usize = 5000;

/// Why a probe got no echo. A router's "unreachable" or a local failure is a loss with its reason
/// kept, never a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    /// No reply in time.
    Timeout,
    /// A router (or the host) said unreachable, or the hop limit ran out on the way.
    Unreachable { status: u32, from: IpAddr },
    /// Another ICMP error from a router (parameter problem, packet too big...).
    Error { status: u32, from: IpAddr },
    /// It never left this computer (no route, the adapter disabled, out of resources).
    Local(u32),
    /// An echo reply, but from another address than the host's: not the host's answer.
    Stranger { from: IpAddr },
}

impl Loss {
    pub fn local(&self) -> bool {
        matches!(self, Loss::Local(_))
    }
}

/// One probe as it ended: when it was sent (ms on the board's monotonic clock) and its round
/// trip in microseconds, or none when it was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub at_ms: u64,
    pub rtt_us: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Down,
    Dropping,
    Slow,
    Answering,
    /// A name without an address (or not looked up yet).
    Unresolved,
    NotStarted,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Down => "down",
            State::Dropping => "dropping",
            State::Slow => "slow",
            State::Answering => "answering",
            State::Unresolved => "unresolved",
            State::NotStarted => "not started",
        }
    }

    /// The window's colour code: 0 ink-3, 1 ok, 2 warn, 3 danger.
    pub fn tone(self) -> i32 {
        match self {
            State::Answering => 1,
            State::Slow | State::Dropping => 2,
            State::Down => 3,
            State::Unresolved | State::NotStarted => 0,
        }
    }

    /// Sort by state: down, dropping, slow, answering, then the rest.
    pub fn rank(self) -> u8 {
        self as u8
    }
}

/// What a result changed, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// The run of losses reached `DOWN_N`: down since the first of them.
    Down { at_ms: u64, wall_ms: i64, reason: Loss },
    /// The first reply after being down.
    Up { at_ms: u64, wall_ms: i64, outage_ms: u64, rtt_us: u32 },
    /// One or two probes lost, then a reply (no down/up pair).
    Lost { n: u32, at_ms: u64, wall_ms: i64, reason: Loss },
}

/// The baseline "slow" is judged against: the median of the first replies (or of those before
/// a change window's start), once there are enough.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Baseline {
    Collecting(Vec<u32>),
    Set(u32),
}

/// Sleeps of the computer kept per host, to take them out of the outages they fall in.
pub const SLEEPS_KEPT: usize = 1000;

/// One finished outage: from its first lost probe to the first reply after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outage {
    pub start_ms: u64,
    pub end_ms: u64,
    /// How long the computer slept inside it: a sleep is not an outage, so it is left out of
    /// the length, while the start stays when the outage really began.
    pub slept_ms: u64,
}

impl Outage {
    /// Its length without the sleep.
    pub fn len_ms(&self) -> u64 {
        (self.end_ms - self.start_ms).saturating_sub(self.slept_ms)
    }
}

/// Finished outages no longer in the detail list, for the run and the current mark.
#[derive(Clone, Copy, Debug, Default)]
struct Earlier {
    from: u64,
    through: u64,
    started: u32,
    longest: Option<u64>,
    overlapping: u32,
    total: u64,
}

#[derive(Clone, Debug)]
pub struct Stats {
    earlier: [Earlier; 2],
    pub history: VecDeque<Sample>,
    /// Probes that ended (answered or lost) since the start.
    pub sent: u64,
    pub received: u64,
    /// Probes sent later than scheduled because the in-flight bound was reached (not lost).
    pub late: u64,
    /// Probes never sent: still waiting for a slot when the next one came due (not lost).
    pub skipped: u64,
    pub best_us: Option<u32>,
    pub worst_us: Option<u32>,
    pub baseline: Baseline,
    /// Lost in a row, and when the first of them was sent (monotonic ms, wall ms).
    run: u32,
    run_start: Option<(u64, i64)>,
    /// Down since (the first lost probe of the run that reached `DOWN_N`).
    pub down_since: Option<(u64, i64)>,
    pub last_loss: Option<Loss>,
    pub outages: VecDeque<Outage>,
    /// The computer's sleeps (monotonic ms, from and to), oldest first.
    sleeps: VecDeque<(u64, u64)>,
}

impl Default for Stats {
    fn default() -> Self {
        Self::empty(VecDeque::new())
    }
}

impl Stats {
    /// Start over with the same sample buffer. The baseline, sleeps and outages all reset.
    pub(crate) fn reset(&mut self) {
        *self = Self::empty(std::mem::take(&mut self.history));
    }

    fn empty(mut history: VecDeque<Sample>) -> Self {
        history.clear();
        history.reserve_exact(HISTORY);
        Stats {
            earlier: [Earlier::default(); 2],
            history,
            sent: 0,
            received: 0,
            late: 0,
            skipped: 0,
            best_us: None,
            worst_us: None,
            baseline: Baseline::Collecting(Vec::new()),
            run: 0,
            run_start: None,
            down_since: None,
            last_loss: None,
            outages: VecDeque::new(),
            sleeps: VecDeque::new(),
        }
    }
}

/// The median of `v` (sorted in place); the lower middle for an even count, so it is always a
/// measured value.
pub fn median(v: &mut [u32]) -> Option<u32> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[(v.len() - 1) / 2])
}

impl Stats {
    pub(crate) fn count_from(&mut self, from: u64, mark: bool) {
        self.earlier[usize::from(mark)] = Earlier { from, ..Earlier::default() };
    }

    fn earlier(&self, from: u64, to: u64) -> Earlier {
        self.earlier.iter().find(|e| e.from == from && e.through <= to).copied().unwrap_or_default()
    }

    /// One probe ended. Results come in the order the probes were sent (the board holds a
    /// reply back until every earlier probe of the host has ended).
    pub fn record(&mut self, at_ms: u64, wall_ms: i64, result: Result<u32, Loss>) -> Option<Change> {
        self.sent += 1;
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        match result {
            Ok(rtt) => {
                self.history.push_back(Sample { at_ms, rtt_us: Some(rtt) });
                self.received += 1;
                self.best_us = Some(self.best_us.map_or(rtt, |b| b.min(rtt)));
                self.worst_us = Some(self.worst_us.map_or(rtt, |w| w.max(rtt)));
                if let Baseline::Collecting(v) = &mut self.baseline {
                    v.push(rtt);
                    if v.len() >= BASELINE_N {
                        let b = median(v).unwrap_or(rtt);
                        self.baseline = Baseline::Set(b);
                    }
                }
                let change = match (self.down_since.take(), self.run_start) {
                    (Some((down_ms, _)), _) => {
                        let o = self.outage(down_ms, at_ms);
                        if self.outages.len() == OUTAGES_KEPT && let Some(old) = self.outages.pop_front() {
                            for k in 0..2 {
                                let from = self.earlier[k].from;
                                if old.end_ms <= from { continue }
                                let part = if old.start_ms < from { self.outage(from, old.end_ms).len_ms() } else { old.len_ms() };
                                let e = &mut self.earlier[k];
                                e.through = old.end_ms;
                                e.overlapping += 1;
                                e.total += part;
                                if old.start_ms >= from {
                                    e.started += 1;
                                    e.longest = e.longest.max(Some(part));
                                }
                            }
                        }
                        self.outages.push_back(o);
                        Some(Change::Up { at_ms, wall_ms, outage_ms: o.len_ms(), rtt_us: rtt })
                    }
                    (None, Some((s_ms, s_wall))) if self.run > 0 => {
                        Some(Change::Lost { n: self.run, at_ms: s_ms, wall_ms: s_wall, reason: self.last_loss.unwrap_or(Loss::Timeout) })
                    }
                    _ => None,
                };
                self.run = 0;
                self.run_start = None;
                change
            }
            Err(loss) => {
                self.history.push_back(Sample { at_ms, rtt_us: None });
                self.last_loss = Some(loss);
                self.run += 1;
                if self.run == 1 {
                    self.run_start = Some((at_ms, wall_ms));
                }
                if self.run as usize == DOWN_N && self.down_since.is_none() {
                    let start = self.run_start.unwrap_or((at_ms, wall_ms));
                    self.down_since = Some(start);
                    return Some(Change::Down { at_ms: start.0, wall_ms: start.1, reason: loss });
                }
                None
            }
        }
    }

    /// The computer woke at `now_ms` from a sleep of `ms`. A sleep is not an outage: it is left
    /// out of the length of any outage it falls in (one open then, or one a run of losses from
    /// before it goes on to make), while the outage keeps the time it really began.
    pub fn slept(&mut self, now_ms: u64, ms: u64) {
        if self.sleeps.len() == SLEEPS_KEPT {
            self.sleeps.pop_front();
        }
        self.sleeps.push_back((now_ms.saturating_sub(ms), now_ms));
    }

    /// How long the computer slept within `from..to`.
    pub fn slept_in(&self, from_ms: u64, to_ms: u64) -> u64 {
        self.sleeps.iter().map(|&(s, e)| e.min(to_ms).saturating_sub(s.max(from_ms))).sum()
    }

    /// The outage `from..to`, with the sleep inside it.
    fn outage(&self, from_ms: u64, to_ms: u64) -> Outage {
        let end_ms = to_ms.max(from_ms);
        Outage { start_ms: from_ms, end_ms, slept_ms: self.slept_in(from_ms, end_ms) }
    }

    /// The last `n` probes, newest last.
    fn recent(&self, n: usize) -> impl Iterator<Item = &Sample> {
        self.history.iter().skip(self.history.len().saturating_sub(n))
    }

    pub fn last(&self) -> Option<Sample> {
        self.history.back().copied()
    }

    /// Loss over the last `LOSS_N` probes (0..1), none before the first.
    pub fn loss(&self) -> Option<f64> {
        let n = self.history.len().min(LOSS_N);
        if n == 0 {
            return None;
        }
        let lost = self.recent(LOSS_N).filter(|s| s.rtt_us.is_none()).count();
        Some(lost as f64 / n as f64)
    }

    /// The median round trip of the replies among the last `MEDIAN_N` probes.
    pub fn median_us(&self) -> Option<u32> {
        let mut v: Vec<u32> = self.recent(MEDIAN_N).filter_map(|s| s.rtt_us).collect();
        median(&mut v)
    }

    /// The last `n` replies' round trips, however old.
    fn last_replies(&self, n: usize) -> Vec<u32> {
        let mut v: Vec<u32> = self.history.iter().rev().filter_map(|s| s.rtt_us).take(n).collect();
        v.reverse();
        v
    }

    pub fn baseline_us(&self) -> Option<u32> {
        match self.baseline {
            Baseline::Set(b) => Some(b),
            Baseline::Collecting(_) => None,
        }
    }

    /// Slow: the median of the last `SLOW_N` replies is above twice the baseline and above the
    /// baseline plus 10 ms. Not judged before there is a baseline and five replies.
    pub fn slow(&self) -> bool {
        let Some(b) = self.baseline_us() else { return false };
        let mut v = self.last_replies(SLOW_N);
        if v.len() < SLOW_N {
            return false;
        }
        let m = median(&mut v).unwrap_or(0) as u64;
        m > 2 * b as u64 && m > b as u64 + 10_000
    }

    /// The state from what was measured (unresolved and not-started are the board's to say).
    pub fn state(&self) -> State {
        if self.history.is_empty() {
            return State::NotStarted;
        }
        if self.history.len() >= DOWN_N && self.recent(DOWN_N).all(|s| s.rtt_us.is_none()) {
            return State::Down;
        }
        if self.recent(DROP_N).any(|s| s.rtt_us.is_none()) {
            return State::Dropping;
        }
        if self.slow() {
            return State::Slow;
        }
        State::Answering
    }

    /// The start of a change window: the baseline becomes the median of the last
    /// `BASELINE_N` replies before it (at least `SLOW_N` of them; with fewer it is collected
    /// afresh from the replies after).
    pub fn mark(&mut self) {
        let mut v = self.last_replies(BASELINE_N);
        self.baseline = if v.len() >= SLOW_N { Baseline::Set(median(&mut v).unwrap_or(0)) } else { Baseline::Collecting(Vec::new()) };
    }

    /// Mean absolute difference of consecutive replies in the history (RFC 3550's idea, not
    /// smoothed), in microseconds.
    pub fn jitter_us(&self) -> Option<f64> {
        let v: Vec<u32> = self.history.iter().filter_map(|s| s.rtt_us).collect();
        if v.len() < 2 {
            return None;
        }
        let sum: u64 = v.windows(2).map(|w| (w[0] as i64 - w[1] as i64).unsigned_abs()).sum();
        Some(sum as f64 / (v.len() - 1) as f64)
    }

    /// The median of every reply in the history.
    pub fn history_median_us(&self) -> Option<u32> {
        let mut v: Vec<u32> = self.history.iter().filter_map(|s| s.rtt_us).collect();
        median(&mut v)
    }

    /// Outages overlapping `from..to` (an open one up to `to`), each clipped to it: their count
    /// and total length, without the sleep inside the clip.
    pub fn outages_in(&self, from_ms: u64, to_ms: u64) -> (u32, u64) {
        let open = self.down_since.map(|(s, _)| self.outage(s, to_ms));
        let earlier = self.earlier(from_ms, to_ms);
        let (mut n, mut total) = (earlier.overlapping, earlier.total);
        for o in self.outages.iter().copied().chain(open) {
            if o.start_ms >= to_ms || o.end_ms <= from_ms {
                continue;
            }
            n += 1;
            let (a, b) = (o.start_ms.max(from_ms), o.end_ms.min(to_ms));
            total += b.saturating_sub(a).saturating_sub(self.slept_in(a, b));
        }
        (n, total)
    }

    /// The longest outage that started at or after `from_ms`, an open one counted up to
    /// `now_ms`, each without the sleep inside it.
    pub fn longest_since(&self, from_ms: u64, now_ms: u64) -> Option<u64> {
        let open = self.down_since.map(|(s, _)| self.outage(s, now_ms));
        self.outages.iter().copied().chain(open).filter(|o| o.start_ms >= from_ms).map(|o| o.len_ms()).max().max(self.earlier(from_ms, now_ms).longest)
    }

    /// Outages that started at or after `from_ms` (an open one too).
    pub fn outages_since(&self, from_ms: u64) -> u32 {
        let open = self.down_since.filter(|(s, _)| *s >= from_ms).is_some() as u32;
        self.earlier(from_ms, u64::MAX).started + self.outages.iter().filter(|o| o.start_ms >= from_ms).count() as u32 + open
    }
}
