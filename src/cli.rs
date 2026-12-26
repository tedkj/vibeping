//! The command line, for scripts and AI agents: `VibePing-cli.exe <command> [arguments]`, a
//! console program beside the window's exe (src/bin/vibeping-cli.rs hands over here). Exactly one
//! JSON document on stdout (the VibeWare contract, version 2: the same envelope in every app), no
//! window, no prefs, nothing online but the pings and name lookups a command is for. `run` drives
//! the window's own engine headless (the board, its schedule, pacing, timeout and sleep rules, and
//! the real ICMP prober, as the controller drives them); `start run` is the same run in a
//! background copy of the exe that keeps a run file current (the shared run machinery,
//! `cli_runs`); `status` rebuilds a run's answer from its file, `stop` and `mark` ask a run by its
//! id, `runs` lists them; `lists` reads the saved lists.
//!
//! The plumbing is the family's shared `cli_core`: the command table below is what the parser
//! accepts and what `help` says, and core writes the envelope, checks `--out` and every output
//! file before any work, and answers a panic. This file is VibePing's table, its commands'
//! bodies, its sentences and the wiring between core and `cli_runs`. Everything from outside
//! comes through `Services`, so the tests run every command on the fake network and clock in a
//! scratch folder.

// Core's `Failure` is the error of every step here (some 180 bytes), handed straight up to core.
#![allow(clippy::result_large_err)]

use crate::board::{Board, Engine, INTERVALS_MS, Network, NoteKind, Probe, Waker, lock};
use crate::cli_core::{self as core, Arg, Call, Cmd, Def, Failure, J, Kind, Opt, Outcome, Type, Usage};
use crate::cli_guard::{self as guard, Checked, Places, Protected};
use crate::cli_runs::{self, RunState};
use crate::clock::{Clock, FakeClock, ToLocal};
use crate::export::CsvFormat;
use crate::hosts::{self, Entry, Family, Resolve, Target, Unresolved, clean};
use crate::lists::{Lists, SavedList, list_name};
use crate::log::{HostRef, Log};
use crate::stats::{Change, State};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The background run's own command (`start` starts it): not in `help`, not for people.
pub const CHILD: &str = "_detached";
/// How often a run looks at its board (the window's poll).
const POLL_MS: u64 = 250;
/// A background run rewrites its run file at least this often.
const SAVE_MS: u64 = 5000;
const MIN_FOR_MS: u64 = 1000;
/// A week: "watch the NAS over the weekend" in one run (the window's board runs until Stop; the
/// command line keeps an end).
const MAX_FOR_MS: u64 = 7 * 24 * 3600 * 1000;
const DEFAULT_FOR_MS: u64 = 10_000;
/// `--baseline`: at most an hour of pinging before `--from`.
const MAX_BASELINE_MS: u64 = 3600 * 1000;
/// The window's interval for a list without one (`SavedList::default`).
const DEFAULT_INTERVAL_MS: u32 = 1000;
/// Outages listed per host by default (`--outages`), and at most.
const DEFAULT_OUTAGES: usize = 10;
const MAX_OUTAGES: usize = 100;
/// Reference hosts named per outage (`references_down`), beside their count.
const REFS_LISTED: usize = 10;
/// Finished outages a host keeps as spans, to tell the reference hosts down during another
/// host's outage (as many as the engine keeps).
const SPANS_KEPT: usize = crate::stats::OUTAGES_KEPT;
/// A mark taken later than this after it was asked is refused (`mark_late`).
const MARK_LATE_MS: i64 = 30_000;
/// The marks a run lists (`marks`), beside their count.
const MARKS_LISTED: usize = 20;
/// The change windows before the newest one a run lists (`earlier_change_windows`, the first
/// ones), beside their count.
const EARLIER_WINDOWS_LISTED: usize = 10;
/// The most a list file (`--file`) may hold: the window's own bound.
const LIST_FILE_CAP: u64 = 1024 * 1024;
/// The most a run file may hold. Above VibePing's own biggest run file, so a run never locks its
/// own `status` out: at most 100 hosts, `--outages 100` each, 10 reference hosts named per
/// outage, every host name 253 characters (the test `the_biggest_run_file_fits_the_read_cap`
/// builds that document): about 35 MB.
const RUN_FILE_CAP: u64 = 64 * 1024 * 1024;
/// A panic's one sentence.
const INTERNAL: &str = "Something went wrong inside VibePing; this is a bug.";
/// The window's intervals (`board::INTERVALS_MS`), as `--interval` takes them.
const INTERVALS: &[&str] = &["200ms", "500ms", "1s", "2s", "5s", "10s"];

// Keep one copy of the key allocation code for all report fields.
#[inline(never)]
fn report_key(name: &str) -> String {
    name.to_owned()
}

/// An object in the order written.
macro_rules! obj {
    ($($k:literal => $v:expr),* $(,)?) => { J::Obj(vec![$((report_key($k), J::from($v))),*]) };
}

// ---------- the command table (what the parser takes and help says) ----------

const RUN_RESULT: &str = "summary (one or two plain sentences, first); window { from, to, interval_ms }; totals { hosts, targets, references, answering, slow, dropping, down, unresolved, not_started, outages, longest_ms }; hosts [ { host, label, role (\"target\" | \"reference\"), address (null when the name gave none), sent, received, lost, loss_pct (0..100, null before the first probe), late, skipped (probes sent late or never sent for want of a slot, not lost), still_out (pings that had neither an answer nor a timeout when the window ended: not in sent), answered_uncounted (answered pings sent after one still out: not in sent or received), rtt_ms { min, median, avg, p95, max, jitter } (null without replies; median and p95 within 0.1 %), state_at_end (answering | slow | dropping | down | unresolved | not_started), drops { count, lost } (losses of one or two in a row), outages_total, outage_ms, lost_in_outages, longest_outage { duration_ms, from } or null, outages [ { from, to (null while it lasts), duration_ms, lost, ongoing, references_down [hosts], references_down_total } ] (the first --outages), note (why there is no address, else null) } ]; change_window (with --baseline or a mark); local_failures { count, status, ipv6, reason } or null (probes that could not leave this computer, such as with the network adapter off: they count as lost, and the summary says why); slept_ms.";

const RUN: Cmd = Cmd {
    name: "run",
    purpose: "Ping hosts in the foreground for a window of time, then print what happened: loss, round trips and every outage, with reference hosts to compare.",
    args: &[Arg {
        name: "host",
        ty: Type::Text("host"),
        required: false,
        many: true,
        meaning: "The hosts to ping (role \"target\"): names or addresses (IPv4, IPv6, link-local IPv6 with its zone number as fe80::1%12). At most 100 hosts in all. A host may not be named like a command.",
    }],
    options: &[
        Opt {
            name: "--ref",
            kind: Kind::Repeat(hosts::MAX_HOSTS),
            ty: Type::Text("host"),
            default: Def::None,
            meaning: "A reference host, pinged on the same clock and reported the same way with role \"reference\". Give it once per host. An outage of a host lists the reference hosts that were down at any moment of it (references_down, at most 10 named, references_down_total beside): that tells a local problem from one further out.",
        },
        Opt::value("--file", Type::Path, Def::None, "A list file as the window opens one (one host per line with an optional label after it, # comments; UTF-8, or UTF-16 with its BOM; at most 64 KB of text, comments included): its hosts are pinged as targets, labels kept. Read as a regular file on a disk."),
        Opt::value("--list", Type::Text("list name"), Def::None, "A saved list's name (see lists): its hosts are pinged as targets, and its interval and family apply unless --interval or --family is given. Read only."),
        core::for_opt("10s", MAX_FOR_MS, "How long to ping (from --from when --baseline is given), up to a week (168h). A week of --samples at a short interval is a big file (about 60 bytes a probe)."),
        Opt::value("--from", Type::TimeOfDay, Def::None, "Wait until this local time today, then start. A time up to a minute ago starts at once; one longer ago is a usage error (never tomorrow). Default: start now."),
        Opt::value(
            "--baseline",
            Type::Duration { min_ms: MIN_FOR_MS, max_ms: MAX_BASELINE_MS },
            Def::None,
            "Ping this long before --from (from now if that is already past), then mark the change window at --from as the window's Mark start does (each host's baseline: its state, median of the last 20 probes and loss of the last 100), and end it at the end as Mark end does. The result gains change_window { from, to, ongoing, outages, outage_ms, hosts [ { host, before, after } ] }. A baseline of about 30 intervals gives the window's 30-reply baseline.",
        ),
        Opt::value("--interval", Type::Durations(INTERVALS), Def::Text("1s"), "How often each host is pinged: one of the window's intervals. Default: the list's, else 1s. A probe times out after 2 s or four intervals, whichever is longer, at most 10 s."),
        Opt::value("--family", Type::Words(&["auto", "4", "6"]), Def::Text("auto"), "Which address a name resolves to: the system's first answer, IPv4 or IPv6. An address is pinged as written. Default: the list's, else auto."),
        Opt::value("--outages", Type::Number { min: 0, max: MAX_OUTAGES as u64 }, Def::Num(DEFAULT_OUTAGES as u64), "How many outages each host lists (the first ones); outages_total, outage_ms, lost_in_outages and longest_outage count them all."),
        Opt::value(
            "--samples",
            Type::File(&[".csv"]),
            Def::None,
            "Also write every counted probe to this .csv file as the run goes (comma, dot, UTF-8 without BOM; columns time, host, role, address, result, rtt_ms). Written as the run goes into a temporary file inside that folder (held open for the whole run) and put under its name only when the run ends, never replacing a file (unless --overwrite): a run killed before leaves no half file under that name. If it cannot be put in place the run ends with error partial, its numbers kept. The same rules as --out, but the name ends in .csv.",
        ),
        Opt::value(
            "--export",
            Type::File(&[".csv"]),
            Def::None,
            "Also write the window's log as CSV at the end (the window's Export: every drop, return, short loss, mark and sleep, oldest first, in this computer's list separator and decimal symbol, for Excel). Written whole at the end (a temporary file inside that folder, then moved in), never replacing a file (unless --overwrite); if it cannot be written the run ends with error partial, its numbers kept. The same rules as --out, but the name ends in .csv.",
        ),
    ],
    examples: &["run nas.lan --ref 1.1.1.1 --ref 192.168.1.1 --for 20m", "run --list \"Core switches\" --for 1h --interval 5s --samples C:\\Temp\\probes.csv"],
    result: RUN_RESULT,
    startable: true,
    any_of: &[&["host", "--file", "--list"]],
    needs: &[("--baseline", "--from")],
    ..Cmd::EMPTY
};

const START: Cmd = Cmd {
    examples: &["start run fw01 --ref 1.1.1.1 --from 14:00 --baseline 5m --for 20m --export C:\\Temp\\fw01.csv"],
    result: "summary; run { id, file, pid, pid_started (the process's start, ms since 1970: with pid it names the process), from, to } (from and to as planned). start answers only once the background copy holds its place (one of the slots and the run's lock), so ok means the run has begun. Paths and output files of the run are made absolute.",
    notes: &[
        "A background copy of VibePing does the run (no window, not tied to the caller). VibePing starts run: start run <hosts> [run's options].",
        "The run file holds the run's document (as for run, plus state (waiting | running | done | stopped | failed), started, run { id, file, pid, pid_started, from, to }, marks, earlier_change_windows (the first 10 change windows before the newest, each as change_window) and earlier_change_windows_total, interval_changes, address_changes; window.interval_ms is the interval it pings at now), rewritten whole at least every 5 seconds, so a reader never meets half a document (a save another program holds up for more than a moment is skipped, and the next one catches up). Run files live in the app's runs folder (or at start's --out) and go after 30 days. A link at VibePing's own runs folder refuses background runs.",
        "While a run is going its file is replaced whole now and then: a reader that finds it missing for an instant should try once more.",
        "At most 4 runs go on at once: at the cap start is refused with error busy (state cap) and the live run ids in error.items, also when another start took the last slot first. A live run's file is refused as --out (state live_run).",
        "A background run's run file is rewritten through a temporary file in the runs folder (beside the file when --out is on another drive); the samples file and the export go through a temporary ~<hex>.tmp inside their own folder, removed on every failure (a run killed mid-write can leave one there).",
    ],
    ..core::START
};

const STATUS: Cmd = Cmd {
    purpose: "A run's current answer: its state and its numbers so far, rebuilt from its run file (every field checked; summary made again from the numbers; nothing else of the file is printed). By id it finds the run's file wherever it lives.",
    result: "As the run's document, plus stale: true when a waiting or running run's process is gone, quiet_ms (how long a going run's file has not been rewritten), error { code, message, state } when the run ended with one, and source: \"file\" when a path was given (the labels are then left out). A file that is not a VibePing run file is refused (state not_run_file).",
    examples: &["status 20261123-140000-3fa2"],
    ..core::STATUS
};

const STOP: Cmd = Cmd {
    purpose: "Ask a background run to end now (a stop request it looks for every quarter second; no process is killed). It finishes its document with state \"stopped\". Works from the id alone.",
    examples: &["stop 20261123-140000-3fa2"],
    result: "{ id, state }: the state the run ended in (waits up to 10 seconds; after that error busy, state not_finished, with state and quiet_ms as the run file says, and the request stays for when the run looks again). Refused: a run whose process is gone (state gone); not_found: no such run.",
    ..core::STOP
};

const MARK: Cmd = Cmd {
    name: "mark",
    purpose: "The window's Mark start / Mark end on a background run, for a change window whose times are not known in advance. The mark carries the time it was asked; the run takes it at that time.",
    args: &[
        Arg { name: "run", ty: Type::RunId, required: true, many: false, meaning: "The run's id, as start printed it (never a file)." },
        Arg { name: "mark", ty: Type::Words(&["start", "end"]), required: true, many: false, meaning: "start opens the change window (each host's baseline); end closes it (each host's numbers and outages inside it)." },
    ],
    examples: &["mark 20261123-140000-3fa2 start", "mark 20261123-140000-3fa2 end"],
    result: "{ id, mark, asked, outcome: \"taken\" }; the run's change_window shows it (a window that ended before it moves to earlier_change_windows). Refused with error.state: mark_late (taken more than 30 seconds after it was asked, e.g. the computer slept), window_open (start while one is open), no_window (end with none open), not_started (before the pinging began), ended, the state of a run that has already ended, gone; busy (state not_taken) when the run has not taken it within 10 seconds, or (state pending) while an earlier mark of the same kind waits.",
    ..Cmd::EMPTY
};

const SET: Cmd = Cmd {
    name: "set",
    purpose: "The window's interval picker on a background run: from the next look on, each host is pinged at the new interval; the numbers go on (the schedule starts over from then, as in the window).",
    args: &[Arg { name: "run", ty: Type::RunId, required: true, many: false, meaning: "The run's id, as start printed it (never a file)." }],
    options: &[Opt::value("--interval", Type::Durations(INTERVALS), Def::None, "The new interval: one of the window's intervals.")],
    examples: &["set 20261123-140000-3fa2 --interval 5s"],
    result: "{ id, interval_ms, outcome: \"taken\" }; the run's window.interval_ms is the interval it pings at now, interval_changes counts the changes taken. Refused with error.state: unreadable (a request the run could not read), ended, the state of a run that has already ended, gone; busy (state not_taken) when the run has not taken it within 10 seconds, or (state pending) while an earlier change waits.",
    ..Cmd::EMPTY
};

const RERESOLVE: Cmd = Cmd {
    name: "reresolve",
    purpose: "The window's Re-resolve on a background run: every host written as a name is looked up again (as at the start, through this computer's DNS servers), in the background of the run; an address that changed is pinged from then on and counted in address_changes. A lookup that fails keeps the address that worked.",
    args: &[Arg { name: "run", ty: Type::RunId, required: true, many: false, meaning: "The run's id, as start printed it (never a file)." }],
    examples: &["reresolve 20261123-140000-3fa2"],
    result: "{ id, outcome: \"taken\" } once the run has begun the lookups; status shows each host's address as it is now and address_changes. Refused as set is.",
    ..Cmd::EMPTY
};

const RUNS: Cmd = Cmd {
    purpose: "The runs, newest first, each rebuilt from its run file as status rebuilds it, wherever that file lives (the runs folder, or start --out).",
    examples: &["runs --limit 5"],
    result: "summary; runs [ { id, file, state, stale, from, to, hosts, references, summary } ]; runs_total; cut (true when the runs folder held more entries than one listing reads: runs_total is then only the runs among those read, at least that many); more (true when there are more than listed); skipped (files that are not VibePing run files).",
    ..core::RUNS
};

const LISTS: Cmd = Cmd {
    name: "lists",
    purpose: "The saved lists, read only: name, interval, family and hosts.",
    examples: &["lists"],
    result: "lists [ { name, interval_ms, family (auto | 4 | 6), hosts [ { host, label } ] } ]",
    ..Cmd::EMPTY
};

const LIST: Cmd = Cmd {
    name: "list",
    purpose: "Save or delete a saved list, as the window's Save as and Delete do: save replaces a list of the same name (case aside), as the window's Save as says it does; delete takes a list away (the window's one confirm is the caller's ask). The window's lists.json is read afresh and written whole; one that is damaged is never written over (the window keeps it aside and says so). A VibePing window that is open shows the change once it is opened again, or when its Save as is next used (which reads the saved lists afresh, so it says when it would replace a list saved here).",
    args: &[
        Arg { name: "what", ty: Type::Words(&["save", "delete"]), required: true, many: false, meaning: "save a list, or delete one." },
        Arg { name: "name", ty: Type::Text("list name"), required: true, many: false, meaning: "The list's name (invisible characters left out, trimmed, at most 80 characters, as the window keeps it)." },
        Arg { name: "host", ty: Type::Text("host"), required: false, many: true, meaning: "save: the hosts, as for run (labels come with --file)." },
    ],
    options: &[
        Opt::value("--file", Type::Path, Def::None, "save: a list file as for run (hosts with their labels); with hosts named too, both."),
        Opt::value("--interval", Type::Durations(INTERVALS), Def::None, "save: the list's interval. Default: the replaced list's, else 1s."),
        Opt::value("--family", Type::Words(&["auto", "4", "6"]), Def::None, "save: the list's address family. Default: the replaced list's, else auto."),
    ],
    examples: &["list save \"Core switches\" 10.0.0.1 10.0.0.2 --interval 5s", "list save Office --file C:\\Temp\\office.txt", "list delete \"Old test\""],
    result: "summary; list { name, interval_ms, family, hosts } (as saved; delete: the list that went); replaced (save: a list of that name was there). Refused: not_found (delete: no list of that name), full (200 saved lists and a new name), damaged (lists.json is not one VibePing reads), bad_list (hosts the window would not take), busy (state lists_busy: the window or another command line is saving the lists).",
    ..Cmd::EMPTY
};

