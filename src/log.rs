//! The event log: every drop and return with its outage, changes of address, marks, starts and
//! stops, for the whole session (it outlives a run and a list). Kept in time order; the window
//! shows it newest first. Every word is made here.

use crate::board::{Note, NoteKind};
use crate::icmp;
use crate::stats::State;

/// Lines kept at most; past it the oldest go and a line says how many (bounded memory over a
/// long session).
pub const MAX_EVENTS: usize = 50_000;

/// Which host a line is about: the board (one per applied list) and its index there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostRef {
    pub board: u32,
    pub index: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Order of arrival (breaks ties in time; what "exported up to" counts).
    pub id: u64,
    /// A mark's lines are one group: its header's id, and each line's place in it (the header
    /// 0, then the hosts in list order). Any other line is a group of its own.
    pub group: u64,
    pub rank: u32,
    pub at_ms: u64,
    pub wall_ms: i64,
    pub host: Option<HostRef>,
    /// The host's name as the tile showed it then (cleaned), and its address.
    pub title: String,
    pub address: String,
    pub kind: NoteKind,
}

impl Event {
    /// A line that is news about the network (what makes the log worth exporting): not a
    /// start, stop or interval change.
    pub fn news(&self) -> bool {
        !matches!(self.kind, NoteKind::Started { .. } | NoteKind::Stopped | NoteKind::Interval(_))
    }

    fn ipv6(&self) -> bool {
        self.address.contains(':')
    }

