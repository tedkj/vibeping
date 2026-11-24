//! Time, three ways. Durations come from the performance counter (`Instant`, QPC): a clock
//! change cannot stretch or shrink an outage. Times of day come from the wall clock at the
//! moment something happened: a log line says what the clock said then. Sleep is told by
//! Windows' interrupt time with and without the time asleep (`QueryInterruptTime` minus
//! `QueryUnbiasedInterruptTime`): it grows exactly while the computer sleeps, whatever the wall
//! clock does.
//!
//! The engine asks a `Clock`; the tests hand it a `FakeClock` they move by hand.

use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

/// What the engine needs to know about time.
pub trait Clock: Send + Sync {
    /// Milliseconds on a monotonic counter (QPC), from an origin of the clock's own.
    fn now_ms(&self) -> u64;
    /// The wall clock: milliseconds since 1970 (UTC).
    fn wall_ms(&self) -> i64;
    /// Milliseconds this computer has slept since boot (grows only while asleep).
    fn asleep_ms(&self) -> u64;
}

/// The real thing.
pub struct System {
    origin: Instant,
}

impl System {
    pub fn new() -> System {
        System { origin: Instant::now() }
    }
}

impl Default for System {
    fn default() -> Self {
        System::new()
    }
}

impl Clock for System {
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn wall_ms(&self) -> i64 {
        match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_millis() as i64,
            Err(e) => -(e.duration().as_millis() as i64),
        }
    }

    fn asleep_ms(&self) -> u64 {
        use windows_sys::Win32::System::WindowsProgramming::{QueryInterruptTime, QueryUnbiasedInterruptTime};
        let (mut biased, mut unbiased) = (0u64, 0u64);
        // SAFETY: each writes one u64 (100 ns units since boot); the unbiased one leaves sleep out.
        unsafe {
            QueryUnbiasedInterruptTime(&mut unbiased);
            QueryInterruptTime(&mut biased);
        }
        biased.saturating_sub(unbiased) / 10_000
    }
}

/// A clock the tests move by hand: monotonic time, the wall clock (which may jump, as a clock
/// change does) and the time asleep, each on its own.
pub struct FakeClock {
    now: AtomicU64,
    wall: AtomicI64,
    asleep: AtomicU64,
    lock: Mutex<()>,
}

/// 2026-10-22 12:00:00 UTC: where fake wall clocks start.
pub const FAKE_WALL_START: i64 = 1_792_670_400_000;

impl FakeClock {
    pub fn new() -> FakeClock {
        FakeClock { now: AtomicU64::new(0), wall: AtomicI64::new(FAKE_WALL_START), asleep: AtomicU64::new(0), lock: Mutex::new(()) }
    }

    /// Time passes: both clocks move on together.
    pub fn advance(&self, ms: u64) {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.now.fetch_add(ms, Ordering::SeqCst);
        self.wall.fetch_add(ms as i64, Ordering::SeqCst);
    }

    /// Someone sets the clock: only the wall clock moves.
    pub fn set_wall(&self, wall_ms: i64) {
        self.wall.store(wall_ms, Ordering::SeqCst);
    }

    /// The computer sleeps for `ms`: the counters move as Windows' do (QPC and the wall clock
    /// with it, the sleep counter by the same amount).
    pub fn sleep(&self, ms: u64) {
        self.advance(ms);
        self.asleep.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        FakeClock::new()
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    fn wall_ms(&self) -> i64 {
        self.wall.load(Ordering::SeqCst)
    }
    fn asleep_ms(&self) -> u64 {
        self.asleep.load(Ordering::SeqCst)
    }
}

/// A moment as the local clock shows it, with its offset from UTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Local {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// Local minus UTC, in minutes (+120 in Norway's summer).
    pub offset_min: i32,
}

impl Local {
    /// "14:03:11": the log's time column.
    pub fn time(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }

    /// "2026-10-22T14:03:11+02:00": ISO 8601 with the offset (the CSV export).
    pub fn iso(&self) -> String {
        let sign = if self.offset_min < 0 { '-' } else { '+' };
        let off = self.offset_min.unsigned_abs();
        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}", self.year, self.month, self.day, self.hour, self.minute, self.second, off / 60, off % 60)
    }

    /// "2026-10-22 14:03": a file name's date and time.
    pub fn stamp(&self) -> String {
        format!("{:04}-{:02}-{:02} {:02}{:02}", self.year, self.month, self.day, self.hour, self.minute)
    }
}