/// The background copy: `_detached <id> <file> run <run's line> --at <ms> [--mark <ms>]`, the
/// start and mark times `start` resolved (`--from`, `--baseline`) in its own options.
const DETACHED: Cmd = Cmd {
    name: CHILD,
    args: &[
        Arg { name: "id", ty: Type::RunId, required: true, many: false, meaning: "" },
        Arg { name: "file", ty: Type::Path, required: true, many: false, meaning: "" },
        Arg { name: "command", ty: Type::Text("command name"), required: true, many: false, meaning: "" },
    ],
    options: &[Opt::value("--at", Type::Number { min: 0, max: i64::MAX as u64 }, Def::None, ""), Opt::value("--mark", Type::Number { min: 1, max: i64::MAX as u64 }, Def::None, "")],
    hidden: true,
    starts: true,
    ..Cmd::EMPTY
};

/// Every `error.state` word VibePing and its run machinery can say beyond core's groups (its read
/// words come with `reads_files`): `not_text` (a list file that is no text), VibePing's own, the run
/// module's refusals, a mark's outcomes, and the states a run ends in (a mark on an ended run).
const STATES: &[&str] = &[
    "not_text", "bad_list", "damaged", "samples_cut", "ended_early", "not_finished", "not_taken", "pending", "bad_body", "bad_name", "bad_config", "live_run", "relative_place", "cap", "running", "waiting", "done",
    "stopped", "failed", "gone", "not_run_file", "not_ours", "other_build", "needs_admin", "not_ended", "slot_broken", "lock_broken", "moved", "record_broken", "place_refused", "place_unpinned", "not_begun", "ended_at_start", "not_prepared",
    "bad_settle", "mark_late", "window_open", "no_window", "not_started", "unreadable", "ended",
    // list save / delete.
    "full", "lists_busy",
    // The guard's walk words (`cli_guard::WALK_STATES`): the runs folder refused.
    "network", "odd_name", "placeholder", "too_deep",
    // An own folder not on this PC (a profile kept on a server).
    PROFILE_OFF_PC,
];

/// VibePing's command line as `cli_core` takes it.
pub static APP: core::App = core::App {
    name: "vibeping",
    title: "VibePing",
    exe: "VibePing-cli.exe",
    version: crate::VERSION,
    purpose: "A live board of the hosts you watch, with every drop and return logged. From a script: ping hosts for a while and compare them with reference hosts, in the foreground or in the background (up to a week), with a change window marked, the interval changed and names looked up again; save and delete the window's saved lists. It only pings the hosts it is given: it never scans a network.",
    internal: INTERNAL,
    servers: "with no drive letter mapped to it",
    commands: &[RUN, START, STATUS, STOP, MARK, SET, RERESOLVE, RUNS, LISTS, LIST, core::HELP, core::VERSION, DETACHED],
    states: STATES,
    reads_files: true,
    notes: &[
        "partial, here: a run whose pinging could not go on, or whose samples or export file could not be written; its numbers until then are kept and exact.",
        "Fields: times are local RFC 3339 with the offset; durations are milliseconds (keys ending in _ms); percentages 0..100 with at most two decimals; unknown is null, never 0. Lists that grow with the input are cut (outages per host, reference hosts per outage, marks, runs) with a _total beside them.",
        "Pinging: one ICMP echo per host per interval (32 bytes, as Windows ping), the hosts spread evenly across the interval, at most 256 requests out at once. Three lost in a row is an outage, from the first of them to the next reply. Probes still out when the window ends, and probes across a sleep of the computer, are not counted. Names are looked up once, before the start (and again on reresolve).",
        "It never opens a window or a dialog, never asks for administrator rights, never changes the window's settings (the saved lists change only by list save and list delete), never checks for updates, and sends nothing but the pings to the hosts named and the name lookups for them (to this computer's DNS servers, as Windows looks names up). VibePing's own folders are named without Windows checking that they are there, so a profile kept on a server is never opened: with the settings folder there, lists, list and --list answer profile_off_pc, with the local data folder there start, status, stop, mark, set, reresolve and runs do, and an output inside either is refused (own_folder).",
        "Host names, labels, list names and paths are exactly as they are; status and runs clean the labels they rebuild from a file.",
        "A host that never resolved is reported with address null and a note; the run still succeeds. A host that got no probe in the window, or whose pings were all still out, or sent after one still out, when it ended (still_out counts those still out, answered_uncounted the answered ones sent after one), has sent 0 and is not counted as answering; an --interval longer than --for is refused.",
    ],
    on_panic: Some(mark_failed),
    on_refused: Some(refused_copy),
    run_id: Some(cli_runs::is_id),
    ..core::App::EMPTY
};

// ---------- the services ----------

/// Starts a copy of this exe with these arguments in this folder, detached: the process.
pub type Spawn = Box<dyn Fn(&[OsString], &Path) -> Result<cli_runs::Process, String>>;

/// What the commands need from the outside world; the tests hand in fakes.
pub struct Services {
    pub net: Arc<dyn Network>,
    pub resolve: Arc<dyn Resolve>,
    pub clock: Arc<dyn Clock>,
    /// Tests: no threads and no sleeps. Names resolve inline, the engine is stepped by hand on
    /// this clock, and every wait moves it.
    pub manual: Option<Arc<FakeClock>>,
    pub to_local: ToLocal,
    /// A local date and time as a moment (`--from`): `clock::local_wall`, UTC in the tests.
    pub from_local: crate::clock::FromLocal,
    /// The app's folders (`host::paths_unverified`, a portable copy's beside its exe, or the dev
    /// home): lists.json is read from `config`, run files go to `local_data\runs`.
    pub paths: crate::host::Paths,
    /// A portable copy's exe folder: its `VibePing-data` is made right before the first write.
    pub portable: Option<PathBuf>,
    /// The other place the window's folders could be (installed or portable): never written into.
    pub also: Vec<PathBuf>,
    pub spawn: Spawn,
    /// Whether the process of this id, started then (ms since 1970, when known), is still
    /// running (`start` asks about its copy until it holds its place).
    pub alive: Box<dyn Fn(u32, Option<i64>) -> bool>,
    /// The CSV separators `--export` writes with: the user's locale, as the window's export.
    pub csv_format: fn() -> CsvFormat,
    /// What is at a path now (`cli_guard::probe`), asked only of a path the path rule took.
    pub probe: Box<dyn Fn(&Checked) -> guard::Probe>,
    /// The servers this logon session has a drive letter mapped to (`cli_guard::session_servers`):
    /// a share path passes the path rule only on one of them (VibePing remembers no places of its
    /// own).
    pub connected: Box<dyn Fn() -> Vec<String>>,
    /// Whether the companion's token is elevated (`cli_guard::elevation`), for the document;
    /// None when it cannot be read (the document says null).
    pub elevated: Option<bool>,
    /// Whether Windows, Program Files and the Startup folders are refused as outputs too, and the
    /// runs folder held as an elevated run does: unless the token clearly says it is not elevated
    /// (fails closed).
    pub protect_system: bool,
}

impl Services {
    /// The real services: Windows' ICMP and resolver, the system clocks, these folders.
    pub fn system(home: Home) -> Services {
        let elevated = guard::elevation();
        Services {
            net: Arc::new(crate::icmp::Icmp),
            resolve: Arc::new(hosts::System),
            clock: Arc::new(crate::clock::System::new()),
            manual: None,
            to_local: crate::clock::local,
            from_local: crate::clock::local_wall,
            paths: home.paths,
            portable: home.portable,
            also: home.also,
            spawn: Box::new(cli_runs::spawn_detached),
            alive: Box::new(cli_runs::process_alive),
            csv_format: crate::host::csv_format,
            probe: Box::new(guard::probe),
            connected: Box::new(guard::session_servers),
            elevated,
            protect_system: elevated != Some(false),
        }
    }

    /// Let `ms` pass: the engine probes meanwhile (on its own thread, or stepped in the tests).
    fn pause(&self, ms: u64, engine: Option<&mut Engine>) {
        match (&self.manual, engine) {
            (Some(_), Some(e)) => e.step(ms),
            (Some(c), None) => c.advance(ms),
            (None, _) => std::thread::sleep(Duration::from_millis(ms)),
        }
    }

    /// A moment as local RFC 3339 with its offset (`cli_core::rfc3339_at`, at this clock's zone).
    fn iso(&self, wall_ms: i64) -> String {
        let l = (self.to_local)(wall_ms);
        core::rfc3339_at(wall_ms.div_euclid(1000), l.offset_min).unwrap_or_else(|| l.iso())
    }

    fn runs(&self) -> PathBuf {
        self.paths.local_data.join("runs")
    }

    /// The shared run machinery's view of this app.
    fn runs_config(&self) -> cli_runs::Config {
        runs_config_at(self.runs(), self.protect_system)
    }

    /// Right before the first write into a portable copy's folders: `VibePing-data` made, the one
    /// folder above the data folders that the shared library does not make. A failure to make it
    /// is left to the write that follows, which refuses in its own words (a write-protected
    /// stick). A link at that name, or at `config` or `local` in it, is refused here
    /// (`no_data_link`): the library would go through the first.
    fn make_data_root(&self) -> Result<(), Failure> {
        if let Some(dir) = &self.portable {
            let _ = crate::portable::make_data_root(dir);
        }
        self.no_data_link()
    }

    /// A portable copy's `VibePing-data` that is a link, or that has a link as its `config` or
    /// `local`, is refused before a command reads or writes anything there (the saved lists, the
    /// runs folder), naming the folder that is the link: the window writes nothing through one
    /// either. An installed copy's folders are the shared library's to judge, as before.
    fn no_data_link(&self) -> Result<(), Failure> {
        if let Some(dir) = &self.portable
            && let Some(link) = crate::portable::data_link(dir)
        {
            // Named as it sits beside the exe (VibePing-data\config).
            let named = link.strip_prefix(dir).unwrap_or(&link).display().to_string();
            return Err(Failure::refused(format!("{named} beside the exe leads elsewhere through a link, which the command line never follows, so nothing was done."), "link").with_path(&link));
        }
        Ok(())
    }
}

/// Where the window keeps its settings and lists, and the command line its runs.
#[derive(Clone, Debug)]
pub struct Home {
    /// The app's folders (`host::paths_unverified`, a portable copy's beside its exe, or a dev home's).
    pub paths: crate::host::Paths,
    /// A portable copy's exe folder.
    pub portable: Option<PathBuf>,
    /// The other place the window's folders could be (installed or portable): never written into.
    pub also: Vec<PathBuf>,
}

/// The run machinery's config for VibePing's runs folder: no states of its own, nothing to
/// resume or keep.
fn runs_config_at(dir: PathBuf, elevated: bool) -> cli_runs::Config {
    let mut c = cli_runs::Config::new("vibeping", dir, CHILD);
    c.read_cap = RUN_FILE_CAP;
    c.elevated = elevated;
    c
}

/// What the shared run machinery needs from VibePing: its error type, its path rule and reader
/// (core's, through the command's `Call`), its waits and its copy.
struct RunHost<'a, 'b> {
    svc: &'a Services,
    call: &'a Call<'b>,
}

impl cli_runs::Host for RunHost<'_, '_> {
    type Err = Failure;
    /// The run machinery's refusal in core's shape, its state word one VibePing declares.
    fn refuse(&self, r: cli_runs::Refusal) -> Failure {
        let mut f = Failure::new(r.code, r.message);
        if let Some(p) = &r.path {
            f = f.with_path(p);
        }
        f.state = r.state.as_deref().and_then(|s| core::declared_state(&APP, s));
        f.detail = r.detail;
        f.items = r.items.into_iter().map(J::from).collect();
        f
    }
    fn read(&self, path: &Path, cap: u64, what: &'static str) -> Result<Vec<u8>, Failure> {
        self.call.read_input(what, path.as_os_str(), cap)
    }
    fn check_output(&self, path: &Path) -> Result<(), Failure> {
        run_file_place(path, self.svc).map(|_| ())
    }
    fn pause(&self, ms: u64) {
        self.svc.pause(ms, None)
    }
    fn spawn(&self, args: &[OsString], dir: &Path) -> Result<cli_runs::Process, String> {
        (self.svc.spawn)(args, dir)
    }
    fn alive(&self, pid: u32, started: Option<i64>) -> bool {
        (self.svc.alive)(pid, started)
    }
}

/// A usage error a command's body finds (exit 2, no result, no `--out`), in core's words.
fn late_usage(command: &str, sentence: &str) -> Failure {
    Failure::from(core::usage(&APP, Some(command), sentence, None))
}

// ---------- running: core's run and execute, the panic's mark, a refused copy ----------

/// A background run's `run` object, set once its copy has taken its file over (one run per
/// process): the panic's mark (`mark_failed`) writes the failed document with it. A static, never
/// a thread-local: the panic hook may run on another thread.
static LIVE_RUN: OnceLock<J> = OnceLock::new();

/// The runs folder and whether it is held as an elevated run's, set once before the command runs
/// (`run`), for a background copy core refuses before its body (`refused_copy`).
static RUNS_AT: OnceLock<(PathBuf, bool)> = OnceLock::new();

/// A background run's document as its run file holds it: the envelope of `run`.
fn run_document(result: &J, error: Option<&Failure>) -> String {
    core::render(&APP, guard::elevation(), Some("run"), Some(result), error)
}

/// Set once this process's run has begun pinging (`ping_run_with`): a panic's mark says so.
static PINGING: AtomicBool = AtomicBool::new(false);

/// What a background run's file says after a panic: failed (started when its pinging had begun),
/// with the panic's document's error.
fn failed_run_document(run: J, place: Option<String>) -> String {
    let f = Failure { detail: place, ..Failure::new("internal", INTERNAL) };
    run_document(&obj! { "summary" => "The run failed.", "state" => "failed", "started" => PINGING.load(Ordering::SeqCst), "run" => run }, Some(&f))
}

/// Core's panic hook, last (`App.on_panic`): a background run's file marked failed
/// (`cli_runs::panic_mark`: at most a second for a save already under way, then two small writes
/// with a quarter second of retries each, about a second and a half in all, and no save after
/// it), so status never shows it running for ever. It never waits for the run's lock.
fn mark_failed(at: Option<&str>) {
    if let Some(run) = LIVE_RUN.get() {
        cli_runs::panic_mark(failed_run_document(run.clone(), at.map(str::to_string)).as_bytes());
    }
}

/// Core refused the background copy before its body (`App.on_refused`: a usage error, a refused
/// output file): `start`, waiting for it, answers that refusal (`cli_runs::refuse_start`).
fn refused_copy(args: &[OsString], f: &Failure, _doc: &str) {
    let at = RUNS_AT.get().cloned();
    let (Some((dir, elevated)), Some(id)) = (at, args.get(1).and_then(|a| a.to_str()).filter(|s| args[0] == CHILD && cli_runs::is_id(s))) else { return };
    let mut r = cli_runs::Refusal::new(f.code, "The background run did not begin.");
    if let Some(s) = f.state {
        r = r.state(s);
    }
    cli_runs::refuse_start(&runs_config_at(dir, elevated), id, &r);
}

/// Live checks only: whether `VIBEPING_DEV_PANIC` names this stage (`start` before anything,
/// `twice`, `late`, `detached` once a background run has taken over its file).
#[cfg(feature = "dev-hooks")]
fn dev(stage: &str) -> bool {
    std::env::var_os("VIBEPING_DEV_PANIC").is_some_and(|v| v == stage)
}

/// The companion's entry from its `main`: the arguments after the exe's name and the real
/// services, built inside core's run (`cli_core::run`: the panic hook first, so a panic while
/// building them still answers; the document printed once). Hands back the exit code.
pub fn run(args: Vec<OsString>, services: impl FnOnce() -> Services) -> i32 {
    let code = core::run(&APP, services, |s| {
        let _ = RUNS_AT.set((s.runs(), s.protect_system));
        execute(&args, s)
    });
    // Live checks only: a panic on a leftover thread after the document is out.
    #[cfg(feature = "dev-hooks")]
    if dev("late") {
        let _ = std::thread::spawn(|| panic!("a late panic on purpose"));
        std::thread::sleep(Duration::from_millis(300));
    }
    code
}

/// The document's text and the exit code for these arguments (`cli_core::execute`: everything
/// `run` does but print): 0 did everything asked, 1 did not, 2 the line was wrong.
pub fn execute(args: &[OsString], svc: &Services) -> (String, i32) {
    // An own folder that is not on this PC (a profile kept on a server) is never opened: left out
    // of the folders the guard opens to protect, and an output inside it refused by its text.
    let (protected, off_pc) = guard::protected_on_pc(&own_folders(svc), svc.protect_system);
    let world = core::World { places: svc, probe: &*svc.probe, write: &guard::write_output, protected, elevated: svc.elevated, cwd: std::env::current_dir().unwrap_or_default() };
    if let Some(refused) = core::off_pc_refusal(&APP, args, &world, &off_pc) {
        return refused;
    }
    let now = svc.clock.wall_ms();
    core::execute(&APP, args, &world, |p| prepare(p, now), |(), call: &Call| body(call, svc))
}

/// How far from now a background copy's start or mark time may be (`--at`, `--mark`): a run starts
/// within a day (`--from` is today, a minute late at most), with an hour's baseline before it.
const COPY_TIMES_MS: i64 = 25 * 3600 * 1000;

/// What only VibePing knows about a line the table took: each host is an address or a name as
/// the list takes them (the list's own words for one that is not go to `detail`), and the copy
/// has its start time, its times within 25 hours of `now` (the wall clock, ms).
fn prepare(p: &core::Parsed, now: i64) -> Result<(), Usage> {
    #[cfg(feature = "dev-hooks")]
    {
        if dev("start") {
            panic!("a panic on purpose (VIBEPING_DEV_PANIC)");
        }
        if dev("twice") {
            let _other = std::thread::spawn(|| panic!("a second panic on purpose"));
            std::thread::sleep(Duration::from_millis(5));
            panic!("a panic on purpose (VIBEPING_DEV_PANIC)");
        }
    }
    if p.name() == "list" {
        // list save's hosts, as run takes them (a host named like a command is fine in a list).
        for k in 2..p.args.len() {
            host_arg(p.arg_str(k)?.unwrap_or_default(), false, "list")?;
        }
        return Ok(());
    }
    if p.name() != "run" {
        return Ok(());
    }
    let shown = p.started_by().unwrap_or("run");
    for k in 0..p.args.len() {
        host_arg(p.arg_str(k)?.unwrap_or_default(), true, shown)?;
    }
    for h in p.strs("--ref")? {
        host_arg(h, false, shown)?;
    }
    if p.started_by() == Some(CHILD) {
        let near = |o: &str| p.number(o).map(|n| i64::try_from(n).is_ok_and(|n| (n - now).abs() <= COPY_TIMES_MS));
        if near("--at") != Some(true) || near("--mark") == Some(false) {
            return Err(core::usage(&APP, Some(shown), "The background run was started with arguments it cannot read.", None));
        }
    }
    Ok(())
}

