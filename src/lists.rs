//! Named lists, saved: `lists.json` in %APPDATA%\com.tedkj.vibeping, prefs.json's sibling under
//! the same rules (`prefs::Store`: written whole or not at all, a garbled file kept aside, an
//! unreadable one never written over, this window's changes put onto the newest file). Each list
//! is the text as pasted, its address family and its interval; `last` is the board as last
//! applied (named or not), restored at start.

use crate::board::INTERVALS_MS;
use crate::hosts::{Family, MAX_TEXT, clean};
use serde::{Deserialize, Serialize};

/// Lists kept at most (a hand-edited file with thousands is cut).
pub const MAX_LISTS: usize = 200;
/// A list's name, in characters.
pub const MAX_NAME: usize = 80;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedList {
    pub name: String,
    pub text: String,
    /// "auto", "ipv4" or "ipv6".
    pub family: String,
    pub interval_ms: u32,
}

impl Default for SavedList {
    fn default() -> Self {
        SavedList { name: String::new(), text: String::new(), family: "auto".into(), interval_ms: 1000 }
    }
}

impl SavedList {
    pub fn family(&self) -> Family {
        Family::from_key(&self.family)
    }

    /// Same hosts, family and interval (the name aside).
    pub fn same_content(&self, o: &SavedList) -> bool {
        self.text == o.text && self.family == o.family && self.interval_ms == o.interval_ms
    }

    fn sanitized(mut self) -> SavedList {
        if !INTERVALS_MS.contains(&self.interval_ms) {
            self.interval_ms = 1000;
        }
        if !["auto", "ipv4", "ipv6"].contains(&self.family.as_str()) {
            self.family = "auto".into();
        }
        if self.text.len() > MAX_TEXT {
            // Cut at a character boundary of this same string.
            let mut end = MAX_TEXT;
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.truncate(end);
        }
        self.name = list_name(&self.name);
        self
    }
}

/// A list's name as the window keeps it: invisible characters out, trimmed, at most
/// `MAX_NAME` characters.
pub fn list_name(s: &str) -> String {
    clean(s).trim().chars().take(MAX_NAME).collect::<String>().trim().to_string()
}

/// How lists are ordered: by name, case aside, then exactly (a total order).
fn order_key(name: &str) -> (String, String) {
    (name.to_lowercase(), name.to_string())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Lists {
    pub lists: Vec<SavedList>,
    pub last: Option<SavedList>,
}

impl Lists {
    /// Only what the window could have written survives a hand-edited file: valid families and
    /// intervals, named lists with distinct names (the first of a name wins), sorted, at most
    /// `MAX_LISTS`.
    pub fn sanitized(mut self) -> Lists {
        let mut seen = std::collections::HashSet::new();
        let mut v: Vec<SavedList> = Vec::new();
        for l in self.lists.drain(..).map(SavedList::sanitized) {
            if !l.name.is_empty() && seen.insert(l.name.to_lowercase()) {
                v.push(l);
            }
        }
        v.sort_by_cached_key(|l| order_key(&l.name));
        v.truncate(MAX_LISTS);
        Lists { lists: v, last: self.last.map(SavedList::sanitized) }
    }

    pub fn names(&self) -> Vec<String> {
        self.lists.iter().map(|l| l.name.clone()).collect()
    }

    pub fn position(&self, name: &str) -> Option<usize> {
        let k = name.to_lowercase();
        self.lists.iter().position(|l| l.name.to_lowercase() == k)
    }

    pub fn find(&self, name: &str) -> Option<&SavedList> {
        self.position(name).map(|i| &self.lists[i])
    }

    /// Whether a list of this name can be saved: one of that name is there to replace, or there
    /// is room for one more (PING-3).
    pub fn has_room_for(&self, name: &str) -> bool {
        self.lists.len() < MAX_LISTS || self.position(name).is_some()
    }

    /// Save under its name, replacing a list of the same name (case aside). Full (`MAX_LISTS`
    /// and a new name): nothing changes, and false says so (never saved and then cut).
    pub fn save_as(&mut self, l: SavedList) -> bool {
        let l = l.sanitized();
        if l.name.is_empty() || !self.has_room_for(&l.name) {
            return false;
        }
        if let Some(i) = self.position(&l.name) {
            self.lists.remove(i);
        }
        let at = self.lists.partition_point(|x| order_key(&x.name) < order_key(&l.name));
        self.lists.insert(at, l);
        true
    }

    pub fn delete(&mut self, name: &str) {
        if let Some(i) = self.position(name) {
            self.lists.remove(i);
        }
    }
}
