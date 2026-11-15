//! The list: what the user pasted, one host per line (`address-or-name [label]`), and the names
//! in it resolved to the addresses the board pings. Parsing is pure; resolution goes through
//! `Resolve` so the window is tested on fake names.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

/// At most this many hosts on a board (the in-flight bound and the rate cap are sized for it).
pub const MAX_HOSTS: usize = 100;
/// A pasted list longer than this is refused before it is parsed (100 hosts with long labels
/// fit many times over).
pub const MAX_TEXT: usize = 64 * 1024;

/// What a tile pings: an address, and for a link-local IPv6 address its zone (the interface
/// number, `fe80::1%12`). Zero is no zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Target {
    pub ip: IpAddr,
    pub scope: u32,
}

impl Target {
    pub fn new(ip: IpAddr) -> Target {
        Target { ip, scope: 0 }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.ip, self.scope) {
            (IpAddr::V6(a), s) if s != 0 => write!(f, "{a}%{s}"),
            (ip, _) => write!(f, "{ip}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Family {
    /// The system's first answer.
    #[default]
    Auto,
    V4,
    V6,
}

impl Family {
    pub fn index(self) -> i32 {
        match self {
            Family::Auto => 0,
            Family::V4 => 1,
            Family::V6 => 2,
        }
    }
    pub fn from_index(i: i32) -> Family {
        match i {
            1 => Family::V4,
            2 => Family::V6,
            _ => Family::Auto,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Family::Auto => "auto",
            Family::V4 => "ipv4",
            Family::V6 => "ipv6",
        }
    }
    pub fn from_key(k: &str) -> Family {
        match k {
            "ipv4" => Family::V4,
            "ipv6" => Family::V6,
            _ => Family::Auto,
        }
    }
    pub fn fits(self, ip: IpAddr) -> bool {
        match self {
            Family::Auto => true,
            Family::V4 => ip.is_ipv4(),
            Family::V6 => ip.is_ipv6(),
        }
    }
}

/// One host of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The address or name as written (brackets taken off an IPv6 literal).
    pub host: String,
    /// The rest of the line, trimmed; may be empty. Raw: cleaned where it is shown.
    pub label: String,
    /// 1-based line number in the pasted text.
    pub line: usize,
    /// Set for an address: it needs no lookup.
    pub literal: Option<Target>,
}

impl Entry {
    /// What the tile and the log call it: the label, or the host when there is none.
    pub fn title(&self) -> String {
        let l = clean(&self.label);
        if l.is_empty() { clean(&self.host) } else { l }
    }
}

/// A pasted list, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub entries: Vec<Entry>,
    /// Lines that named a host already in the list: (its line, the line kept).
    pub merged: Vec<(usize, usize)>,
    /// What keeps the list from being used, in words (one per bad line, the count last).
    pub errors: Vec<String>,
}

impl Parsed {
    pub fn ok(&self) -> bool {
        self.errors.is_empty() && !self.entries.is_empty()
    }

    /// "42 hosts · 2 duplicates merged (lines 9, 12)", or the first problems.
    pub fn note(&self) -> String {
        if !self.errors.is_empty() {
            let mut e: Vec<String> = self.errors.iter().take(3).cloned().collect();
            if self.errors.len() > 3 {
                e.push(format!("and {} more", self.errors.len() - 3));
            }
            return e.join(" · ");
        }
        if self.entries.is_empty() {
            return "No hosts yet: one per line, an address or a name, then a label if you like.".into();
        }
        let n = self.entries.len();
        let mut s = format!("{n} host{}", if n == 1 { "" } else { "s" });
        if !self.merged.is_empty() {
            let lines: Vec<String> = self.merged.iter().take(6).map(|(l, _)| l.to_string()).collect();
            let more = if self.merged.len() > 6 { ", …" } else { "" };
            s.push_str(&format!(
                " · {} duplicate{} merged (line{} {}{more})",
                self.merged.len(),
                if self.merged.len() == 1 { "" } else { "s" },
                if self.merged.len() == 1 { "" } else { "s" },
                lines.join(", ")
            ));
        }
        s
    }
}

/// Characters that change how the text around them reads without showing themselves: controls,
/// bidirectional embeddings, overrides, isolates and marks, zero-width spaces and line
/// separators, the soft hyphen and the Unicode tag characters (U+E0000..U+E007F): VibeTemplate's
/// set. ZWNJ and ZWJ (U+200C, U+200D) stay: emoji and Persian or Indic names need them.
pub fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{E0000}'..='\u{E007F}')
}

/// Text from outside (a pasted label, a list file, a name) as it may be shown or reported: no
/// invisible characters, at most 255 characters.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !invisible(*c)).take(255).collect()
}