/// One host from the command line: an address or a name as the list takes them, one word. The
/// message is a fixed sentence; the list's own words for it (a range, a web address, a zone) go
/// to `detail`, the host as typed to `value`. A target named like a command (`start run run`
/// once pinged a host called "run") is refused.
fn host_arg(s: &str, target: bool, shown: &str) -> Result<(), Usage> {
    let bad = || core::usage(&APP, Some(shown), "That is not an address or a host name.", Some(OsStr::new(s)));
    if s.is_empty() || s.starts_with('#') || s.chars().any(|c| c.is_whitespace() || hosts::invisible(c)) {
        return Err(bad());
    }
    if target && APP.commands.iter().any(|c| !c.hidden && c.name == s) {
        return Err(core::usage(&APP, Some(shown), "A host may not be named like a command (start takes the command first: start run <hosts>).", Some(OsStr::new(s))));
    }
    let p = hosts::parse(s);
    if let Some(e) = p.errors.first() {
        return Err(bad().with_detail(e.strip_prefix("line 1: ").unwrap_or(e)));
    }
    if p.entries.len() != 1 {
        return Err(bad());
    }
    Ok(())
}

/// What the command came to (`help` and `version` are core's).
fn body(call: &Call, svc: &Services) -> Outcome<J> {
    let p = call.parsed();
    // The background runs live in VibePing's own runs folder (local data): one that is not on this
    // PC is refused before anything there is opened, and so is a portable copy's data folder that
    // is a link (`no_data_link`). (The saved lists are judged where they are read, `read_lists`.)
    let runs_folder = matches!((p.name(), p.started_by()), ("run", Some(_)) | ("status" | "stop" | "mark" | "set" | "reresolve" | "runs", _));
    if runs_folder && let Err(f) = own_here(&svc.paths.local_data).and_then(|_| svc.no_data_link()) {
        return Outcome::fail(f);
    }
    let r = match (p.name(), p.started_by()) {
        ("run", None) => return run_now(call, svc),
        ("run", Some(CHILD)) => return detached(call, svc),
        ("run", Some(_)) => start_run(call, svc),
        ("lists", _) => lists(call, svc),
        ("status", _) => status(call, svc),
        ("stop", _) => return stop(call, svc),
        ("mark", _) => return mark(call, svc),
        ("set", _) => return set(call, svc),
        ("reresolve", _) => return reresolve(call, svc),
        ("list", _) => list(call, svc),
        ("runs", _) => runs(call, svc),
        _ => return Outcome { result: None, error: None },
    };
    match r {
        Ok(j) => Outcome::ok(j),
        Err(f) => Outcome::fail(f),
    }
}

// ---------- paths: the family's shared guard (`cli_guard`) ----------
//
// Every path a caller gives becomes a `cli_guard::Checked` before anything opens or resolves it.
// Output files (`--out`, `--samples`, `--export`, `start --out`) are core's: their texts judged
// before anything is probed, then checked before the command runs, written with the guard's
// writer. Files VibePing reads (`--file`, `status <file>`, a run file, lists.json) go through
// core's reader (`Call::read_input`: the path rule, then the guard's capped reader). VibePing
// itself judges the run file's place as a background copy takes it or a recorded place is read
// (`run_file_place`), and the files a background run writes late (`recheck_output`). VibePing
// remembers no places of its own, so a share path passes only on a server this logon session has
// a drive letter mapped to (Windows' local table, read without a packet).

/// VibePing's places for the path rule: none remembered; the session's connections.
impl Places for Services {
    fn remembered(&self) -> Vec<String> {
        Vec::new()
    }
    fn connected(&self) -> Vec<String> {
        (self.connected)()
    }
}

/// The folders nothing is written into: VibePing's own that are on this PC (the guard opens them
/// to compare), and when elevated the system's (`cli_guard::protected_on_pc`). An own folder off
/// this PC is never opened: an output inside it is refused by its text
/// (`cli_core::off_pc_refusal`).
fn protected(svc: &Services) -> Protected {
    guard::protected_on_pc(&own_folders(svc), svc.protect_system).0
}

// ---------- VibePing's own folders off this PC (a profile kept on a server) ----------
//
// The exe names its folders without Windows checking that they are there
// (`host::paths_unverified`); their text is judged instead (`cli_guard::on_this_pc`: the path
// rule with no server known, then the guard's walk from the drive down, a junction judged by its
// target, nothing followed), and one that is not on this PC is never opened.

// The state word of a command that needs one of VibePing's own folders when that folder is not on
// this PC.
use core::PROFILE_OFF_PC;

/// VibePing's own folders (settings, local data), and the other place the window's folders could
/// be (installed or portable).
fn own_folders(svc: &Services) -> Vec<PathBuf> {
    let mut own = vec![svc.paths.config.clone(), svc.paths.local_data.clone()];
    own.extend(svc.also.iter().cloned());
    own
}

/// The refusal of a command that needs one of VibePing's own folders (`folder`: the settings for
/// the saved lists, the local data for the runs folder) when it is not on this PC; nothing there
/// is opened.
fn own_here(folder: &Path) -> Result<(), Failure> {
    if guard::on_this_pc(folder) {
        return Ok(());
    }
    Err(Failure::refused("VibePing's own folder is not on this PC (a profile kept on a server), so it was not opened.", PROFILE_OFF_PC).with_path(folder))
}

/// A file a background run writes late (its samples file when it starts, its export when it
/// ends, hours after `start` checked them): the output rule once more (what is there is the
/// no-replace move's to judge), right before it is put in place.
fn recheck_output(c: &Checked, option: &str, svc: &Services) -> Result<(), Failure> {
    guard::check_output(c, &[".csv"], true, &protected(svc), &*svc.probe).map_err(|r| core::file_refusal(&APP, option, &[".csv"], &c.shown(), r))
}

/// A path as documents show it (the path as the guard shows a checked one: no verbatim prefix),
/// for a run file's place; as it is when the path rule takes it not.
fn shown(p: &Path, svc: &Services) -> PathBuf {
    guard::check_path(p, &std::env::current_dir().unwrap_or_default(), svc).map(|c| c.shown()).unwrap_or_else(|_| p.to_path_buf())
}

/// A run file's place, as its background copy is about to take it over (the internal command's
/// file argument, which anyone can type) or as the run machinery is about to read a place it
/// recorded (a file there is fine): the path rule first, then the output rule for `start --out`
/// with a file allowed, except that the runs folder's own `<id>.json` is VibePing writing its own
/// data (its folder is the runs folder by the file system, both ways).
fn run_file_place(p: &Path, svc: &Services) -> Result<Checked, Failure> {
    let refused = |r: guard::Refusal| core::file_refusal(&APP, "run file", &[".json"], p, r);
    let cwd = std::env::current_dir().unwrap_or_default();
    let c = guard::check_path(p, &cwd, svc).map_err(refused)?;
    let own_name = c.as_path().file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).is_some_and(cli_runs::is_id);
    let runs = svc.runs();
    if own_name && let Some(folder) = c.parent() {
        // A folder that cannot be told is refused, never taken for "not the runs folder".
        let is_runs = guard::inside(&folder, std::slice::from_ref(&runs)).map_err(refused)? && guard::contains(&folder, std::slice::from_ref(&runs)).map_err(refused)?;
        if is_runs {
            // The family rule: a probe with no answer is a refusal (`unknown_folder`).
            return match (svc.probe)(&folder) {
                guard::Probe::Folder => Ok(c),
                guard::Probe::Unknown => Err(refused(guard::Refusal::UnknownFolder)),
                guard::Probe::Elsewhere => Err(refused(guard::Refusal::LinkElsewhere)),
                guard::Probe::Missing | guard::Probe::File | guard::Probe::Device => Err(refused(guard::Refusal::NoFolder)),
            };
        }
    }
    guard::check_output(&c, &[".json"], true, &protected(svc), &*svc.probe).map_err(refused)?;
    Ok(c)
}

// ---------- --from ----------

/// Why `--from` names no moment to wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotAt {
    /// More than a minute ago (never silently tomorrow).
    Past,
    /// A time the clocks skip today (summer time begins).
    Missing,
}

/// When a run asked to start at `sod` (seconds of the local day) starts, on the wall clock: the
/// local time today turned into a real moment by the zone's own rules (`from_local`), so the wait
/// is right on a day the clocks change; now when that moment is at most a minute past, also just
/// after midnight (yesterday's time then); an error when it is longer ago or does not exist today.
pub fn start_at(sod: u32, wall_now: i64, to_local: ToLocal, from_local: crate::clock::FromLocal) -> Result<i64, NotAt> {
    let now = to_local(wall_now);
    let (h, m, s) = ((sod / 3600) as u8, (sod % 3600 / 60) as u8, (sod % 60) as u8);
    // The wanted time on a day (days since 1970 of the local date); None when the clocks skip it
    // that day (turned back, it reads as another time).
    let on = |days: i64| -> Option<i64> {
        let d = crate::clock::utc(days * 86_400_000);
        let l = crate::clock::Local { year: d.year, month: d.month, day: d.day, hour: h, minute: m, second: s, offset_min: 0 };
        let w = from_local(&l)?;
        let back = to_local(w);
        (back.day == l.day && back.hour == h && back.minute == m && back.second == s).then_some(w)
    };
    let now_s = wall_now - wall_now.rem_euclid(1000);
    let today = crate::clock::days_from_civil(now.year as i64, now.month as i64, now.day as i64);
    if let Some(y) = on(today - 1)
        && y <= now_s
        && now_s - y <= 60_000
    {
        return Ok(wall_now);
    }
    let t = on(today).ok_or(NotAt::Missing)?;
    match now_s - t {
        d if d > 60_000 => Err(NotAt::Past),
        d if d >= 0 => Ok(wall_now),
        _ => Ok(t),
    }
}

// ---------- the run worked out ----------

/// A run worked out: its hosts (targets first, then the reference hosts), how to ping them.
#[derive(Clone, Debug)]
struct Prepared {
    entries: Vec<Entry>,
    /// Per entry: a reference host.
    refs: Vec<bool>,
    family: Family,
    interval_ms: u32,
    for_ms: u64,
    samples: Option<Checked>,
    export: Option<Checked>,
    outages: usize,
    /// The samples and export files may replace one already there (`--overwrite`).
    overwrite: bool,
}

/// The run's hosts and settings from the line (`call.parsed()`), the files read through core's
/// reader and the output files as core checked them: the hosts named, the list file's, the saved
/// list's (with its interval and family unless given), the reference hosts; duplicates merged as
/// the list merges them. `shown`: the command for a usage error.
fn work_out(call: &Call, svc: &Services, shown: &str) -> Result<Prepared, Failure> {
    let p = call.parsed();
    let list = match p.str("--list").map_err(Failure::from)? {
        Some(name) => {
            let lists = read_lists(call, svc)?;
            Some(lists.find(name).cloned().ok_or_else(|| Failure::new("not_found", "There is no saved list of that name.").with_value(OsStr::new(name)))?)
        }
        None => None,
    };
    let file_text = match p.text("--file") {
        Some(v) => {
            let bytes = call.read_input("--file", v, LIST_FILE_CAP)?;
            let text = crate::controller::decode(&bytes).map_err(|e| Failure::refused("That list file is not text VibePing can read.", "not_text").with_path(Path::new(v)).with_detail(e))?;
            let parsed = hosts::parse(&text);
            if !parsed.errors.is_empty() {
                return Err(Failure::refused("The list file cannot be used, as the window would not use it either.", "bad_list").with_path(Path::new(v)).with_detail(parsed.note()));
            }
            Some(text)
        }
        None => None,
    };
    let hosts: Vec<&str> = (0..p.args.len()).filter_map(|k| p.args[k].to_str()).collect();
    let refs = p.strs("--ref").map_err(Failure::from)?;
    let mut lines: Vec<&str> = hosts.clone();
    if let Some(t) = &file_text {
        lines.extend(t.lines());
    }
    if let Some(l) = &list {
        lines.extend(l.text.lines());
    }
    let targets = lines.len();
    lines.extend(refs.iter().copied());
    let parsed = hosts::parse(&lines.join("\n"));
    if parsed.entries.len() > hosts::MAX_HOSTS {
        return Err(late_usage(shown, "A run takes at most 100 hosts.").with_detail(format!("{} hosts", parsed.entries.len())));
    }
    if !parsed.errors.is_empty() {
        let name = list.as_ref().map(|l| l.name.as_str()).unwrap_or_default();
        return Err(Failure::refused("The hosts cannot be used, as the window would not use them either.", "bad_list").with_value(OsStr::new(name)).with_detail(parsed.note()));
    }
    let is_ref = |line: usize| line > targets;
    for &(line, kept) in &parsed.merged {
        if is_ref(line) != is_ref(kept) {
            let e = parsed.entries.iter().find(|e| e.line == kept).map(|e| e.host.clone()).unwrap_or_default();
            return Err(late_usage(shown, "A host is named both as a host and as a reference host.").with_value(OsStr::new(&e)));
        }
    }
    let refs: Vec<bool> = parsed.entries.iter().map(|e| is_ref(e.line)).collect();
    if refs.iter().all(|&r| r) {
        return Err(late_usage(shown, "A run needs at least one host besides the reference hosts."));
    }
    let family = match p.word("--family").filter(|_| p.given("--family")) {
        Some("4") => Some(Family::V4),
        Some("6") => Some(Family::V6),
        Some(_) => Some(Family::Auto),
        None => None,
    };
    let family = family.or(list.as_ref().map(|l| l.family())).unwrap_or_default();
    let given_interval = p.duration("--interval").filter(|_| p.given("--interval")).map(|d| d.as_millis() as u32);
    let interval_ms = given_interval.or(list.as_ref().map(|l| l.interval_ms)).unwrap_or(DEFAULT_INTERVAL_MS);
    let for_ms = p.duration("--for").map_or(DEFAULT_FOR_MS, |d| d.as_millis() as u64);
    // A window shorter than one interval leaves hosts without a single probe: it could say
    // nothing about them.
    if interval_ms as u64 > for_ms {
        return Err(late_usage(shown, "The interval is longer than the window (--for), so some hosts would get no ping at all.").with_detail(format!("interval {interval_ms} ms, window {for_ms} ms")));
    }
    let outages = p.number("--outages").map_or(DEFAULT_OUTAGES, |n| n as usize);
    let checked = |o: &str| call.file(o).map(|f| f.path.clone());
    Ok(Prepared { entries: parsed.entries, refs, family, interval_ms, for_ms, samples: checked("--samples"), export: checked("--export"), outages, overwrite: call.overwrite })
}

/// The most lists.json may hold: 200 lists of at most 64 KB each, and room for the JSON around them.
const LISTS_CAP: u64 = 16 * 1024 * 1024;

/// lists.json, read only: as the window shows it (sanitized), empty when there is none. Never
/// through `prefs::Store`, whose load tidies the folder.
fn read_lists(call: &Call, svc: &Services) -> Result<Lists, Failure> {
    // A settings folder that is not on this PC (a profile kept on a server) is never opened.
    own_here(&svc.paths.config)?;
    // Nor is a portable copy's data folder that is a link (or has one as its config or local).
    svc.no_data_link()?;
    let path = svc.paths.config.join("lists.json");
    // VibePing's own file, still through the path rule and the capped reader.
    let bytes = match call.read_input("saved lists", path.as_os_str(), LISTS_CAP) {
        Ok(b) => b,
        Err(f) if f.code == "not_found" => return Ok(Lists::default()),
        Err(f) => return Err(f),
    };
    serde_json::from_slice::<Lists>(&bytes).map(Lists::sanitized).map_err(|_| Failure::new("io", "The saved lists' file is damaged, so its lists cannot be read.").with_state("damaged").with_path(&path))
}

fn family_word(f: Family) -> &'static str {
    match f {
        Family::Auto => "auto",
        Family::V4 => "4",
        Family::V6 => "6",
    }
}

// ---------- lists ----------

fn list_json(l: &SavedList) -> J {
    let hosts: Vec<J> = hosts::parse(&l.text).entries.iter().map(|e| obj! { "host" => e.host.as_str(), "label" => (!e.label.is_empty()).then_some(e.label.as_str()) }).collect();
    obj! { "name" => l.name.as_str(), "interval_ms" => l.interval_ms, "family" => family_word(l.family()), "hosts" => hosts }
}

fn lists(call: &Call, svc: &Services) -> Result<J, Failure> {
    let ls = read_lists(call, svc)?;
    let all: Vec<J> = ls.lists.iter().map(list_json).collect();
    Ok(obj! { "lists" => all })
}

/// A failure with the guard's word as its state, unless that word is an error code itself (`io`,
/// `not_found`: the code says it; `busy` becomes the code).
fn state_of(f: Failure, word: &'static str) -> Failure {
    match word {
        "io" | "not_found" => f,
        "busy" => Failure { code: "busy", ..f },
        w => f.with_state(w),
    }
}

/// The lock a companion takes beside lists.json while it changes the file, so two command lines
/// never write over each other's change. The window's store takes the same lock for each write
/// (`prefs::cross_lock`, waiting up to 2 s), so a window's save and a command line's change are
/// never written at once.
const LISTS_LOCK: &str = "lists.json.lock";