/// How the window turns a wall-clock moment into local time (the tests use UTC).
pub type ToLocal = fn(i64) -> Local;

/// UTC parts of a moment (civil from days, Howard Hinnant's algorithm): total for any i64 ms
/// a clock can give.
pub fn utc(wall_ms: i64) -> Local {
    let secs = wall_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    Local {
        year: year.clamp(0, 9999) as u16,
        month,
        day,
        hour: (sod / 3600) as u8,
        minute: (sod % 3600 / 60) as u8,
        second: (sod % 60) as u8,
        offset_min: 0,
    }
}

/// The local time of a moment, by the time zone rules that held then (summer time included):
/// `SystemTimeToTzSpecificLocalTime` on the current zone. UTC when Windows cannot say.
pub fn local(wall_ms: i64) -> Local {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // FILETIME: 100 ns units since 1601.
    let ticks = (wall_ms as i128 + 11_644_473_600_000) * 10_000;
    if !(0..=i64::MAX as i128).contains(&ticks) {
        return utc(wall_ms);
    }
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut u: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut l: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: plain structs in, plain structs out; a null zone means the current one.
    let ok = unsafe { FileTimeToSystemTime(&ft, &mut u) != 0 && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &u, &mut l) != 0 };
    if !ok {
        return utc(wall_ms);
    }
    let parts = Local { year: l.wYear, month: l.wMonth as u8, day: l.wDay as u8, hour: l.wHour as u8, minute: l.wMinute as u8, second: l.wSecond as u8, offset_min: 0 };
    // The offset: the local reading minus the UTC one, both as minutes since an epoch.
    let mins = |p: &Local| days_from_civil(p.year as i64, p.month as i64, p.day as i64) * 1440 + p.hour as i64 * 60 + p.minute as i64;
    let off = mins(&parts) - mins(&utc(wall_ms));
    Local { offset_min: off.clamp(-24 * 60, 24 * 60) as i32, ..parts }
}

/// How the command line turns a local date and time into a wall-clock moment (the tests use
/// `utc_wall`). Any answer; a time the clocks skip that day is caught by turning it back.
pub type FromLocal = fn(&Local) -> Option<i64>;

/// A UTC date and time as wall-clock milliseconds (`utc`'s inverse).
pub fn utc_wall(l: &Local) -> Option<i64> {
    let days = days_from_civil(l.year as i64, l.month as i64, l.day as i64);
    Some((days * 86_400 + l.hour as i64 * 3600 + l.minute as i64 * 60 + l.second as i64) * 1000)
}

/// A local date and time as a wall-clock moment, by the time zone rules of that day (summer time
/// included): `TzSpecificLocalTimeToSystemTime` on the current zone. None when Windows cannot say.
pub fn local_wall(l: &Local) -> Option<i64> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
    let local = SYSTEMTIME { wYear: l.year, wMonth: l.month as u16, wDayOfWeek: 0, wDay: l.day as u16, wHour: l.hour as u16, wMinute: l.minute as u16, wSecond: l.second as u16, wMilliseconds: 0 };
    let mut u: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    // SAFETY: plain structs in, plain structs out; a null zone means the current one.
    let ok = unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut u) != 0 && SystemTimeToFileTime(&u, &mut ft) != 0 };
    let ticks = ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64;
    ok.then(|| ticks / 10_000 - 11_644_473_600_000)
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A duration as the log shows it: "0.8 s", "12 s", "4 min 10 s", "1 h 02 min".
pub fn duration(ms: u64) -> String {
    if ms < 10_000 {
        let tenths = (ms + 50) / 100;
        return format!("{}.{} s", tenths / 10, tenths % 10);
    }
    let s = (ms + 500) / 1000;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{} h {:02} min", s / 3600, s % 3600 / 60)
    }
}

/// "00:14:32": how long a run has gone on.
pub fn clock_text(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}