/// An address as written: IPv4, IPv6 (in brackets or not) with an optional numeric zone.
/// `Ok(None)`: not an address (maybe a name); `Err`: an address with a bad zone.
pub fn parse_address(s: &str) -> Result<Option<Target>, String> {
    let s = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')).unwrap_or(s);
    if let Some((a, zone)) = s.split_once('%') {
        let Ok(ip) = a.parse::<Ipv6Addr>() else { return Ok(None) };
        return match zone.parse::<u32>() {
            Ok(z) => Ok(Some(Target { ip: IpAddr::V6(ip), scope: z })),
            Err(_) => Err(format!("“{}”: the zone must be the interface's number, as ipconfig shows it (fe80::1%12)", clean(s))),
        };
    }
    Ok(s.parse::<IpAddr>().ok().map(Target::new))
}

/// A host name: letters (any script: Windows resolves international names), digits, '-', '_'
/// and '.', at most 253 characters, no empty label. Ranges, URLs and ports are not names.
pub fn valid_name(s: &str) -> bool {
    let s = s.strip_suffix('.').unwrap_or(s);
    !s.is_empty()
        && s.chars().count() <= 253
        && s.split('.').all(|l| !l.is_empty() && l.chars().count() <= 63 && !l.starts_with('-'))
        && s.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Read a pasted list. Blank lines and lines starting with `#` are skipped; the first word is
/// the host, the rest of the line its label (a label starting with `#` is a comment). A host
/// already in the list (the same address, or the same name in any case) is merged into the
/// first: noted, not an error. More than `MAX_HOSTS` is refused with the count.
pub fn parse(text: &str) -> Parsed {
    let mut p = Parsed::default();
    if text.len() > MAX_TEXT {
        p.errors.push(format!("The list is {} KB: at most {} KB.", text.len() / 1024, MAX_TEXT / 1024));
        return p;
    }
    // Key -> index in entries: the same address, or the same name (case and a final dot aside).
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let t = raw.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let (host, rest) = match t.find(char::is_whitespace) {
            Some(at) => (&t[..at], t[at..].trim()),
            None => (t, ""),
        };
        let label = if rest.starts_with('#') { "" } else { rest };
        let literal = match parse_address(host) {
            Ok(l) => l,
            Err(e) => {
                p.errors.push(format!("line {line}: {e}"));
                continue;
            }
        };
        let host = host.strip_prefix('[').and_then(|r| r.strip_suffix(']')).unwrap_or(host);
        if literal.is_none() && (host.chars().any(invisible) || !valid_name(host)) {
            let why = if host.contains('/') && host.split('/').next().is_some_and(|a| a.parse::<IpAddr>().is_ok()) {
                " (a range: VibeScan scans subnets)"
            } else if host.contains("://") {
                " (a web address: write only the host)"
            } else {
                ""
            };
            p.errors.push(format!("line {line}: “{}” is not an address or a host name{why}", clean(host)));
            continue;
        }
        let key = match literal {
            Some(t) => t.to_string(),
            None => host.trim_end_matches('.').to_lowercase(),
        };
        if let Some(&first) = seen.get(&key) {
            p.merged.push((line, p.entries[first].line));
            continue;
        }
        seen.insert(key, p.entries.len());
        p.entries.push(Entry { host: host.to_string(), label: label.to_string(), line, literal });
    }
    if p.entries.len() > MAX_HOSTS {
        p.errors.push(format!("{} hosts: a board takes at most {MAX_HOSTS}.", p.entries.len()));
    }
    p
}

// ---------- resolution ----------

/// Why a name gave no address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unresolved {
    /// The name does not exist (an answer).
    NotFound,
    /// It exists but has no address of the family asked for (an answer).
    NoAddress(Family),
    /// The question could not be answered now (DNS did not answer): unknown, not "none".
    Failed(String),
}

impl Unresolved {
    /// In words, for the tile and the log.
    pub fn words(&self) -> String {
        match self {
            Unresolved::NotFound => "no such name".into(),
            Unresolved::NoAddress(Family::V4) => "no IPv4 address".into(),
            Unresolved::NoAddress(Family::V6) => "no IPv6 address".into(),
            Unresolved::NoAddress(Family::Auto) => "no address".into(),
            Unresolved::Failed(e) => format!("lookup failed ({e})"),
        }
    }
}

/// Name lookups, behind a trait so the window runs against fakes.
pub trait Resolve: Send + Sync {
    /// Every address the system gives for `name`, in its order, of the family asked for.
    fn lookup(&self, name: &str, family: Family) -> Result<Vec<Target>, Unresolved>;
}

/// The first address of the family asked for (Auto: the system's first answer).
pub fn pick(addrs: &[Target], family: Family) -> Option<Target> {
    addrs.iter().copied().find(|a| family.fits(a.ip))
}

/// Resolve one entry: an address as it is, a name through `r`.
pub fn resolve(r: &dyn Resolve, e: &Entry, family: Family) -> Result<Target, Unresolved> {
    if let Some(t) = e.literal {
        return if family.fits(t.ip) { Ok(t) } else { Err(Unresolved::NoAddress(family)) };
    }
    let all = r.lookup(&e.host, family)?;
    pick(&all, family).ok_or(Unresolved::NoAddress(family))
}