/// `list save|delete <name>`: the window's Save as and Delete (`Lists::save_as` replacing by name,
/// `Lists::delete`: the changes the window's `save_confirm` and `ask_yes` put onto lists.json),
/// put onto a fresh read of the file and written whole. The settings folder is held as itself
/// (`guard::own_folder`: nothing through a link); lists.json is read once by that handle, and
/// the bytes parsed are the bytes changed. Missing: the change goes onto no lists (the folder is
/// made, as the window's first save makes it). Damaged, garbled or over the cap: refused, never
/// written over (the window keeps such a file aside and says so). `last` (the window's board as
/// last applied) is left as it is.
fn list(call: &Call, svc: &Services) -> Result<J, Failure> {
    let p = call.parsed();
    let what = p.arg_str(0).map_err(Failure::from)?.unwrap_or_default();
    let given = p.arg_str(1).map_err(Failure::from)?.unwrap_or_default();
    let name = list_name(given);
    if name.is_empty() {
        return Err(late_usage("list", "A list needs a name with something visible in it.").with_value(OsStr::new(given)));
    }
    let save = what == "save";
    let hosts: Vec<&str> = (2..p.args.len()).filter_map(|k| p.args[k].to_str()).collect();
    if !save && (!hosts.is_empty() || ["--file", "--interval", "--family"].iter().any(|o| p.given(o))) {
        return Err(late_usage("list", "list delete takes only the list's name."));
    }
    // save: the list worked out (and refused as the window would) before anything is opened.
    let wanted = if save {
        if hosts.is_empty() && !p.given("--file") {
            return Err(late_usage("list", "list save needs the hosts, --file or both."));
        }
        let mut text = hosts.join("\n");
        if let Some(v) = p.text("--file") {
            let bytes = call.read_input("--file", v, LIST_FILE_CAP)?;
            let file = crate::controller::decode(&bytes).map_err(|e| Failure::refused("That list file is not text VibePing can read.", "not_text").with_path(Path::new(v)).with_detail(e))?;
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&file);
        }
        let parsed = hosts::parse(&text);
        if !parsed.errors.is_empty() {
            return Err(Failure::refused("The hosts cannot be saved, as the window would not take them either.", "bad_list").with_detail(parsed.note()));
        }
        if parsed.entries.is_empty() {
            return Err(Failure::refused("The hosts cannot be saved: there is no host in them.", "bad_list"));
        }
        if parsed.entries.len() > hosts::MAX_HOSTS {
            return Err(late_usage("list", "A list takes at most 100 hosts.").with_detail(format!("{} hosts", parsed.entries.len())));
        }
        let family = match p.word("--family").filter(|_| p.given("--family")) {
            Some("4") => Some(Family::V4),
            Some("6") => Some(Family::V6),
            Some(_) => Some(Family::Auto),
            None => None,
        };
        let interval = p.duration("--interval").filter(|_| p.given("--interval")).map(|d| d.as_millis() as u32);
        Some((text, family, interval))
    } else {
        None
    };
    // The settings folder: not on this PC is never opened; held as itself, made when missing.
    own_here(&svc.paths.config)?;
    svc.make_data_root()?;
    let folder = guard::own_folder(&svc.paths.config, &[], true).map_err(|r| match r {
        guard::WalkRefusal::Missing { .. } => Failure::new("not_found", "VibePing's settings folder is not there and could not be made, so nothing was changed.").with_path(&svc.paths.config),
        r => Failure::refused("VibePing's settings folder could not be walked to as itself, so nothing was changed.", r.word()).with_path(&svc.paths.config),
    })?;
    // Held by the window or another command line, or just being let go by one: busy.
    let _lock = folder.lock_or_busy(LISTS_LOCK).map_err(|e| match e {
        guard::AtError::Busy => Failure::new("busy", "The window or another command line is saving the saved lists right now, so nothing was changed.").with_state("lists_busy"),
        e => state_of(Failure::new("io", "The saved lists could not be locked for the change, so nothing was changed."), e.word()),
    })?;
    let path = svc.paths.config.join("lists.json");
    let damaged = || Failure::refused("The saved lists' file is damaged, so nothing was changed (the window keeps it aside and says so).", "damaged").with_path(&path);
    let mut ls = match folder.read_capped("lists.json", LISTS_CAP) {
        Ok(bytes) => serde_json::from_slice::<Lists>(&bytes).map(Lists::sanitized).map_err(|_| damaged())?,
        Err(guard::ReadRefusal::Missing) => Lists::default(),
        Err(guard::ReadRefusal::TooBig) => return Err(damaged()),
        Err(e) => return Err(state_of(Failure::new("io", "The saved lists' file could not be read, so nothing was changed."), e.word()).with_path(&path)),
    };
    let (shown, replaced, summary) = match wanted {
        Some((text, family, interval)) => {
            let old = ls.find(&name).cloned();
            let family = family.map(|f| f.key().to_string()).or(old.as_ref().map(|o| o.family.clone())).unwrap_or_else(|| "auto".into());
            let interval_ms = interval.or(old.as_ref().map(|o| o.interval_ms)).unwrap_or(DEFAULT_INTERVAL_MS);
            if !ls.save_as(SavedList { name: name.clone(), text, family, interval_ms }) {
                return Err(Failure::refused("There are 200 saved lists, so a list of a new name cannot be saved (delete one first).", "full").with_value(OsStr::new(&name)));
            }
            let saved = ls.find(&name).cloned().ok_or_else(|| Failure::new("internal", INTERNAL))?;
            let n = hosts::parse(&saved.text).entries.len();
            let summary = format!("{} the list {} with {n} host{}.", if old.is_some() { "Replaced" } else { "Saved" }, clean(&saved.name), if n == 1 { "" } else { "s" });
            (saved, Some(old.is_some()), summary)
        }
        None => {
            let gone = ls.find(&name).cloned().ok_or_else(|| Failure::new("not_found", "There is no saved list of that name.").with_value(OsStr::new(given)))?;
            ls.delete(&name);
            let summary = format!("Deleted the list {}.", clean(&gone.name));
            (gone, None, summary)
        }
    };
    let body = serde_json::to_vec_pretty(&ls).map_err(|_| Failure::new("internal", INTERNAL))?;
    folder.write("lists.json", &body, true).map_err(|e| state_of(Failure::new("io", "The saved lists could not be written, so nothing was changed."), e.word()).with_path(&path))?;
    let mut result = J::result(summary, vec![("list", list_json(&shown))]);
    if let Some(r) = replaced {
        result.set("replaced", r);
    }
    Ok(result)
}

// ---------- the report: what a run says, built live or rebuilt from a file ----------