    /// The event in words, its duration (an outage, a change window, a sleep) and the round
    /// trip it reports, and its tone (0 quiet, 1 ok, 2 warn, 3 danger).
    pub fn text(&self) -> (String, Option<u64>, Option<u32>, i32) {
        let v6 = self.ipv6();
        match &self.kind {
            NoteKind::Started { hosts, interval_ms } => (format!("started · {hosts} host{} · every {}", plural(*hosts), interval(*interval_ms)), None, None, 0),
            NoteKind::Stopped => ("stopped".into(), None, None, 0),
            NoteKind::Interval(ms) => (format!("interval now {}", interval(*ms)), None, None, 0),
            NoteKind::Down(l) => (format!("down · {}", icmp::loss_words(l, v6)), None, None, 3),
            NoteKind::Up { outage_ms, rtt_us } => (format!("up after {}", crate::clock::duration(*outage_ms)), Some(*outage_ms), Some(*rtt_us), 1),
            NoteKind::Lost { n, reason } => (format!("lost {n} probe{} · {}", plural(*n as usize), icmp::loss_words(reason, v6)), None, None, 2),
            NoteKind::AddressChanged { from, to } => (format!("address changed: {from} → {to}"), None, None, 2),
            NoteKind::Resolved(t) => (format!("resolved to {t}"), None, None, 0),
            NoteKind::ResolveFailed { why, keeps } => (
                match keeps {
                    Some(t) => format!("re-resolve: {} · still pinging {t}", why.words()),
                    None => format!("re-resolve: {}", why.words()),
                },
                None,
                None,
                2,
            ),
            NoteKind::Slept(ms) => (format!("this computer slept: no probes for {}, none counted lost", crate::clock::duration(*ms)), Some(*ms), None, 0),
            NoteKind::MarkStart => ("change window started".into(), None, None, 0),
            NoteKind::Snapshot { state, median_us, loss, outages: None } => (format!("baseline · {}", snapshot(*state, *median_us, *loss)), None, None, 0),
            NoteKind::Snapshot { state, median_us, loss, outages: Some((n, total)) } => {
                let o = if *n == 0 { "no outages".to_string() } else { format!("{n} outage{}, {} in all", plural(*n as usize), crate::clock::duration(*total)) };
                (format!("at the end · {} · {o}", snapshot(*state, *median_us, *loss)), (*n > 0).then_some(*total), None, if *n > 0 { 2 } else { 0 })
            }
            NoteKind::MarkEnd { window_ms, outages, total_ms } => {
                let o = if *outages == 0 { "no outages".to_string() } else { format!("{outages} outage{}, {} in all", plural(*outages as usize), crate::clock::duration(*total_ms)) };
                (format!("change window ended · {o}"), Some(*window_ms), None, if *outages > 0 { 2 } else { 0 })
            }
            NoteKind::Fatal(e) => (e.clone(), None, None, 3),
            NoteKind::NoEnd => ("a probe never ended (Windows gave it no completion): not counted".into(), None, None, 2),
        }
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn snapshot(state: State, median_us: Option<u32>, loss: Option<f64>) -> String {
    let m = median_us.map(|u| format!("median {}", ms_text(u))).unwrap_or_else(|| "no replies".into());
    let l = loss.map(|l| format!("{} loss", loss_text(l))).unwrap_or_else(|| "no probes".into());
    format!("{} · {m} · {l}", state.word())
}

/// An interval as the window names it: "0.2 s", "1 s".
pub fn interval(ms: u32) -> String {
    if ms.is_multiple_of(1000) { format!("{} s", ms / 1000) } else { format!("{} s", ms as f64 / 1000.0) }
}

/// A round trip: "0.05 ms" under a millisecond, "12.3 ms" under 100, "123 ms" above.
pub fn ms_text(us: u32) -> String {
    let ms = us as f64 / 1000.0;
    if ms < 1.0 {
        format!("{ms:.2} ms")
    } else if ms < 100.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

/// A loss fraction: "0 %", "3.3 %", "100 %".
pub fn loss_text(f: f64) -> String {
    let p = f * 100.0;
    if (p - p.round()).abs() < 0.05 { format!("{:.0} %", p.round()) } else { format!("{p:.1} %") }
}

/// The session's log, in time order: by time, then group, then the line's place in its group.
#[derive(Default)]
pub struct Log {
    pub events: Vec<Event>,
    next_id: u64,
    /// Lines dropped from the front to stay within `MAX_EVENTS`.
    pub dropped: u64,
}

fn key(e: &Event) -> (u64, u64, u32) {
    (e.at_ms, e.group, e.rank)
}

impl Log {
    /// Add a board's notes (with the names they had then); returns how many. Notes come mostly
    /// in time order; a down line is timed at its first lost probe, a little in the past, and
    /// goes in its place. A mark's header and the snapshot lines after it are one group.
    pub fn add(&mut self, notes: Vec<Note>, mut name: impl FnMut(Option<usize>) -> (Option<HostRef>, String, String)) -> usize {
        let mut added = 0;
        let mut group: Option<(u64, u32)> = None;
        for n in notes {
            let (host, title, address) = name(n.host);
            let id = self.next_id;
            self.next_id += 1;
            let (g, rank) = match (&n.kind, group.as_mut()) {
                (NoteKind::MarkStart | NoteKind::MarkEnd { .. }, _) => {
                    group = Some((id, 1));
                    (id, 0)
                }
                (NoteKind::Snapshot { .. }, Some((g, r))) => {
                    *r += 1;
                    (*g, *r - 1)
                }
                _ => {
                    group = None;
                    (id, 0)
                }
            };
            let e = Event { id, group: g, rank, at_ms: n.at_ms, wall_ms: n.wall_ms, host, title, address, kind: n.kind };
            let at = self.events.partition_point(|x| key(x) <= key(&e));
            self.events.insert(at, e);
            added += 1;
        }
        if self.events.len() > MAX_EVENTS {
            let extra = self.events.len() - MAX_EVENTS;
            self.events.drain(..extra);
            self.dropped += extra as u64;
        }
        added
    }

    /// The order the window shows: newest first, but a group's lines in their own order (its
    /// header on top). Indices into `events`.
    pub fn newest_first(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.events.len());
        let mut end = self.events.len();
        while end > 0 {
            let (t, g) = (self.events[end - 1].at_ms, self.events[end - 1].group);
            let mut start = end - 1;
            while start > 0 && self.events[start - 1].at_ms == t && self.events[start - 1].group == g {
                start -= 1;
            }
            out.extend((start..end).map(|i| i as u32));
            end = start;
        }
        out
    }

    /// Lines worth exporting that came after `exported` (an id): their count.
    pub fn unexported(&self, exported: Option<u64>) -> usize {
        self.events.iter().filter(|e| exported.is_none_or(|x| e.id > x) && e.news()).count()
    }

    pub fn last_id(&self) -> Option<u64> {
        self.next_id.checked_sub(1)
    }
}
