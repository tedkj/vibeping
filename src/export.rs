//! The log as CSV: one row per line, oldest first, with the time in ISO 8601 with its offset,
//! the host's label and address, the event in words, the duration in seconds and the round trip
//! in milliseconds. UTF-8 with a BOM and CRLF line ends, in the user's own list separator and
//! decimal symbol (Windows' regional settings, the ones Excel opens a .csv with): a Norwegian
//! Excel opens "a;b;12,400" as three columns, "a,b,12.400" as one (PING-1, the family rule).

use crate::clock::ToLocal;
use crate::hosts::clean;
use crate::log::Log;

/// The separators a CSV is written with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsvFormat {
    pub sep: String,
    pub dec: String,
}

impl Default for CsvFormat {
    fn default() -> Self {
        CsvFormat { sep: ",".into(), dec: ".".into() }
    }
}

impl CsvFormat {
    /// The locale's list separator (LOCALE_SLIST) and decimal symbol (LOCALE_SDECIMAL), checked:
    /// a separator that is empty, more than one character, a quote, a line break, a space or a
    /// digit cannot separate fields, and one equal to the decimal symbol would split numbers.
    /// Then: the decimal symbol decides (',' gets ';', anything else ',' and '.'). VibeWiFi's
    /// rule, the family's.
    pub fn from_locale(list: &str, dec: &str) -> CsvFormat {
        let one = |s: &str| {
            let mut c = s.chars();
            match (c.next(), c.next()) {
                (Some(x), None) => Some(x),
                _ => None,
            }
        };
        let dec_ok = one(dec).filter(|c| matches!(c, '.' | ',' | '\u{066B}' | '\u{00B7}'));
        let sep_ok = one(list).filter(|c| !matches!(c, '"' | '\r' | '\n' | ' ' | '\'' | '=') && !c.is_ascii_digit() && !c.is_alphabetic() && Some(*c) != dec_ok);
        match (sep_ok, dec_ok) {
            (Some(s), Some(d)) => CsvFormat { sep: s.to_string(), dec: d.to_string() },
            (None, Some(',')) => CsvFormat { sep: ";".into(), dec: ",".into() },
            (Some(s), None) if s != '.' => CsvFormat { sep: s.to_string(), dec: ".".into() },
            _ => CsvFormat::default(),
        }
    }

    /// One field, quoted when it must be (RFC 4180 with this separator: it, a quote, a line
    /// break or edge spaces). Text from outside (`text`) is cleaned of invisible characters, and
    /// one Excel would run as a formula (= + - @ first) is kept as text by a leading apostrophe.
    pub fn field(&self, v: &str, text: bool) -> String {
        let mut v = if text { clean(v) } else { v.to_string() };
        if text && v.starts_with(['=', '+', '-', '@', '\t', '\r']) {
            v.insert(0, '\'');
        }
        if v.contains(self.sep.as_str()) || v.contains(['"', '\r', '\n']) || v.starts_with(' ') || v.ends_with(' ') {
            format!("\"{}\"", v.replace('"', "\"\""))
        } else {
            v
        }
    }

    /// Thousandths as a number with three decimals in the locale's decimal symbol (12 400 ms
    /// is "12,400" s in Norway).
    pub fn milli(&self, v: u64) -> String {
        self.field(&format!("{}{}{:03}", v / 1000, self.dec, v % 1000), false)
    }

    pub fn header(&self) -> String {
        HEADER.join(&self.sep)
    }
}

pub const HEADER: [&str; 6] = ["time", "host", "address", "event", "duration_s", "rtt_ms"];

/// The whole log (a report reads everything: no cap of the window's). Lines dropped to keep
/// the log bounded are said in the first row.
pub fn csv(log: &Log, to_local: ToLocal, f: &CsvFormat) -> String {
    let mut out = String::with_capacity(64 + log.events.len() * 80);
    out.push('\u{FEFF}');
    out.push_str(&f.header());
    out.push_str("\r\n");
    let row = |out: &mut String, cells: [String; 6]| {
        out.push_str(&cells.join(&f.sep));
        out.push_str("\r\n");
    };
    if log.dropped > 0 {
        let first = log.events.first().map(|e| to_local(e.wall_ms).iso()).unwrap_or_default();
        let note = f.field(&format!("{} older lines were dropped to keep the log within its size", log.dropped), true);
        row(&mut out, [f.field(&first, false), String::new(), String::new(), note, String::new(), String::new()]);
    }
    for e in &log.events {
        let (text, dur, rtt, _) = e.text();
        let dur = dur.map(|ms| f.milli(ms)).unwrap_or_default();
        let rtt = rtt.map(|us| f.milli(us as u64)).unwrap_or_default();
        row(&mut out, [f.field(&to_local(e.wall_ms).iso(), false), f.field(&e.title, true), f.field(&e.address, true), f.field(&text, true), dur, rtt]);
    }
    out
}