/// A run's answer as typed fields: `run` builds it from the engine, `status` and `runs` rebuild
/// it from a run file (every field re-validated, `Report::from_value`), and both print it with
/// the same code and regenerate `summary` from its numbers, so a file's own text never gets out.
#[derive(Clone, Debug, PartialEq)]
struct Report {
    /// A background run's state; None for a foreground `run`.
    state: Option<RunState>,
    /// The pinging has begun.
    started: bool,
    run: Option<RunMeta>,
    window: Option<Window>,
    hosts: Vec<HostRep>,
    change_window: Option<CwRep>,
    /// A background run's change windows before the newest (`change_window`): the first ones,
    /// and how many there were.
    earlier_windows: Vec<CwRep>,
    earlier_windows_total: u64,
    marks: Vec<MarkRep>,
    marks_total: u64,
    /// A background run: interval changes it took (`set`), and addresses that changed when its
    /// names were looked up again (`reresolve`).
    interval_changes: u64,
    address_changes: u64,
    slept_ms: u64,
    /// Probes that could not leave this computer (the network adapter off, no route, no ICMP
    /// service for a family): how many, and the newest one's status and whether its host is IPv6.
    /// The window says the same in a toast; they count as lost.
    local: Option<(u64, u32, bool)>,
    /// Nothing more could be pinged (the run failed after it began).
    fatal: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct RunMeta {
    id: String,
    file: PathBuf,
    pid: Option<u32>,
    /// The process's start, ms since 1970: with `pid` it names the process.
    pid_started: Option<i64>,
    from: Option<String>,
    to: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Window {
    from: String,
    to: String,
    interval_ms: u32,
}

#[derive(Clone, Debug, PartialEq)]
struct HostRep {
    host: String,
    label: Option<String>,
    reference: bool,
    address: Option<String>,
    sent: u64,
    received: u64,
    late: u64,
    skipped: u64,
    /// Pings that had neither an answer nor a timeout when the pinging ended: not in `sent`.
    still_out: u64,
    /// Answered pings sent after one of those: not in `sent` either.
    answered_uncounted: u64,
    rtt: Rtt,
    state: State,
    /// Losses of one or two probes in a row ("lost 2 probes"): how many, and probes lost so.
    drops: u64,
    drops_lost: u64,
    /// The first `--outages` outages.
    outages: Vec<OutRep>,
    outages_total: u64,
    outage_ms: u64,
    lost_in_outages: u64,
    /// The longest outage: its length and start.
    longest: Option<(u64, String)>,
    note: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rtt {
    min: Option<f64>,
    median: Option<f64>,
    avg: Option<f64>,
    p95: Option<f64>,
    max: Option<f64>,
    jitter: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
struct OutRep {
    from: String,
    to: Option<String>,
    duration_ms: u64,
    lost: u64,
    ongoing: bool,
    refs_down: Vec<String>,
    refs_down_total: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct CwRep {
    from: String,
    to: Option<String>,
    outages: u64,
    outage_ms: u64,
    hosts: Vec<CwHost>,
}

#[derive(Clone, Debug, PartialEq)]
struct CwHost {
    host: String,
    before: Option<Snap>,
    after: Option<Snap>,
}

/// A host's numbers at a mark, as the window's log line has them: state, median of the last 20
/// probes' replies, loss over the last 100, and at the end its outages inside the window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Snap {
    state: State,
    median_ms: Option<f64>,
    loss_pct: Option<f64>,
    outages: Option<(u64, u64)>,
}

#[derive(Clone, Debug, PartialEq)]
struct MarkRep {
    start: bool,
    asked: String,
    outcome: &'static str,
}

/// What a run answers a mark (`mark`'s `error.state` when it is not `taken`).
const MARK_OUTCOMES: [&str; 6] = ["taken", "mark_late", "window_open", "no_window", "not_started", "unreadable"];

/// The words a host's `note` may hold (why it has no address): the engine's, with the system's
/// own words after "lookup failed" left out when rebuilt or summarised.
const NOTES: [&str; 5] = ["no such name", "no IPv4 address", "no IPv6 address", "no address", "lookup failed"];

fn state_word(s: State) -> String {
    s.word().replace(' ', "_")
}

fn state_parse(w: &str) -> Option<State> {
    [State::Down, State::Dropping, State::Slow, State::Answering, State::Unresolved, State::NotStarted].into_iter().find(|s| state_word(*s) == w)
}

/// A note in its fixed words ("lookup failed (the system's words)" is "lookup failed").
fn note_fixed(n: &str) -> Option<&'static str> {
    NOTES.iter().copied().find(|w| n == *w || (*w == "lookup failed" && n.starts_with("lookup failed (") && n.ends_with(')')))
}

/// Milliseconds with three decimals, from microseconds.
fn ms3(us: u64) -> f64 {
    us as f64 / 1000.0
}


/// "1.58", "25", "0.5": a percentage as the summary says it.
fn pct_text(p: f64) -> String {
    let s = format!("{p:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// `2026-11-23T14:00:00+01:00`, exactly: what every time in a report is.
fn iso_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let d = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let n = |r: std::ops::Range<usize>| s[r].parse::<u32>().unwrap_or(99);
    b.len() == 25 && d(0..4) && b[4] == b'-' && d(5..7) && b[7] == b'-' && d(8..10) && b[10] == b'T' && d(11..13) && b[13] == b':' && d(14..16) && b[16] == b':' && d(17..19) && matches!(b[19], b'+' | b'-') && d(20..22) && b[22] == b':' && d(23..25)
        && (1..=12).contains(&n(5..7)) && (1..=31).contains(&n(8..10)) && n(11..13) < 24 && n(14..16) < 60 && n(17..19) < 60 && n(20..22) <= 14 && n(23..25) < 60
}

/// "14:03:11" of a report's time.
fn time_of(iso: &str) -> &str {
    iso.get(11..19).unwrap_or_default()
}

impl HostRep {
    fn lost(&self) -> u64 {
        self.sent - self.received
    }

    fn loss_pct(&self) -> Option<f64> {
        core::pct(self.lost(), self.sent)
    }

    /// An address and at least one counted probe.
    fn pinged(&self) -> bool {
        self.address.is_some() && self.sent > 0
    }

    /// Why a host with an address has no counted ping, in a sentence that `who` begins; `live`: of
    /// a run still going on.
    fn uncounted(&self, who: &str, live: bool) -> String {
        match (self.answered_uncounted, self.still_out) {
            _ if live => format!("{who}: no ping answered or sent yet."),
            (1, _) => format!("{who} answered 1 ping, but an earlier one was still out when the window ended, so it is not counted."),
            (n @ 2.., _) => format!("{who} answered {n} pings, but an earlier one was still out when the window ended, so none are counted."),
            (0, 0) => format!("{who} got no ping in the window."),
            (0, 1) => format!("{who} had not answered 1 ping when the window ended, so it is not counted."),
            (0, n) => format!("{who} had not answered {n} pings when the window ended, so they are not counted."),
        }
    }

    fn note_text(&self) -> &'static str {
        self.note.as_deref().and_then(note_fixed).unwrap_or("no address")
    }

    fn json(&self) -> J {
        let outages: Vec<J> = self
            .outages
            .iter()
            .map(|o| obj! { "from" => o.from.as_str(), "to" => o.to.clone(), "duration_ms" => o.duration_ms, "lost" => o.lost, "ongoing" => o.ongoing, "references_down" => o.refs_down.iter().map(|h| J::from(h.as_str())).collect::<Vec<J>>(), "references_down_total" => o.refs_down_total })
            .collect();
        let r = &self.rtt;
        obj! {
            "host" => self.host.as_str(),
            "label" => self.label.clone(),
            "role" => if self.reference { "reference" } else { "target" },
            "address" => self.address.clone(),
            "sent" => self.sent,
            "received" => self.received,
            "lost" => self.lost(),
            "loss_pct" => self.loss_pct(),
            "late" => self.late,
            "skipped" => self.skipped,
            "still_out" => self.still_out,
            "answered_uncounted" => self.answered_uncounted,
            "rtt_ms" => obj! { "min" => r.min, "median" => r.median, "avg" => r.avg, "p95" => r.p95, "max" => r.max, "jitter" => r.jitter },
            "state_at_end" => state_word(self.state),
            "drops" => obj! { "count" => self.drops, "lost" => self.drops_lost },
            "outages_total" => self.outages_total,
            "outage_ms" => self.outage_ms,
            "lost_in_outages" => self.lost_in_outages,
            "longest_outage" => self.longest.as_ref().map(|(d, f)| obj! { "duration_ms" => *d, "from" => f.as_str() }),
            "outages" => outages,
            "note" => self.note.clone(),
        }
    }
}

impl CwRep {
    fn json(&self) -> J {
        let hosts: Vec<J> = self.hosts.iter().map(|h| obj! { "host" => h.host.as_str(), "before" => h.before.map(|s| s.json()), "after" => h.after.map(|s| s.json()) }).collect();
        obj! { "from" => self.from.as_str(), "to" => self.to.clone(), "ongoing" => self.to.is_none(), "outages" => self.outages, "outage_ms" => self.outage_ms, "hosts" => hosts }
    }
}

impl Snap {
    fn json(&self) -> J {
        let mut v = obj! { "state" => state_word(self.state), "median_ms" => self.median_ms, "loss_pct" => self.loss_pct };
        if let Some((n, ms)) = self.outages {
            v.set("outages", n);
            v.set("outage_ms", ms);
        }
        v
    }
}

impl Report {
    /// The result: `summary` first, then a background run's state and `run`, the window, the
    /// totals, the hosts, the change window, the marks.
    fn json(&self) -> J {
        let mut v = obj! { "summary" => self.summary() };
        if let Some(s) = self.state {
            v.set("state", s.word());
            v.set("started", self.started);
        }
        if let Some(m) = &self.run {
            let mut r = obj! { "id" => m.id.as_str(), "file" => m.file.to_string_lossy().into_owned(), "pid" => m.pid, "pid_started" => m.pid_started, "from" => m.from.clone(), "to" => m.to.clone() };
            if m.file.to_str().is_none() {
                r.set("lossy", true);
            }
            v.set("run", r);
        }
        if let Some(w) = &self.window {
            v.set("window", obj! { "from" => w.from.as_str(), "to" => w.to.as_str(), "interval_ms" => w.interval_ms });
        }
        v.set("totals", self.totals());
        v.set("hosts", self.hosts.iter().map(HostRep::json).collect::<Vec<J>>());
        if let Some(cw) = &self.change_window {
            v.set("change_window", cw.json());
        }
        if self.state.is_some() {
            v.set("earlier_change_windows", self.earlier_windows.iter().map(CwRep::json).collect::<Vec<J>>());
            v.set("earlier_change_windows_total", self.earlier_windows_total);
            v.set("marks", self.marks.iter().map(|m| obj! { "mark" => if m.start { "start" } else { "end" }, "asked" => m.asked.as_str(), "outcome" => m.outcome }).collect::<Vec<J>>());
            v.set("marks_total", self.marks_total);
            v.set("interval_changes", self.interval_changes);
            v.set("address_changes", self.address_changes);
        }
        v.set("local_failures", self.local.map(|(n, st, v6)| obj! { "count" => n, "status" => st, "ipv6" => v6, "reason" => crate::icmp::words(st, v6) }));
        v.set("slept_ms", self.slept_ms);
        v
    }

    /// The strip's numbers: hosts by state, outages in all and the longest.
    fn totals(&self) -> J {
        let n = |s: State| self.hosts.iter().filter(|h| h.state == s).count();
        let refs = self.hosts.iter().filter(|h| h.reference).count();
        obj! {
            "hosts" => self.hosts.len(),
            "targets" => self.hosts.len() - refs,
            "references" => refs,
            "answering" => n(State::Answering),
            "slow" => n(State::Slow),
            "dropping" => n(State::Dropping),
            "down" => n(State::Down),
            "unresolved" => n(State::Unresolved),
            "not_started" => n(State::NotStarted),
            "outages" => self.hosts.iter().map(|h| h.outages_total).sum::<u64>(),
            "longest_ms" => self.hosts.iter().filter_map(|h| h.longest.as_ref().map(|l| l.0)).max(),
        }
    }

    /// One or two plain sentences from the numbers: the hosts' losses and outages, the reference
    /// hosts, the change window, a sleep. Names are cleaned (`clean`: no invisible characters, at
    /// most 255); nothing else from outside is quoted.
    fn summary(&self) -> String {
        // A run that failed without numbers (a panic's mark): no more to say.
        if self.state == Some(RunState::Failed) && self.hosts.is_empty() {
            return "The run failed.".into();
        }
        if self.fatal {
            return "The run failed: nothing more could be pinged.".into();
        }
        if !self.started {
            let at = self.window.as_ref().map(|w| time_of(&w.from).to_string()).unwrap_or_default();
            return match self.state {
                Some(RunState::Stopped) => "The run was stopped before it started.".into(),
                Some(RunState::Waiting | RunState::Running) => format!("The run starts at {at}."),
                _ => "The run could not start.".into(),
            };
        }
        let name = |h: &HostRep| clean(&h.host);
        // A run still going on speaks of the run so far; only the finished document speaks of
        // the window.
        let live = self.state.is_some_and(RunState::going);
        let so_far = if live { " so far" } else { "" };
        let targets: Vec<&HostRep> = self.hosts.iter().filter(|h| !h.reference).collect();
        let refs: Vec<&HostRep> = self.hosts.iter().filter(|h| h.reference).collect();
        // A run that was stopped or failed says so first (the family rule), its numbers after.
        let mut s = match self.state {
            Some(RunState::Stopped) => "The run was stopped before its end. ".to_string(),
            Some(RunState::Failed) => "The run failed. ".to_string(),
            _ => String::new(),
        };
        if let [t] = targets[..] {
            s.push_str(&one_host(t, live));
        } else {
            let pinged: Vec<&&HostRep> = targets.iter().filter(|h| h.pinged()).collect();
            let lossy: Vec<&&&HostRep> = pinged.iter().filter(|h| h.lost() > 0).collect();
            if let ([one], true) = (&pinged[..], lossy.is_empty()) {
                s.push_str(&one_host(one, live));
            } else if lossy.is_empty() && !pinged.is_empty() {
                s.push_str(&format!("All {} hosts answered every ping{so_far}.", pinged.len()));
            } else if !lossy.is_empty() {
                let mut named: Vec<String> = lossy.iter().take(5).map(|h| format!("{} {} of {} ({} %)", name(h), h.lost(), h.sent, pct_text(h.loss_pct().unwrap_or(0.0)))).collect();
                if lossy.len() > 5 {
                    named.push(format!("and {} more", lossy.len() - 5));
                }
                s.push_str(&format!("{} of {} hosts lost pings{so_far}: {}.", lossy.len(), pinged.len(), named.join(", ")));
            }
            for h in targets.iter().filter(|h| h.address.is_none()) {
                s.push_str(&format!(" {} could not be pinged: {}.", name(h), h.note_text()));
            }
            for h in targets.iter().filter(|h| h.address.is_some() && h.sent == 0) {
                s.push_str(&format!(" {}", h.uncounted(&name(h), live)));
            }
        }
        if !refs.is_empty() {
            // "Throughout" only for hosts that were pinged at all.
            if refs.iter().all(|h| h.pinged() && h.lost() == 0) {
                s.push_str(match (refs.len(), live) {
                    (1, false) => " The reference host answered throughout.",
                    (2, false) => " Both reference hosts answered throughout.",
                    (_, false) => " All reference hosts answered throughout.",
                    (1, true) => " The reference host has answered every ping so far.",
                    (2, true) => " Both reference hosts have answered every ping so far.",
                    (_, true) => " All reference hosts have answered every ping so far.",
                });
            } else {
                for h in &refs {
                    if h.address.is_none() {
                        s.push_str(&format!(" Reference host {} could not be pinged: {}.", name(h), h.note_text()));
                    } else if h.sent == 0 {
                        s.push_str(&format!(" {}", h.uncounted(&format!("Reference host {}", name(h)), live)));
                    } else if h.lost() > 0 {
                        let outages = match h.outages_total {
                            0 => String::new(),
                            1 => " in one outage".to_string(),
                            n => format!(" in {n} outages"),
                        };
                        s.push_str(&format!(" Reference host {} lost {} of {} pings{so_far} ({} %){outages}.", name(h), h.lost(), h.sent, pct_text(h.loss_pct().unwrap_or(0.0))));
                    }
                }
            }
        }
        if let Some(cw) = &self.change_window {
            let o = match cw.outages {
                0 => "no outages".to_string(),
                1 => format!("1 outage, {} in all", crate::clock::duration(cw.outage_ms)),
                n => format!("{n} outages, {} in all", crate::clock::duration(cw.outage_ms)),
            };
            match &cw.to {
                Some(t) => s.push_str(&format!(" The change window from {} to {}: {o}.", time_of(&cw.from), time_of(t))),
                None => s.push_str(&format!(" The change window, open since {}: {o} so far.", time_of(&cw.from))),
            }
            match self.earlier_windows_total {
                0 => {}
                1 => s.push_str(" One change window before it has its own numbers in earlier_change_windows."),
                n if n > self.earlier_windows.len() as u64 => s.push_str(&format!(" {n} change windows came before it; the first {} have their own numbers in earlier_change_windows.", self.earlier_windows.len())),
                n => s.push_str(&format!(" {n} change windows before it have their own numbers in earlier_change_windows.")),
            }
        }
        match self.address_changes {
            0 => {}
            1 => s.push_str(" One address changed when the names were looked up again."),
            n => s.push_str(&format!(" {n} addresses changed when the names were looked up again.")),
        }
        match self.local {
            Some((1, st, v6)) => s.push_str(&format!(" One probe could not leave this computer: {}. It counts as lost.", crate::icmp::words(st, v6))),
            Some((n, st, v6)) => s.push_str(&format!(" {n} probes could not leave this computer: {}. They count as lost.", crate::icmp::words(st, v6))),
            None => {}
        }
        if self.slept_ms > 0 {
            s.push_str(&format!(" This computer slept for {}; probes across it are not counted.", crate::clock::duration(self.slept_ms)));
        }
        s.trim().to_string()
    }
}

/// One host in a sentence; `live`: of a run still going on (so far), else of the window.
fn one_host(h: &HostRep, live: bool) -> String {
    let name = clean(&h.host);
    if h.address.is_none() {
        return format!("{name} could not be pinged: {}.", h.note_text());
    }
    let lost = h.lost();
    let so_far = if live { " so far" } else { "" };
    if h.sent == 0 {
        return h.uncounted(&name, live);
    }
    if lost == 0 {
        return format!("{name} answered all {} ping{}{so_far}.", h.sent, if h.sent == 1 { "" } else { "s" });
    }
    let mut s = format!("{name} lost {lost} of {} pings{so_far} ({} %)", h.sent, pct_text(h.loss_pct().unwrap_or(0.0)));
    let lead = if h.lost_in_outages == lost { String::new() } else { format!(", {} of them", h.lost_in_outages) };
    match (h.outages_total, h.outages.first(), &h.longest) {
        (0, _, _) => s.push_str(", never three in a row, so no outage."),
        (1, Some(o), _) => s.push_str(&format!("{lead} in one outage of {} from {}{}.", crate::clock::duration(o.duration_ms), time_of(&o.from), match (o.ongoing, live) {
            (true, true) => ", still going on",
            (true, false) => ", still going on at the end",
            _ => "",
        })),
        (1, None, Some((d, from))) => s.push_str(&format!("{lead} in one outage of {} from {}.", crate::clock::duration(*d), time_of(from))),
        (n, _, Some((d, from))) => s.push_str(&format!("{lead} in {n} outages, the longest {} from {}.", crate::clock::duration(*d), time_of(from))),
        (n, _, None) => s.push_str(&format!("{lead} in {n} outages.")),
    }
    s
}

// ----- rebuilding a report from a file: every field typed and checked, anything else refused -----

type V = serde_json::Value;

fn opt_f(v: &V, k: &str) -> Option<Option<f64>> {
    match v.get(k) {
        None | Some(V::Null) => Some(None),
        Some(x) => x.as_f64().filter(|f| f.is_finite() && (0.0..=600_000.0).contains(f)).map(Some),
    }
}

fn opt_iso(v: &V, k: &str) -> Option<Option<String>> {
    match v.get(k) {
        None | Some(V::Null) => Some(None),
        Some(x) => x.as_str().filter(|s| iso_ok(s)).map(|s| Some(s.to_string())),
    }
}

fn req_iso(v: &V, k: &str) -> Option<String> {
    v.get(k)?.as_str().filter(|s| iso_ok(s)).map(str::to_string)
}

fn req_u(v: &V, k: &str) -> Option<u64> {
    v.get(k)?.as_u64()
}

fn opt_u(v: &V, k: &str) -> Option<u64> {
    match v.get(k) {
        None => Some(0),
        Some(x) => x.as_u64(),
    }
}

fn opt_arr<'a>(v: &'a V, k: &str, max: usize) -> Option<&'a [V]> {
    match v.get(k) {
        None => Some(&[]),
        Some(x) => x.as_array().filter(|a| a.len() <= max).map(Vec::as_slice),
    }
}

/// A host as the run file names it: one word the list takes as an address or a name.
fn host_ok(s: &str) -> bool {
    let p = hosts::parse(s);
    p.errors.is_empty() && p.entries.len() == 1 && p.entries[0].host == s && !s.contains(char::is_whitespace)
}

fn address_ok(s: &str) -> bool {
    matches!(hosts::parse_address(s), Ok(Some(t)) if t.to_string() == s)
}

impl Snap {
    fn from_value(v: &V, end: bool) -> Option<Snap> {
        let state = state_parse(v.get("state")?.as_str()?)?;
        let median_ms = opt_f(v, "median_ms")?;
        let loss_pct = opt_f(v, "loss_pct")?;
        if loss_pct.is_some_and(|p| p > 100.0) {
            return None;
        }
        let outages = if end { Some((req_u(v, "outages")?, req_u(v, "outage_ms")?)) } else { None };
        Some(Snap { state, median_ms, loss_pct, outages })
    }
}

impl HostRep {
    fn from_value(v: &V) -> Option<HostRep> {
        let host = v.get("host")?.as_str().filter(|s| host_ok(s))?.to_string();
        let label = match v.get("label")? {
            V::Null => None,
            V::String(s) => Some(clean(s)).filter(|l| !l.is_empty()),
            _ => return None,
        };
        let reference = match v.get("role")?.as_str()? {
            "target" => false,
            "reference" => true,
            _ => return None,
        };
        let address = match v.get("address")? {
            V::Null => None,
            V::String(s) if address_ok(s) => Some(s.clone()),
            _ => return None,
        };
        let (sent, received) = (req_u(v, "sent")?, req_u(v, "received")?);
        if received > sent {
            return None;
        }
        let r = v.get("rtt_ms")?;
        let rtt = Rtt { min: opt_f(r, "min")?, median: opt_f(r, "median")?, avg: opt_f(r, "avg")?, p95: opt_f(r, "p95")?, max: opt_f(r, "max")?, jitter: opt_f(r, "jitter")? };
        let state = state_parse(v.get("state_at_end")?.as_str()?)?;
        let d = v.get("drops")?;
        let outages = opt_arr(v, "outages", MAX_OUTAGES)?
            .iter()
            .map(|o| {
                let refs = opt_arr(o, "references_down", REFS_LISTED)?.iter().map(|h| h.as_str().filter(|s| host_ok(s)).map(str::to_string)).collect::<Option<Vec<String>>>()?;
                let total = req_u(o, "references_down_total")?;
                let to = opt_iso(o, "to")?;
                let ongoing = o.get("ongoing")?.as_bool()?;
                (total >= refs.len() as u64 && ongoing == to.is_none()).then_some(())?;
                Some(OutRep { from: req_iso(o, "from")?, to, duration_ms: req_u(o, "duration_ms")?, lost: req_u(o, "lost")?, ongoing, refs_down: refs, refs_down_total: total })
            })
            .collect::<Option<Vec<OutRep>>>()?;
        let outages_total = req_u(v, "outages_total")?;
        let longest = match v.get("longest_outage")? {
            V::Null => None,
            l => Some((req_u(l, "duration_ms")?, req_iso(l, "from")?)),
        };
        let note = match v.get("note")? {
            V::Null => None,
            V::String(s) => Some(note_fixed(s)?.to_string()),
            _ => return None,
        };
        let lost_in_outages = req_u(v, "lost_in_outages")?;
        (outages_total >= outages.len() as u64 && lost_in_outages <= sent - received).then_some(())?;
        Some(HostRep {
            host,
            label,
            reference,
            address,
            sent,
            received,
            late: req_u(v, "late")?,
            skipped: req_u(v, "skipped")?,
            // Absent in a file written before they were reported.
            still_out: opt_u(v, "still_out")?,
            answered_uncounted: opt_u(v, "answered_uncounted")?,
            rtt,
            state,
            drops: req_u(d, "count")?,
            drops_lost: req_u(d, "lost")?,
            outages,
            outages_total,
            outage_ms: req_u(v, "outage_ms")?,
            lost_in_outages,
            longest,
            note,
        })
    }
}

impl Report {
    /// A run file's report, rebuilt: every field VibePing writes, typed and checked (hosts as the
    /// list takes them, addresses as addresses, times as RFC 3339, numbers in range, states and
    /// outcomes from their fixed words, every reference host an outage names one of the run's
    /// own); labels cleaned; `summary`, `totals` and anything not listed here are never read.
    /// None when anything does not fit: the file is then no run file of ours.
    fn from_value(doc: &V) -> Option<Report> {
        let r = doc.get("result")?;
        let state = RunState::parse(r.get("state")?.as_str()?)?;
        let started = match r.get("started") {
            None => false,
            Some(b) => b.as_bool()?,
        };
        let m = r.get("run")?;
        let run = RunMeta {
            id: m.get("id")?.as_str().filter(|s| cli_runs::is_id(s))?.to_string(),
            file: PathBuf::new(),
            pid: match m.get("pid") {
                None | Some(V::Null) => None,
                Some(p) => Some(u32::try_from(p.as_u64()?).ok()?),
            },
            pid_started: match m.get("pid_started") {
                None | Some(V::Null) => None,
                Some(p) => Some(p.as_i64()?),
            },
            from: opt_iso(m, "from")?,
            to: opt_iso(m, "to")?,
        };
        let window = match r.get("window") {
            None => None,
            Some(w) => Some(Window { from: req_iso(w, "from")?, to: req_iso(w, "to")?, interval_ms: u32::try_from(req_u(w, "interval_ms")?).ok().filter(|i| INTERVALS_MS.contains(i))? }),
        };
        let hosts = opt_arr(r, "hosts", hosts::MAX_HOSTS)?.iter().map(HostRep::from_value).collect::<Option<Vec<HostRep>>>()?;
        let is_ref = |h: &str| hosts.iter().any(|x| x.reference && x.host == h);
        if !hosts.iter().all(|h| h.outages.iter().all(|o| o.refs_down.iter().all(|x| is_ref(x) && *x != h.host))) {
            return None;
        }
        let window_of = |c: &V| -> Option<CwRep> {
            let to = opt_iso(c, "to")?;
            (c.get("ongoing")?.as_bool()? == to.is_none()).then_some(())?;
            let cw_hosts = opt_arr(c, "hosts", hosts::MAX_HOSTS)?
                .iter()
                .map(|h| {
                    let host = h.get("host")?.as_str().filter(|s| hosts.iter().any(|x| x.host == *s))?.to_string();
                    let snap = |k: &str, end: bool| match h.get(k) {
                        None | Some(V::Null) => Some(None),
                        Some(s) => Snap::from_value(s, end).map(Some),
                    };
                    Some(CwHost { host, before: snap("before", false)?, after: snap("after", true)? })
                })
                .collect::<Option<Vec<CwHost>>>()?;
            Some(CwRep { from: req_iso(c, "from")?, to, outages: req_u(c, "outages")?, outage_ms: req_u(c, "outage_ms")?, hosts: cw_hosts })
        };
        let change_window = match r.get("change_window") {
            None | Some(V::Null) => None,
            Some(c) => Some(window_of(c)?),
        };
        // Absent in a file written before they were reported.
        let earlier_windows = opt_arr(r, "earlier_change_windows", EARLIER_WINDOWS_LISTED)?.iter().map(window_of).collect::<Option<Vec<CwRep>>>()?;
        let earlier_windows_total = opt_u(r, "earlier_change_windows_total")?.max(earlier_windows.len() as u64);
        let marks = opt_arr(r, "marks", MARKS_LISTED)?
            .iter()
            .map(|k| {
                let start = match k.get("mark")?.as_str()? {
                    "start" => true,
                    "end" => false,
                    _ => return None,
                };
                let outcome = MARK_OUTCOMES.iter().copied().find(|o| Some(*o) == k.get("outcome").and_then(V::as_str))?;
                Some(MarkRep { start, asked: req_iso(k, "asked")?, outcome })
            })
            .collect::<Option<Vec<MarkRep>>>()?;
        let marks_total = opt_u(r, "marks_total")?.max(marks.len() as u64);
        let slept_ms = opt_u(r, "slept_ms")?;
        let (interval_changes, address_changes) = (opt_u(r, "interval_changes")?, opt_u(r, "address_changes")?);
        // Absent in a file written before it was reported; the reason is rebuilt from the status.
        let local = match r.get("local_failures") {
            None | Some(V::Null) => None,
            Some(l) => Some((req_u(l, "count")?, u32::try_from(req_u(l, "status")?).ok()?, l.get("ipv6")?.as_bool()?)),
        };
        Some(Report { state: Some(state), started, run: Some(run), window, hosts, change_window, earlier_windows, earlier_windows_total, marks, marks_total, interval_changes, address_changes, slept_ms, local, fatal: state == RunState::Failed && started })
    }
}

/// A run file's `error`, rebuilt: its code from the codes a run ends with, and our fixed sentence
/// for it (the file's message and detail are never reprinted). Some(None) when there is none;
/// None when it is not one of ours.
fn rebuilt_error(doc: &V) -> Option<Option<J>> {
    let Some(e) = doc.get("error") else { return Some(None) };
    let code = e.get("code")?.as_str()?;
    let message = match code {
        "internal" => INTERNAL,
        "partial" => "The run did not do all it was asked; its numbers are kept.",
        "io" => "The run could not go on.",
        "busy" => "As many runs as VibePing allows were going on, so this one did not start.",
        "refused" | "not_found" | "usage" => "The run could not start with the arguments it was given.",
        _ => return None,
    };
    let mut j = obj! { "code" => code, "message" => message };
    // Only the words a run's error can carry; anything else is left out.
    if let Some(s) = e.get("state").and_then(V::as_str).and_then(|s| RUN_ERROR_STATES.iter().copied().find(|w| *w == s)) {
        j.set("state", s);
    }
    Some(Some(j))
}

/// The `error.state` words a run's own file can hold (its end, its start, its files).
const RUN_ERROR_STATES: [&str; 24] = [
    "ended_early", "samples_cut", "appeared", "exists", "extension", "own_folder", "system_folder", "no_folder", "is_folder", "not_a_folder", "unknown_folder", "link_elsewhere", "not_a_file", "device", "stream",
    "shell_file", "too_big", "not_text", "bad_list", "damaged", "cap", "not_prepared", "running", "bad_name",
];

// ---------- run ----------

fn run_now(call: &Call, svc: &Services) -> Outcome<J> {
    let p = call.parsed();
    let ready = work_out(call, svc, "run").and_then(|r| when(p, svc, "run").map(|t| (r, t)));
    let (p, t) = match ready {
        Ok(x) => x,
        Err(f) => return Outcome::fail(f),
    };
    let (run, _, error) = ping_run(&p, t, svc, None);
    Outcome { result: Some(run.report(None).json()), error }
}

/// When a run pings: from `at` (wall clock), and with `--baseline` it marks the change window at
/// `mark_at` (`--from`), its window lasting `--for` from there.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Timing {
    at: i64,
    mark_at: Option<i64>,
}