/// Windows' resolver (`GetAddrInfoW`): its DNS settings, cache, hosts file, LLMNR and mDNS,
/// international names. A link-local answer keeps its zone.
pub struct System;

impl Resolve for System {
    fn lookup(&self, name: &str, family: Family) -> Result<Vec<Target>, Unresolved> {
        use windows_sys::Win32::Networking::WinSock::*;
        winsock();
        let w = crate::host::wide(name);
        let mut hints: ADDRINFOW = unsafe { std::mem::zeroed() };
        hints.ai_family = match family {
            Family::Auto => AF_UNSPEC as i32,
            Family::V4 => AF_INET as i32,
            Family::V6 => AF_INET6 as i32,
        };
        hints.ai_socktype = SOCK_STREAM; // one answer per address, not one per socket type
        let mut res: *mut ADDRINFOW = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name, zeroed hints; the answer list is ours to free.
        let r = unsafe { GetAddrInfoW(w.as_ptr(), std::ptr::null(), &hints, &mut res) };
        if r != 0 {
            return Err(lookup_error(r, family));
        }
        let mut out = Vec::new();
        let mut p = res;
        while !p.is_null() {
            // SAFETY: a node of the list GetAddrInfoW returned; ai_addr points at a sockaddr of
            // ai_addrlen bytes whose family says which.
            unsafe {
                let ai = &*p;
                if !ai.ai_addr.is_null() {
                    if ai.ai_family == AF_INET as i32 && ai.ai_addrlen >= size_of::<SOCKADDR_IN>() {
                        let sa = &*(ai.ai_addr as *const SOCKADDR_IN);
                        out.push(Target::new(IpAddr::V4(std::net::Ipv4Addr::from(sa.sin_addr.S_un.S_addr.to_ne_bytes()))));
                    } else if ai.ai_family == AF_INET6 as i32 && ai.ai_addrlen >= size_of::<SOCKADDR_IN6>() {
                        let sa = &*(ai.ai_addr as *const SOCKADDR_IN6);
                        let ip = Ipv6Addr::from(sa.sin6_addr.u.Byte);
                        let scope = if is_link_local(ip) { sa.Anonymous.sin6_scope_id } else { 0 };
                        out.push(Target { ip: IpAddr::V6(ip), scope });
                    }
                }
                p = ai.ai_next;
            }
        }
        // SAFETY: the list GetAddrInfoW returned, freed once.
        unsafe { FreeAddrInfoW(res) };
        let mut uniq = Vec::new();
        for t in out {
            if !uniq.contains(&t) {
                uniq.push(t); // a handful of answers: a scan is fine
            }
        }
        Ok(uniq)
    }
}

pub fn is_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// GetAddrInfoW's error: "no such host" and "no data" are answers; anything else (a DNS
/// server that did not answer, no network) leaves the name unknown.
pub fn lookup_error(code: i32, family: Family) -> Unresolved {
    match code {
        11001 => Unresolved::NotFound,           // WSAHOST_NOT_FOUND
        11004 => Unresolved::NoAddress(family),  // WSANO_DATA
        c => Unresolved::Failed(match c {
            11002 => "the DNS server did not answer".into(), // WSATRY_AGAIN
            _ => clean(&std::io::Error::from_raw_os_error(c).to_string()),
        }),
    }
}

fn winsock() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use windows_sys::Win32::Networking::WinSock::{WSADATA, WSAStartup};
        let mut d: WSADATA = unsafe { std::mem::zeroed() };
        // SAFETY: version 2.2 into a zeroed WSADATA; never cleaned up (process lifetime).
        unsafe { WSAStartup(0x0202, &mut d) };
    });
}

/// Scripted names for the tests: each name's answers in the system's order; `fail` names get
/// no answer (a DNS timeout). Shared, so a test can change an answer under a running board.
#[derive(Default)]
pub struct FakeResolve {
    pub names: std::sync::Mutex<HashMap<String, Vec<Target>>>,
    pub fail: std::sync::Mutex<std::collections::HashSet<String>>,
    pub asked: std::sync::Mutex<Vec<String>>,
}

impl FakeResolve {
    pub fn set(&self, name: &str, addrs: &[&str]) {
        let v = addrs.iter().map(|a| parse_address(a).unwrap().unwrap()).collect();
        self.names.lock().unwrap().insert(name.to_lowercase(), v);
    }
}

impl Resolve for FakeResolve {
    fn lookup(&self, name: &str, family: Family) -> Result<Vec<Target>, Unresolved> {
        self.asked.lock().unwrap().push(name.to_string());
        if self.fail.lock().unwrap().contains(&name.to_lowercase()) {
            return Err(Unresolved::Failed("the DNS server did not answer".into()));
        }
        let all = self.names.lock().unwrap().get(&name.to_lowercase()).cloned().ok_or(Unresolved::NotFound)?;
        Ok(all.into_iter().filter(|t| family.fits(t.ip)).collect())
    }
}