impl Timing {
    /// The planned end on the wall clock.
    fn end(&self, for_ms: u64) -> i64 {
        self.mark_at.unwrap_or(self.at).saturating_add(i64::try_from(for_ms).unwrap_or(i64::MAX))
    }
}

/// When the run starts on the wall clock: now, or at `--from` (`start_at`); with `--baseline`,
/// that long before it (not before now).
fn when(p: &core::Parsed, svc: &Services, shown: &str) -> Result<Timing, Failure> {
    let from = p.time_of_day("--from");
    let baseline_ms = p.duration("--baseline").map(|d| d.as_millis() as u64);
    let wall = svc.clock.wall_ms();
    let Some(sod) = from else { return Ok(Timing { at: wall, mark_at: None }) };
    let t = start_at(sod, wall, svc.to_local, svc.from_local).map_err(|e| match e {
        NotAt::Past => late_usage(shown, "--from names a time more than a minute ago (a run never starts tomorrow)."),
        NotAt::Missing => late_usage(shown, "--from names a time that does not exist today (the clocks skip it)."),
    })?;
    Ok(match baseline_ms {
        Some(b) => Timing { at: (t - b as i64).max(wall), mark_at: Some(t) },
        None => Timing { at: t, mark_at: None },
    })
}

/// A background run: its id, run file (`file` to open, `shown` for documents: the path as a
/// person writes it) and the machinery's config.
struct Live {
    id: String,
    file: PathBuf,
    shown: PathBuf,
    cfg: cli_runs::Config,
}

/// Round trips as a histogram (a full list of them is 173 MB at 100 hosts for 24 h at 200 ms):
/// exact below 1024 µs (one bucket per microsecond), above that 512 buckets per doubling, so a
/// median or 95th percentile read from it is within 0.1 % of the measured value, and never
/// outside the smallest and largest measured.
#[derive(Default)]
struct Hist {
    counts: Vec<u32>,
    n: u64,
    lo: u64,
    hi: u64,
}

const HIST_LEN: usize = 1024 + 22 * 512;

impl Hist {
    fn bucket(us: u32) -> usize {
        if us < 1024 {
            return us as usize;
        }
        let e = 31 - us.leading_zeros() as usize;
        1024 + (e - 10) * 512 + ((us >> (e - 9)) & 511) as usize
    }

    /// A bucket's value: itself below 1024, else its middle.
    fn value(b: usize) -> u64 {
        if b < 1024 {
            return b as u64;
        }
        let (e, sub) = ((b - 1024) / 512 + 10, ((b - 1024) % 512) as u64);
        ((512 + sub) << (e - 9)) + (1u64 << (e - 9)) / 2
    }

    fn add(&mut self, us: u32) {
        if self.counts.is_empty() {
            self.counts = vec![0; HIST_LEN];
            (self.lo, self.hi) = (us as u64, us as u64);
        }
        self.counts[Hist::bucket(us)] += 1;
        self.n += 1;
        (self.lo, self.hi) = (self.lo.min(us as u64), self.hi.max(us as u64));
    }

    /// The value at a rank (0-based) in sorted order, within the measured range.
    fn at(&self, k: u64) -> Option<u64> {
        let mut seen = 0u64;
        for (b, &c) in self.counts.iter().enumerate() {
            seen += c as u64;
            if seen > k {
                return Some(Hist::value(b).clamp(self.lo, self.hi));
            }
        }
        None
    }

    /// The lower middle (always a measured value's bucket, as the window's median).
    fn median(&self) -> Option<u64> {
        (self.n > 0).then(|| self.at((self.n - 1) / 2)).flatten()
    }

    /// The 95th percentile, nearest rank.
    fn p95(&self) -> Option<u64> {
        (self.n > 0).then(|| self.at((self.n * 95).div_ceil(100) - 1)).flatten()
    }
}

/// One host's tally over the whole window, from every counted probe: the averages and the
/// histogram, its outages as the engine marked them (down at the third loss in a row, from its
/// first; up at the first reply), each with the probes it lost, and its short losses.
#[derive(Default)]
struct Tally {
    replies: u64,
    rtt_sum_us: u64,
    last_rtt: Option<u32>,
    jitter_sum_us: u64,
    jitter_n: u64,
    hist: Hist,
    /// Lost in a row so far.
    run: u64,
    /// The first finished outages (`--outages`).
    listed: Vec<Outage>,
    finished: u64,
    finished_ms: u64,
    finished_lost: u64,
    longest: Option<Outage>,
    open: Option<Outage>,
    /// Every finished outage's span (monotonic ms), for the reference hosts down during another.
    spans: VecDeque<(u64, u64)>,
    drops: u64,
    drops_lost: u64,
}

#[derive(Clone, Copy, Debug)]
struct Outage {
    from_ms: u64,
    from_wall: i64,
    /// Its end (the first reply's send), None while it lasts.
    to: Option<(u64, i64)>,
    duration_ms: u64,
    lost: u64,
}

impl Tally {
    fn add(&mut self, p: &Probe, keep: usize) {
        match p.result {
            Ok(rtt) => {
                self.replies += 1;
                self.rtt_sum_us += rtt as u64;
                self.hist.add(rtt);
                if let Some(l) = self.last_rtt {
                    self.jitter_sum_us += (l as i64 - rtt as i64).unsigned_abs();
                    self.jitter_n += 1;
                }
                self.last_rtt = Some(rtt);
                self.run = 0;
                match p.change {
                    Some(Change::Up { at_ms, wall_ms, outage_ms, .. }) => {
                        if let Some(mut o) = self.open.take() {
                            // Its length as the board counts it, without any sleep inside it.
                            o.to = Some((at_ms, wall_ms));
                            o.duration_ms = outage_ms;
                            self.finished += 1;
                            self.finished_ms += outage_ms;
                            self.finished_lost += o.lost;
                            if self.longest.is_none_or(|l| outage_ms > l.duration_ms) {
                                self.longest = Some(o);
                            }
                            if self.listed.len() < keep {
                                self.listed.push(o);
                            }
                            if self.spans.len() == SPANS_KEPT {
                                self.spans.pop_front();
                            }
                            self.spans.push_back((o.from_ms, at_ms.max(o.from_ms)));
                        }
                    }
                    Some(Change::Lost { n, .. }) => {
                        self.drops += 1;
                        self.drops_lost += n as u64;
                    }
                    _ => {}
                }
            }
            Err(_) => {
                self.run += 1;
                if let Some(Change::Down { at_ms, wall_ms, .. }) = p.change {
                    self.open = Some(Outage { from_ms: at_ms, from_wall: wall_ms, to: None, duration_ms: 0, lost: self.run });
                } else if let Some(o) = self.open.as_mut() {
                    o.lost += 1;
                }
            }
        }
    }

    /// The open outage counted up to `end_ms`, without the time the computer slept in it
    /// (`stats`: the host's numbers on the board).
    fn open_at(&self, end_ms: u64, stats: &crate::stats::Stats) -> Option<Outage> {
        self.open.map(|mut o| {
            o.duration_ms = end_ms.saturating_sub(o.from_ms).saturating_sub(stats.slept_in(o.from_ms, end_ms));
            o
        })
    }

    /// Whether this host was in an outage at any moment of `from..=to` (an open one lasts up
    /// to `end_ms`).
    fn down_during(&self, from: u64, to: u64, end_ms: u64) -> bool {
        self.spans.iter().any(|&(s, e)| s <= to && e >= from) || self.open.is_some_and(|o| o.from_ms <= to && end_ms.max(o.from_ms) >= from)
    }
}

/// `--samples`: every counted probe as a CSV row, written as the run goes. Comma and dot,
/// UTF-8 without a BOM: a file for scripts (the window's export follows the locale for Excel).
struct Samples {
    w: Option<std::io::BufWriter<std::fs::File>>,
    failed: Option<String>,
    path: PathBuf,
    csv: CsvFormat,
}

impl Samples {
    /// Over the guard's temporary file for `--samples` (a duplicate of the handle
    /// `cli_guard::write_output_with` hands its fill: see `execute`), the header first. `shown`:
    /// the path as a person writes it, for messages.
    fn over(file: std::fs::File, shown: PathBuf) -> Samples {
        let mut s = Samples { w: Some(std::io::BufWriter::new(file)), failed: None, path: shown, csv: CsvFormat::default() };
        s.line(&["time", "host", "role", "address", "result", "rtt_ms"].map(String::from));
        s.flush();
        s
    }

    fn line(&mut self, cells: &[String]) {
        if let Some(w) = &mut self.w {
            let mut l = cells.join(&self.csv.sep);
            l.push_str("\r\n");
            if let Err(e) = w.write_all(l.as_bytes()) {
                self.failed = Some(e.to_string());
                self.w = None;
            }
        }
    }

    fn flush(&mut self) {
        if let Some(w) = &mut self.w
            && let Err(e) = w.flush()
        {
            self.failed = Some(e.to_string());
            self.w = None;
        }
    }

    fn finish(&mut self) -> Option<Failure> {
        self.flush();
        self.w = None;
        self.failed.as_ref().map(|e| Failure::new("partial", "The run is done, but its samples file could not be written to the end.").with_state("samples_cut").with_path(&self.path).with_detail(e.clone()))
    }
}

/// A moment with its milliseconds: `2026-11-23T14:00:00.250+01:00`.
fn iso_ms(to_local: ToLocal, wall_ms: i64) -> String {
    core::rfc3339_ms_at(wall_ms, to_local(wall_ms).offset_min).unwrap_or_default()
}

/// The change window as the board's notes tell it: Mark start's baselines, Mark end's numbers.
struct Cw {
    from_wall: i64,
    to_wall: Option<i64>,
    before: Vec<Option<Snap>>,
    after: Vec<Option<Snap>>,
    outages: u64,
    outage_ms: u64,
    /// Mark end has come: the snapshots after it are the "after" ones.
    ended: bool,
}

/// A `reresolve` lookup's answer: its round, the host, the answer.
type LookedUp = (u64, usize, Result<Target, Unresolved>);

/// One run of the board, headless.
struct Run<'a> {
    p: &'a Prepared,
    svc: &'a Services,
    live: Option<&'a Live>,
    board: Arc<Mutex<Board>>,
    /// Per host: the address pinged (names resolve once, before the start), or why none.
    addr: Vec<Option<String>>,
    note: Vec<Option<String>>,
    tallies: Vec<Tally>,
    slept_ms: u64,
    fatal: Option<String>,
    samples: Option<Samples>,
    /// `--export`: the log, as the window keeps it.
    log: Option<Log>,
    cw: Option<Cw>,
    /// The change windows before `cw` (a second mark start after a window ended): the first ones,
    /// and how many.
    earlier_cws: Vec<Cw>,
    earlier_cws_total: u64,
    marks: Vec<MarkRep>,
    marks_total: u64,
    interval_changes: u64,
    address_changes: u64,
    /// `reresolve`: the newest round of lookups, and the answers that came in (round, host,
    /// answer) for the run's thread to apply; an older round's answers are moot.
    lookup_round: u64,
    looked_up: Arc<Mutex<Vec<LookedUp>>>,
    timing: Timing,
    /// How long it pings once started (`--for`, plus the baseline left before `--from`).
    run_ms: u64,
    started: Option<(u64, i64)>,
    ended: Option<(u64, i64)>,
    saved_at: Option<u64>,
}

/// Every name looked up at once (up to 8 threads, as the window does; inline in the tests).
/// None for an address: it is pinged as written, whatever the family (the window's rule).
/// `tick` runs before the first lookup and every quarter second while they go on (a background
/// run saves its file then, so it never looks stale while a slow DNS server answers).
fn resolve_all(svc: &Services, entries: &[Entry], family: Family, tick: &mut dyn FnMut()) -> Vec<Option<Result<Target, Unresolved>>> {
    let mut out: Vec<Option<Result<Target, Unresolved>>> = vec![None; entries.len()];
    let names: Vec<usize> = (0..entries.len()).filter(|&i| entries[i].literal.is_none()).collect();
    let r: &dyn Resolve = &*svc.resolve;
    tick();
    if svc.manual.is_some() {
        for i in names {
            out[i] = Some(hosts::resolve(r, &entries[i], family));
            tick();
        }
        return out;
    }
    let queue = Mutex::new(names.clone());
    let answers = Mutex::new(Vec::new());
    let workers = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..names.len().min(8) {
            workers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            s.spawn(|| {
                loop {
                    let next = lock(&queue).pop();
                    let Some(i) = next else { break };
                    let a = hosts::resolve(r, &entries[i], family);
                    lock(&answers).push((i, a));
                }
                workers.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            });
        }
        while workers.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            tick();
        }
    });
    for (i, a) in answers.into_inner().unwrap_or_else(|e| e.into_inner()) {
        out[i] = Some(a);
    }
    out
}

/// The run, its `--samples` file written through the guard's streaming writer
/// (`cli_guard::write_output_with`): the output rule once more (a background run's file, maybe
/// hours after `start` checked it), then the folder held open for the whole run and judged
/// through its handle, the rows written into a temporary file made inside it, and the file put
/// under its name only when the run ends (never replacing without `--overwrite`; the folder judged
/// again first). A run killed before that leaves no half file under the samples file's name: at
/// most the guard's `~*.tmp` in that folder.
fn ping_run<'a>(p: &'a Prepared, timing: Timing, svc: &'a Services, live: Option<&'a Live>) -> (Run<'a>, RunState, Option<Failure>) {
    let Some(path) = p.samples.as_ref() else { return ping_run_with(p, timing, svc, live, None) };
    if let Err(f) = recheck_output(path, "--samples", svc) {
        return ping_run_with(p, timing, svc, live, Some(Err(f)));
    }
    let mut done = None;
    let placed = guard::write_output_with(path, p.overwrite, &protected(svc), &mut |f: &mut std::fs::File| {
        done = Some(ping_run_with(p, timing, svc, live, Some(Ok(f.try_clone()?))));
        Ok(())
    });
    match (done, placed) {
        (Some(r), Ok(())) => r,
        (Some((mut run, state, error)), Err(e)) => {
            // Measured, but the samples file could not be put in place: partial, said in the run
            // file too.
            let inner = core::write_failure(&APP, "--samples", &path.shown(), e);
            let f = Failure { state: inner.state, detail: inner.detail, ..Failure::new("partial", "The run is done, but its samples file could not be put in place.").with_path(&path.shown()) };
            // Beside an export that failed too (`samples_error`), never in its place.
            let mut error = error;
            core::add_failure(&mut error, "--samples", f);
            run.save(state, error.as_ref());
            (run, state, error)
        }
        (None, Err(e)) => ping_run_with(p, timing, svc, live, Some(Err(core::write_failure(&APP, "--samples", &path.shown(), e)))),
        (None, Ok(())) => ping_run_with(p, timing, svc, live, None),
    }
}

/// The run itself: names looked up, the wait for its start, then its window of probing on the
/// window's engine, stopped as the window's Stop does (probes still out end uncounted). With
/// `--baseline` it marks the change window at `--from`. A background run (`live`) keeps its file
/// current, takes the marks asked of it and ends early when asked to stop. `samples`: the file
/// the rows go to, or why there is none. The state it ended in, and what it could not do.
fn ping_run_with<'a>(p: &'a Prepared, timing: Timing, svc: &'a Services, live: Option<&'a Live>, samples: Option<Result<std::fs::File, Failure>>) -> (Run<'a>, RunState, Option<Failure>) {
    let n = p.entries.len();
    let mut run = Run {
        p,
        svc,
        live,
        board: Arc::new(Mutex::new(Board::new(p.entries.clone(), p.family, p.interval_ms))),
        addr: vec![None; n],
        note: vec![None; n],
        tallies: (0..n).map(|_| Tally::default()).collect(),
        slept_ms: 0,
        fatal: None,
        samples: None,
        log: p.export.as_ref().map(|_| Log::default()),
        cw: None,
        earlier_cws: Vec::new(),
        earlier_cws_total: 0,
        marks: Vec::new(),
        marks_total: 0,
        interval_changes: 0,
        address_changes: 0,
        lookup_round: 0,
        looked_up: Arc::default(),
        timing,
        run_ms: (timing.end(p.for_ms) - timing.at).max(0) as u64,
        started: None,
        ended: None,
        saved_at: None,
    };
    // A background run's file says waiting, with this process's pid, before and while the names
    // are looked up (every 5 s at least).
    {
        let mut saved: Option<u64> = None;
        let report = run.report(Some(RunState::Waiting));
        let mut looking_up = || {
            let Some(l) = live else { return };
            let now = svc.clock.now_ms();
            if saved.is_some_and(|t| now < t + SAVE_MS) {
                return;
            }
            saved = Some(now);
            let _ = cli_runs::save(&l.file, run_document(&report.json(), None).as_bytes());
        };
        let resolved = resolve_all(svc, &p.entries, p.family, &mut looking_up);
        let (now, wall) = (svc.clock.now_ms(), svc.clock.wall_ms());
        let mut b = lock(&run.board);
        b.tap = Some(Vec::new());
        for (i, r) in resolved.into_iter().enumerate() {
            if let Some(r) = r {
                b.resolved(i, r, false, now, wall);
            }
        }
        run.addr = b.hosts.iter().map(|h| h.target.map(|t| t.to_string())).collect();
        run.note = b.hosts.iter().map(|h| h.unresolved.as_ref().map(Unresolved::words)).collect();
    }
    let stop_asked = || live.is_some_and(|l| cli_runs::pending(&l.cfg, &l.id, "stop"));
    match samples {
        Some(Ok(file)) => run.samples = Some(Samples::over(file, p.samples.as_ref().map(Checked::shown).unwrap_or_default())),
        Some(Err(f)) => return run.end(RunState::Failed, Some(f)),
        None => {}
    }
    // The wait for its start, on the wall clock (--from names a time of day).
    loop {
        let wall = svc.clock.wall_ms();
        if wall >= timing.at {
            break;
        }
        if stop_asked() {
            return run.end(RunState::Stopped, None);
        }
        run.take_marks();
        run.take_settings(None);
        run.save_due(RunState::Waiting);
        svc.pause(((timing.at - wall) as u64).min(POLL_MS), None);
    }
    let (now, wall) = (svc.clock.now_ms(), svc.clock.wall_ms());
    lock(&run.board).start(now, wall);
    run.started = Some((now, wall));
    if live.is_some() {
        PINGING.store(true, Ordering::SeqCst);
        // Live checks only: a panic once a background run's pinging has begun.
        #[cfg(feature = "dev-hooks")]
        if dev("pinging") {
            panic!("a panic on purpose (VIBEPING_DEV_PANIC)");
        }
    }
    // What is left of the baseline before --from, then the window.
    run.run_ms = timing.mark_at.map_or(p.for_ms, |m| (m - wall).max(0) as u64 + p.for_ms);
    let mut engine = match &svc.manual {
        Some(clock) => match svc.net.prober(Arc::new(Waker::new())) {
            Ok(prober) => Engine::manual(run.board.clone(), prober, clock.clone()),
            Err(e) => {
                lock(&run.board).stop(now, wall);
                run.fatal = Some(e);
                return run.end(RunState::Failed, None);
            }
        },
        None => Engine::spawn(run.board.clone(), svc.net.clone(), svc.clock.clone()),
    };
    let mut marked = false;
    run.save(RunState::Running, None);
    let end = now + run.run_ms;
    let state = loop {
        if let Some(m) = timing.mark_at
            && !marked
            && svc.clock.wall_ms() >= m
        {
            // --baseline: the window's Mark start at --from (unless a mark opened one already).
            marked = true;
            let (now, wall) = (svc.clock.now_ms(), svc.clock.wall_ms());
            let mut b = lock(&run.board);
            if b.mark.is_none() {
                b.mark_start(now, wall);
            }
        }
        let left = end.saturating_sub(svc.clock.now_ms());
        if left == 0 {
            break RunState::Done;
        }
        svc.pause(left.min(POLL_MS), Some(&mut engine));
        run.drain();
        if !lock(&run.board).running {
            break RunState::Failed;
        }
        if stop_asked() {
            break RunState::Stopped;
        }
        run.take_marks();
        run.take_settings(Some(&engine));
        run.save_due(RunState::Running);
    };
    engine.stop();
    let (now, wall) = (svc.clock.now_ms(), svc.clock.wall_ms());
    {
        // A sleep that lasted past the planned end: the engine may not have looked since, and once
        // stopped it never does, so it is noted here, before the open outages are counted.
        let mut b = lock(&run.board);
        b.check_sleep(svc.clock.asleep_ms(), now, wall);
        b.stop(now, wall);
    }
    run.drain();
    run.end(state, None)
}

impl Run<'_> {
    /// The board's news: every counted probe into the tallies (and the samples file), sleeps, a
    /// run that could not go on, the change window's notes, and the log for `--export`.
    fn drain(&mut self) {
        let (probes, notes, names) = {
            let mut b = lock(&self.board);
            let probes = b.tap.as_mut().map(std::mem::take).unwrap_or_default();
            let notes = b.take_notes();
            // The names as the window's log has them then (title and address), for the export.
            let names: Vec<(String, String)> = if self.log.is_some() { b.hosts.iter().map(|h| (h.entry.title(), h.target.map(|t| t.to_string()).unwrap_or_else(|| clean(&h.entry.host)))).collect() } else { Vec::new() };
            (probes, notes, names)
        };
        for pr in &probes {
            self.tallies[pr.host].add(pr, self.p.outages);
            if self.samples.is_some() {
                let row = self.sample_row(pr);
                if let Some(s) = self.samples.as_mut() {
                    s.line(&row);
                }
            }
        }
        let n = self.p.entries.len();
        for note in &notes {
            match &note.kind {
                NoteKind::Slept(ms) => self.slept_ms += ms,
                NoteKind::AddressChanged { .. } => self.address_changes += 1,
                NoteKind::Fatal(e) => self.fatal = Some(e.clone()),
                NoteKind::MarkStart => {
                    // A window that ended before this one keeps its numbers (the first ones listed).
                    if let Some(old) = self.cw.take() {
                        self.earlier_cws_total += 1;
                        if self.earlier_cws.len() < EARLIER_WINDOWS_LISTED {
                            self.earlier_cws.push(old);
                        }
                    }
                    self.cw = Some(Cw { from_wall: note.wall_ms, to_wall: None, before: vec![None; n], after: vec![None; n], outages: 0, outage_ms: 0, ended: false });
                }
                NoteKind::MarkEnd { outages, total_ms, .. } => {
                    if let Some(cw) = self.cw.as_mut() {
                        cw.to_wall = Some(note.wall_ms);
                        cw.outages = *outages as u64;
                        cw.outage_ms = *total_ms;
                        cw.ended = true;
                    }
                }
                NoteKind::Snapshot { state, median_us, loss, outages } => {
                    if let (Some(cw), Some(i)) = (self.cw.as_mut(), note.host) {
                        let snap = Snap { state: *state, median_ms: median_us.map(|u| ms3(u as u64)), loss_pct: loss.map(|l| (l * 10_000.0).round() / 100.0), outages: outages.map(|(k, ms)| (k as u64, ms)) };
                        let slot = if cw.ended { &mut cw.after } else { &mut cw.before };
                        if let Some(s) = slot.get_mut(i) {
                            *s = Some(snap);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(log) = self.log.as_mut() {
            log.add(notes, |h| match h.and_then(|i| names.get(i).map(|n| (i, n))) {
                Some((i, (title, addr))) => (Some(HostRef { board: 1, index: i }), title.clone(), addr.clone()),
                None => (None, String::new(), String::new()),
            });
        }
    }

    /// The marks asked of a background run (`mark <id> start|end`): each taken at the time it was
    /// asked, refused when taken over 30 s after that (`mark_late`), when a window is already open
    /// (start) or none is (end), or before the pinging began; answered either way.
    fn take_marks(&mut self) {
        let Some(l) = self.live else { return };
        for (word, start) in [("mark-start", true), ("mark-end", false)] {
            let Some(req) = cli_runs::take(&l.cfg, &l.id, word) else { continue };
            let body = req.body.unwrap_or_default();
            let asked = body.parse::<i64>().ok().filter(|_| !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()));
            let (now, wall) = (self.svc.clock.now_ms(), self.svc.clock.wall_ms());
            let outcome = match (asked, self.started) {
                (None, _) => "unreadable",
                (Some(_), None) => "not_started",
                (Some(a), Some(_)) if wall - a > MARK_LATE_MS => "mark_late",
                (Some(a), Some((s_ms, _))) => {
                    // The asked moment on the monotonic clock (never before the start, never ahead).
                    let back = (wall - a).clamp(0, now.saturating_sub(s_ms) as i64) as u64;
                    let (at_ms, at_wall) = (now - back, wall - back as i64);
                    let mut b = lock(&self.board);
                    match (start, b.mark.is_some()) {
                        (true, true) => "window_open",
                        (false, false) => "no_window",
                        (true, false) => {
                            b.mark_start(at_ms, at_wall);
                            "taken"
                        }
                        (false, true) => {
                            b.mark_end(at_ms, at_wall);
                            "taken"
                        }
                    }
                }
            };
            cli_runs::answer(&l.cfg, &l.id, word, outcome);
            self.marks_total += 1;
            if self.marks.len() < MARKS_LISTED {
                self.marks.push(MarkRep { start, asked: asked.map(|a| self.svc.iso(a)).unwrap_or_else(|| self.svc.iso(wall)), outcome });
            }
            self.drain();
        }
    }

    /// The interval changes and re-resolves asked of a background run (`set`, `reresolve`), and
    /// the answers of lookups under way. An interval is the window's interval picker
    /// (`Board::set_interval`: the schedule starts over from now, the numbers go on; the engine is
    /// woken so it begins now); the request's body is only ever one of the six intervals, anything
    /// else is answered `unreadable` and changes nothing. A re-resolve is the window's Re-resolve
    /// (`lookup_again`).
    fn take_settings(&mut self, engine: Option<&Engine>) {
        let Some(l) = self.live else { return };
        if let Some(req) = cli_runs::take(&l.cfg, &l.id, "interval") {
            let body = req.body.unwrap_or_default();
            let ms = body.parse::<u32>().ok().filter(|m| body.bytes().all(|b| b.is_ascii_digit()) && INTERVALS_MS.contains(m));
            let outcome = match ms {
                Some(ms) => {
                    let (now, wall) = (self.svc.clock.now_ms(), self.svc.clock.wall_ms());
                    let mut b = lock(&self.board);
                    if b.interval_ms != ms {
                        b.set_interval(ms, now, wall);
                        self.interval_changes += 1;
                    }
                    "taken"
                }
                None => "unreadable",
            };
            if let Some(e) = engine {
                e.wake();
            }
            cli_runs::answer(&l.cfg, &l.id, "interval", outcome);
            self.drain();
        }
        if cli_runs::take(&l.cfg, &l.id, "reresolve").is_some() {
            self.lookup_again();
            cli_runs::answer(&l.cfg, &l.id, "reresolve", "taken");
        }
        self.apply_lookups();
    }

    /// The window's Re-resolve (`resolve_names(rerun: true)`): every host written as a name looked
    /// up again through the same resolver as at the start, off the run's thread (up to 8 threads,
    /// as the window; inline in the tests), the answers kept for `apply_lookups`. Only the run's
    /// own names are asked: nothing the request carries is looked up.
    fn lookup_again(&mut self) {
        self.lookup_round += 1;
        let round = self.lookup_round;
        let (family, jobs) = {
            let mut b = lock(&self.board);
            let family = b.family;
            let mut jobs = Vec::new();
            for (i, h) in b.hosts.iter_mut().enumerate() {
                if h.entry.literal.is_none() {
                    h.resolving = true;
                    h.version += 1;
                    jobs.push((i, h.entry.clone()));
                }
            }
            (family, jobs)
        };
        if self.svc.manual.is_some() {
            for (i, e) in jobs {
                let a = hosts::resolve(&*self.svc.resolve, &e, family);
                lock(&self.looked_up).push((round, i, a));
            }
            return;
        }
        let n = jobs.len().min(8);
        let queue = Arc::new(Mutex::new(jobs));
        for _ in 0..n {
            let (q, r, out) = (queue.clone(), self.svc.resolve.clone(), self.looked_up.clone());
            let _ = std::thread::Builder::new().name("lookup".into()).stack_size(256 * 1024).spawn(move || {
                loop {
                    let job = lock(&q).pop();
                    let Some((i, e)) = job else { break };
                    let a = hosts::resolve(&*r, &e, family);
                    lock(&out).push((round, i, a));
                }
            });
        }
    }

    /// The lookups' answers that came in, applied as the window applies them
    /// (`Board::resolved(.., rerun: true, ..)`: a changed address is pinged from now on and logged,
    /// a failed lookup keeps the address that worked), only the newest round's. The addresses the
    /// report and the samples file show follow.
    fn apply_lookups(&mut self) {
        let got = std::mem::take(&mut *lock(&self.looked_up));
        if got.is_empty() {
            return;
        }
        let (now, wall) = (self.svc.clock.now_ms(), self.svc.clock.wall_ms());
        {
            let mut b = lock(&self.board);
            for (round, i, a) in got {
                if round == self.lookup_round {
                    b.resolved(i, a, true, now, wall);
                }
            }
            self.addr = b.hosts.iter().map(|h| h.target.map(|t| t.to_string())).collect();
            self.note = b.hosts.iter().map(|h| h.unresolved.as_ref().map(Unresolved::words)).collect();
        }
        self.drain();
    }

    fn sample_row(&self, pr: &Probe) -> Vec<String> {
        let csv = CsvFormat::default();
        let e = &self.p.entries[pr.host];
        // The address this probe went to, not the host's newest (a re-resolve may have moved it).
        let addr = pr.to.to_string();
        let (result, rtt) = match &pr.result {
            Ok(us) => ("reply".to_string(), csv.milli(*us as u64)),
            Err(l) => (crate::icmp::loss_words(l, addr.contains(':')), String::new()),
        };
        vec![iso_ms(self.svc.to_local, pr.wall_ms), csv.field(&e.host, true), if self.p.refs[pr.host] { "reference" } else { "target" }.into(), csv.field(&addr, true), csv.field(&result, true), rtt]
    }

    /// `--export`: the window's log CSV (oldest first, the locale's separators, the formula
    /// guard, a BOM), written at the end with the guard's writer after the output rule once more.
    fn write_export(&self) -> Option<Failure> {
        let (path, log) = (self.p.export.as_ref()?, self.log.as_ref()?);
        let partial = |f: Failure| Failure { state: f.state, detail: f.detail, ..Failure::new("partial", "The run is done, but its export could not be written.").with_path(&path.shown()) };
        if let Err(f) = recheck_output(path, "--export", self.svc) {
            return Some(partial(f));
        }
        let text = crate::export::csv(log, self.svc.to_local, &(self.svc.csv_format)());
        // The guard's writer: the folder held and judged, a temporary file made inside it, moved
        // in by the folder's handle, never replacing without --overwrite.
        guard::write_output(path, text.as_bytes(), self.p.overwrite, &protected(self.svc)).err().map(|e| partial(core::write_failure(&APP, "--export", &path.shown(), e)))
    }

    /// The run ended in `state`: the samples file closed, the export written, the file's last
    /// word written, and every request still waiting answered.
    fn end(mut self, state: RunState, error: Option<Failure>) -> (Self, RunState, Option<Failure>) {
        if self.ended.is_none() && self.started.is_some() {
            self.ended = Some((self.svc.clock.now_ms(), self.svc.clock.wall_ms()));
        }
        let samples = self.samples.as_mut().and_then(Samples::finish);
        let mut error = error.or(samples);
        if state == RunState::Failed && error.is_none() {
            let why = self.fatal.clone().unwrap_or_else(|| "the probes stopped on their own".into());
            // Numbers already counted are kept: some of the window was measured (partial).
            error = Some(if self.tallies.iter().any(|t| t.replies > 0) || lock(&self.board).hosts.iter().any(|h| h.stats.sent > 0) {
                Failure::new("partial", "The run could not go on; its numbers until then are kept.").with_state("ended_early").with_detail(why)
            } else {
                Failure::new("io", "Nothing more could be pinged.").with_detail(why)
            });
        }
        if self.started.is_some()
            && let Some(export) = self.write_export()
        {
            core::add_failure(&mut error, "--export", export);
        }
        if let Some(l) = self.live {
            self.save(state, error.as_ref());
            // Its final state for a request that comes before the process exits; every request
            // still waiting answered.
            cli_runs::finish(&l.cfg, &l.id, state);
        }
        (self, state, error)
    }

    fn save_due(&mut self, state: RunState) {
        let now = self.svc.clock.now_ms();
        if self.saved_at.is_none_or(|t| now >= t + SAVE_MS) {
            self.save(state, None);
        }
    }

    /// A background run's file, rewritten whole (beside it, then moved over it).
    fn save(&mut self, state: RunState, error: Option<&Failure>) {
        let Some(l) = self.live else { return };
        if let Some(s) = self.samples.as_mut() {
            s.flush();
        }
        let doc = run_document(&self.report(Some(state)).json(), error);
        let _ = cli_runs::save(&l.file, doc.as_bytes());
        self.saved_at = Some(self.svc.clock.now_ms());
    }

    /// The window of time: from the start (or the planned start), to the end (or the planned end).
    fn window(&self) -> (i64, i64) {
        let from = self.started.map_or(self.timing.at, |s| s.1);
        let to = self.ended.map_or(from + self.run_ms as i64, |e| e.1);
        (from, to)
    }

    /// The report as it stands: for a background run with its state and `run`.
    fn report(&self, state: Option<RunState>) -> Report {
        let (from, to) = self.window();
        let b = lock(&self.board);
        let end = self.ended.map(|e| e.0).unwrap_or_else(|| self.svc.clock.now_ms());
        let hosts: Vec<HostRep> = (0..self.p.entries.len())
            .map(|i| {
                let e = &self.p.entries[i];
                let t = &self.tallies[i];
                let h = &b.hosts[i];
                let open = t.open_at(end, &h.stats);
                let refs_down = |o: &Outage| -> (Vec<String>, u64) {
                    // Its real span, the sleep in it included: when it began and ended.
                    let to = o.to.map_or(end, |t| t.0).max(o.from_ms);
                    let down: Vec<String> = (0..self.p.entries.len()).filter(|&k| k != i && self.p.refs[k] && self.tallies[k].down_during(o.from_ms, to, end)).map(|k| self.p.entries[k].host.clone()).collect();
                    let total = down.len() as u64;
                    (down.into_iter().take(REFS_LISTED).collect(), total)
                };
                let rep = |o: &Outage, ongoing: bool| {
                    let (refs_down, refs_down_total) = refs_down(o);
                    OutRep { from: self.svc.iso(o.from_wall), to: o.to.map(|t| self.svc.iso(t.1)), duration_ms: o.duration_ms, lost: o.lost, ongoing, refs_down, refs_down_total }
                };
                let mut outages: Vec<OutRep> = t.listed.iter().map(|o| rep(o, false)).collect();
                if let Some(o) = open
                    && outages.len() < self.p.outages
                {
                    outages.push(rep(&o, true));
                }
                let longest = match (t.longest, open) {
                    (Some(l), Some(o)) if o.duration_ms > l.duration_ms => Some(o),
                    (None, o) => o,
                    (l, _) => l,
                };
                let ms = ms3;
                HostRep {
                    host: e.host.clone(),
                    label: (!e.label.is_empty()).then(|| e.label.clone()),
                    reference: self.p.refs[i],
                    address: self.addr[i].clone(),
                    sent: h.stats.sent,
                    received: h.stats.received,
                    late: h.stats.late,
                    skipped: h.stats.skipped,
                    still_out: h.still_out,
                    answered_uncounted: h.answered_uncounted,
                    rtt: Rtt {
                        min: h.stats.best_us.map(|u| ms(u as u64)),
                        median: t.hist.median().map(ms),
                        avg: (t.replies > 0).then(|| (t.rtt_sum_us as f64 / t.replies as f64).round() / 1000.0),
                        p95: t.hist.p95().map(ms),
                        max: h.stats.worst_us.map(|u| ms(u as u64)),
                        jitter: (t.jitter_n > 0).then(|| (t.jitter_sum_us as f64 / t.jitter_n as f64).round() / 1000.0),
                    },
                    state: h.state(),
                    drops: t.drops,
                    drops_lost: t.drops_lost,
                    outages,
                    outages_total: t.finished + open.is_some() as u64,
                    outage_ms: t.finished_ms + open.map_or(0, |o| o.duration_ms),
                    lost_in_outages: t.finished_lost + open.map_or(0, |o| o.lost),
                    longest: longest.map(|o| (o.duration_ms, self.svc.iso(o.from_wall))),
                    note: self.note[i].clone(),
                }
            })
            .collect();
        let window_rep = |cw: &Cw| {
            // While it is open, its outages so far as the strip counts them.
            let (outages, outage_ms) = if cw.ended {
                (cw.outages, cw.outage_ms)
            } else {
                b.mark.map_or((0, 0), |m| b.hosts.iter().map(|h| h.stats.outages_in(m, end)).fold((0, 0), |(n, t), (k, ms)| (n + k as u64, t + ms)))
            };
            CwRep {
                from: self.svc.iso(cw.from_wall),
                to: cw.to_wall.map(|w| self.svc.iso(w)),
                outages,
                outage_ms,
                hosts: (0..self.p.entries.len()).map(|i| CwHost { host: self.p.entries[i].host.clone(), before: cw.before[i], after: if cw.ended { cw.after[i] } else { None } }).collect(),
            }
        };
        let change_window = self.cw.as_ref().map(window_rep);
        let earlier_windows = self.earlier_cws.iter().map(window_rep).collect();
        let run = state.and(self.live).map(|l| RunMeta { id: l.id.clone(), file: l.shown.clone(), pid: Some(std::process::id()), pid_started: cli_runs::own_start(), from: Some(self.svc.iso(from)), to: Some(self.svc.iso(to)) });
        Report {
            state,
            started: self.started.is_some(),
            run,
            // The interval it pings at now (`set` may have changed it).
            window: Some(Window { from: self.svc.iso(from), to: self.svc.iso(to), interval_ms: b.interval_ms }),
            hosts,
            change_window,
            earlier_windows,
            earlier_windows_total: self.earlier_cws_total,
            marks: self.marks.clone(),
            marks_total: self.marks_total,
            interval_changes: self.interval_changes,
            address_changes: self.address_changes,
            slept_ms: self.slept_ms,
            local: b.local_reason.filter(|_| b.local_failures > 0).map(|(st, v6)| (b.local_failures, st, v6)),
            fatal: self.fatal.is_some() && self.started.is_some(),
        }
    }
}

// ---------- start, the background run, status, stop, mark, runs ----------

/// `start run [run's arguments]`: the run detached. The background copy's line is `_detached
/// <id> <file>` and the run's own line as core writes it for a copy (`cli_core::command_line_with`:
/// paths and output files absolute), `--from` and `--baseline` left out for the start and mark
/// times they came to (`--at`, `--mark`).
fn start_run(call: &Call, svc: &Services) -> Result<J, Failure> {
    let parsed = call.parsed();
    let p = work_out(call, svc, "start")?;
    let t = when(parsed, svc, "start")?;
    svc.make_data_root()?;
    let cfg = svc.runs_config();
    let host = RunHost { svc, call };
    let (from, to) = (svc.iso(t.at), svc.iso(t.end(p.for_ms)));
    let l = (svc.to_local)(svc.clock.wall_ms());
    let stamp = format!("{:04}{:02}{:02}-{:02}{:02}{:02}", l.year, l.month, l.day, l.hour, l.minute, l.second);
    // start's --out is the run file's place, checked by core as an output file; documents show it
    // as a person writes it (`Checked::shown`), opens keep the verbatim form.
    let out = call.file("--out");
    let shown_out = out.map(|o| o.path.shown());
    let first = |id: &str, file: &Path| {
        let report = Report {
            state: Some(RunState::Waiting),
            started: false,
            run: Some(RunMeta { id: id.to_string(), file: shown_out.clone().unwrap_or_else(|| file.to_path_buf()), pid: None, pid_started: None, from: Some(from.clone()), to: Some(to.clone()) }),
            window: Some(Window { from: from.clone(), to: to.clone(), interval_ms: p.interval_ms }),
            hosts: Vec::new(),
            change_window: None,
            earlier_windows: Vec::new(),
            earlier_windows_total: 0,
            marks: Vec::new(),
            marks_total: 0,
            interval_changes: 0,
            address_changes: 0,
            slept_ms: 0,
            local: None,
            fatal: false,
        };
        run_document(&report.json(), None).into_bytes()
    };
    let (at, mark) = (t.at.to_string(), t.mark_at.map(|m| m.to_string()));
    let mut add: Vec<(&str, Option<&OsStr>)> = vec![("--at", Some(OsStr::new(&at)))];
    if let Some(m) = &mark {
        add.push(("--mark", Some(OsStr::new(m))));
    }
    let copy = core::command_line_with(parsed, &call.world.cwd, &["--from", "--baseline"], &add);
    let args = |_: &str, _: &Path| copy.clone();
    let place = out.map(|o| (o.path.as_path(), call.overwrite));
    let s = cli_runs::start(&cfg, &host, cli_runs::Detach { place, stamp, first: &first, args: &args })?;
    let file = shown_out.clone().unwrap_or_else(|| s.file.clone());
    let mut run = obj! { "id" => s.id.as_str(), "file" => file.to_string_lossy().into_owned(), "pid" => s.pid, "pid_started" => s.pid_started, "from" => from.as_str(), "to" => to.as_str() };
    if file.to_str().is_none() {
        run.set("lossy", true);
    }
    let n = p.entries.len();
    // A run that crosses midnight (up to a week) names the dates too.
    let (a, b) = if from.get(..10) == to.get(..10) { (time_of(&from).to_string(), time_of(&to).to_string()) } else { (day_time(&from), day_time(&to)) };
    Ok(J::result(format!("A background run pings {n} host{} from {a} to {b}.", if n == 1 { "" } else { "s" }), vec![("run", run)]))
}

/// "2026-10-22 12:00:00" of an RFC 3339 time this app wrote.
fn day_time(iso: &str) -> String {
    format!("{} {}", iso.get(..10).unwrap_or_default(), time_of(iso))
}

/// The background copy: `_detached <id> <file> run <run's line> --at <ms> [--mark <ms>]`. Its
/// document goes to its run file; stdout is nobody's. It takes over only a file `start`
/// prepared, holds its lock and a slot (`cli_runs::take_over`), then runs.
fn detached(call: &Call, svc: &Services) -> Outcome<J> {
    let parsed = call.parsed();
    let (id, file) = (parsed.via_args[0].to_string_lossy().into_owned(), PathBuf::from(&parsed.via_args[1]));
    let ms = |o: &str| parsed.number(o).map(|n| n as i64);
    let timing = Timing { at: ms("--at").unwrap_or_default(), mark_at: ms("--mark") };
    let cfg = svc.runs_config();
    let host = RunHost { svc, call };
    // The run file as a person writes it, for documents (a text the path rule refuses is refused
    // again by `take_over` before anything opens it).
    let file_shown = shown(&file, svc);
    let mut me = obj! { "id" => id.as_str(), "file" => file_shown.to_string_lossy().into_owned(), "pid" => std::process::id(), "pid_started" => cli_runs::own_start() };
    if file_shown.to_str().is_none() {
        me.set("lossy", true);
    }
    // VibePing's own checks first (a list file, a saved list may have changed since `start`): a
    // refusal goes back to `start` as its answer (`refuse_start`), before the copy announces
    // itself, so `start` never says ok for a run that cannot begin.
    let p = match work_out(call, svc, CHILD) {
        Ok(p) => p,
        Err(f) => {
            let mut r = cli_runs::Refusal::new(f.code, "The background run did not begin.");
            if let Some(s) = f.state {
                r = r.state(s);
            }
            cli_runs::refuse_start(&cfg, &id, &r);
            return Outcome::fail(f);
        }
    };
    // A slot, then the run's lock, then it announces itself and takes over the file `start`
    // prepared; at the cap the copy ends and `start` answers busy.
    let c = cli_runs::Child { id: id.clone(), file: file.clone(), command: "run".into(), rest: Vec::new() };
    let taken = match cli_runs::take_over(&cfg, &host, &c, false) {
        Ok(t) => t,
        Err(f) => return Outcome::fail(f),
    };
    // A panic from here on marks the file failed (`mark_failed`), so it never says running for ever.
    let _ = LIVE_RUN.set(me);
    #[cfg(feature = "dev-hooks")]
    if dev("detached") {
        panic!("a panic on purpose (VIBEPING_DEV_PANIC)");
    }
    let live = Live { id, file, shown: file_shown, cfg };
    let (run, state, error) = ping_run(&p, timing, svc, Some(&live));
    let outcome = Outcome { result: Some(run.report(Some(state)).json()), error };
    drop(run);
    drop(taken);
    outcome
}

/// A run file's report, rebuilt (`Report::from_value`), its file the one read.
fn rebuilt(rf: &cli_runs::RunFile, file: &Path) -> Result<Report, Failure> {
    let mut r = Report::from_value(&rf.doc).ok_or_else(|| Failure::refused("That is not a VibePing run file.", "not_run_file").with_path(file))?;
    if let Some(m) = r.run.as_mut() {
        m.file = file.to_path_buf();
    }
    Ok(r)
}

fn status(call: &Call, svc: &Services) -> Result<J, Failure> {
    let cfg = svc.runs_config();
    let host = RunHost { svc, call };
    // The run machinery reads it: by id only that run's own file, wherever it lives.
    let st = cli_runs::status(&cfg, &host, &call.parsed().args[0])?;
    // By id: the place the machinery recorded, shown as documents show paths; a file as given.
    let path = shown(&st.file, svc);
    let (source, rf) = (st.source.clone(), &st.run);
    let mut report = rebuilt(rf, &path)?;
    // A file outside the runs folder (named by path, or a run started with --out) is anyone's to
    // write: its labels (free text) are not passed on.
    if source == cli_runs::Source::File || !guard::inside_by_text(&path, &[svc.runs()]) {
        for h in &mut report.hosts {
            h.label = None;
        }
    }
    let error = rebuilt_error(&rf.doc).ok_or_else(|| Failure::refused("That is not a VibePing run file.", "not_run_file").with_path(&path))?;
    let mut result = report.json();
    // Ended, but its last save did not land: the machinery reads it as ended in the state its
    // final record names, and the summary says where the numbers come from.
    if rf.ended.is_some() {
        let said = result.get("summary").and_then(J::as_str).unwrap_or_default().to_string();
        result.set("summary", last_save_lost(&said));
    }
    // The run's own failure is part of what it says; status itself did its job.
    if let Some(e) = error {
        result.set("error", e);
    }
    // Stale: going, its copy gone. A quiet run whose copy lives is not stale; how long its file
    // has been quiet is said apart.
    if st.stale() {
        result.set("stale", true);
    }
    if rf.going {
        result.set("quiet_ms", rf.quiet_ms());
    }
    if source == cli_runs::Source::File {
        result.set("source", "file");
    }
    Ok(result)
}

/// The run's id as the table took it (`Type::RunId`).
fn run_id(call: &Call) -> String {
    call.parsed().args[0].to_string_lossy().into_owned()
}

fn stop(call: &Call, svc: &Services) -> Outcome<J> {
    let id = run_id(call);
    match cli_runs::stop(&svc.runs_config(), &RunHost { svc, call }, &id) {
        Err(f) => Outcome::fail(f),
        Ok(cli_runs::Asked::Answer(state)) => Outcome::ok(obj! { "id" => id, "state" => state }),
        Ok(cli_runs::Asked::Ended(s)) => Outcome::ok(obj! { "id" => id, "state" => s.word() }),
        Ok(cli_runs::Asked::NoAnswer { state, quiet_ms }) => Outcome {
            result: Some(obj! { "id" => id, "state" => state.map(RunState::word), "quiet_ms" => quiet_ms }),
            error: Some(Failure::new("busy", "The run was asked to stop and has not finished within 10 seconds.").with_state("not_finished")),
        },
    }
}

fn mark(call: &Call, svc: &Services) -> Outcome<J> {
    let id = run_id(call);
    let start = call.parsed().args[1] == "start";
    let asked = svc.clock.wall_ms();
    let word_asked = if start { "mark-start" } else { "mark-end" };
    let result = obj! { "id" => id.as_str(), "mark" => if start { "start" } else { "end" }, "asked" => svc.iso(asked) };
    let said = |w: &str| core::declared_state(&APP, w);
    match cli_runs::ask(&svc.runs_config(), &RunHost { svc, call }, &id, word_asked, &asked.to_string(), true) {
        Err(f) => Outcome::fail(f),
        Ok(cli_runs::Asked::Answer(o)) if o == "taken" => {
            let mut r = result;
            r.set("outcome", "taken");
            Outcome::ok(r)
        }
        // A run's answer is one of its words; anything else carries no state.
        Ok(cli_runs::Asked::Answer(o)) => Outcome::fail(Failure { state: said(&o), ..Failure::new("refused", "The run did not take the mark.") }),
        Ok(cli_runs::Asked::Ended(s)) => Outcome::fail(Failure { state: said(s.word()), ..Failure::new("refused", "That run has already ended.") }),
        Ok(cli_runs::Asked::NoAnswer { .. }) => Outcome {
            result: Some(result),
            error: Some(Failure::new("busy", "The run has not taken the mark within 10 seconds; a mark taken over 30 seconds after it was asked is refused.").with_state("not_taken")),
        },
    }
}

/// A request a background run answers with one word (`set`'s interval, `reresolve`), asked as
/// `mark` asks (`cli_runs::ask`, exclusive: one of a kind waits at a time): `taken` is ok, with
/// `result`; any other answer is a refusal with its state.
fn ask_run(call: &Call, svc: &Services, word: &str, body: &str, mut result: J, not_taken: &str) -> Outcome<J> {
    let id = run_id(call);
    let said = |w: &str| core::declared_state(&APP, w);
    match cli_runs::ask(&svc.runs_config(), &RunHost { svc, call }, &id, word, body, true) {
        Err(f) => Outcome::fail(f),
        Ok(cli_runs::Asked::Answer(o)) if o == "taken" => {
            result.set("outcome", "taken");
            Outcome::ok(result)
        }
        Ok(cli_runs::Asked::Answer(o)) => Outcome::fail(Failure { state: said(&o), ..Failure::new("refused", "The run did not take the request.") }),
        Ok(cli_runs::Asked::Ended(s)) => Outcome::fail(Failure { state: said(s.word()), ..Failure::new("refused", "That run has already ended.") }),
        Ok(cli_runs::Asked::NoAnswer { .. }) => Outcome { result: Some(result), error: Some(Failure::new("busy", not_taken.to_string()).with_state("not_taken")) },
    }
}

/// `set <id> --interval <i>`: the window's interval picker on a background run.
fn set(call: &Call, svc: &Services) -> Outcome<J> {
    let Some(ms) = call.parsed().duration("--interval").filter(|_| call.parsed().given("--interval")).map(|d| d.as_millis() as u32) else {
        return Outcome::fail(late_usage("set", "set needs --interval (the only setting a run changes)."));
    };
    let result = obj! { "id" => run_id(call), "interval_ms" => ms };
    ask_run(call, svc, "interval", &ms.to_string(), result, "The run has not taken the new interval within 10 seconds.")
}

/// `reresolve <id>`: the window's Re-resolve on a background run.
fn reresolve(call: &Call, svc: &Services) -> Outcome<J> {
    let result = obj! { "id" => run_id(call) };
    ask_run(call, svc, "reresolve", "", result, "The run has not begun the lookups within 10 seconds.")
}

/// A run's summary when its last save did not land (`cli_runs::RunFile::ended`): what it says,
/// then where its numbers come from.
fn last_save_lost(summary: &str) -> String {
    format!("{summary} Its last save did not land, so the numbers are from the save before it.")
}

fn runs(call: &Call, svc: &Services) -> Result<J, Failure> {
    let cfg = svc.runs_config();
    let limit = call.parsed().number("--limit").unwrap_or(20) as usize;
    let mut going = 0;
    // Each row rebuilt as it is read; the document goes right after (no pile of documents). A runs
    // folder refused (a link at it or at the data folder, a share, ...) is that refusal, never "no
    // runs"; one that is simply not there is no runs.
    let listing = cli_runs::list_checked(&cfg, &RunHost { svc, call }, limit, |id, file, run, held| {
        let r = rebuilt(&run, file).ok().filter(|r| r.run.as_ref().is_some_and(|m| m.id == id))?;
        let state = r.state.unwrap_or(RunState::Failed);
        going += (run.going && !run.stale(held)) as usize;
        let refs = r.hosts.iter().filter(|h| h.reference).count();
        let (from, to) = r.window.as_ref().map_or((None, None), |w| (Some(w.from.clone()), Some(w.to.clone())));
        let summary = if run.ended.is_some() { last_save_lost(&r.summary()) } else { r.summary() };
        Some(obj! { "id" => id, "file" => shown(file, svc).to_string_lossy().into_owned(), "state" => state.word(), "stale" => run.stale(held), "from" => from, "to" => to, "hosts" => r.hosts.len() - refs, "references" => refs, "summary" => summary })
    })?;
    Ok(runs_result(listing, going))
}

/// `runs`' result from the listing. A listing that was `cut` (the runs folder held more entries
/// than one listing reads) saw only some of the runs: its total is at least that many, and the
/// runs it did not read may be newer, so the summary claims neither "no runs" nor "the newest".
fn runs_result(listing: cli_runs::Listing<J>, going: usize) -> J {
    let (rows, total, skipped, more, cut) = (listing.rows, listing.total, listing.skipped, listing.more, listing.cut);
    let s = if total == 1 { "" } else { "s" };
    let summary = match (total, rows.len(), cut) {
        (0, _, false) => "There are no runs.".to_string(),
        (0, _, true) => "The runs folder holds more entries than one listing reads, and none of those read is a run.".to_string(),
        (t, n, false) => format!("{t} run{s}; the newest {n} listed, {going} of them going on."),
        (t, n, true) => format!("At least {t} run{s}; the runs folder holds more entries than one listing reads, so the {n} listed may not be the newest, {going} of them going on."),
    };
    J::result(summary, vec![("runs", rows.into()), ("runs_total", total.into()), ("cut", cut.into()), ("more", more.into()), ("skipped", skipped.into())])
}
