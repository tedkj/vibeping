//! A small JSON file the app remembers things in (theme, window choices, recent entries).
//! Missing or garbled means defaults, but a garbled file is never written over: the first save
//! keeps it aside as `prefs.json.broken` (replacing an older copy, as in VibeBackup), and the
//! window says so (a file that turns garbled while the window is open too: `take_garbled`). A
//! file that is there but cannot be read right now is never overwritten. The window's changes
//! are kept as changes, not as a merged value: every write reads the file afresh and puts the
//! unwritten changes onto what it read, so another instance's prefs stay, even when this window
//! started on defaults because the file could not be read then. Writes
//! happen off the UI thread, whole or not at all.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// One change of this window's to the prefs (set a field, remember an entry), applied onto the
/// newest prefs right before each write.
pub type Change<T> = Arc<dyn Fn(&mut T) + Send + Sync>;

pub struct Store<T> {
    path: PathBuf,
    /// This window's changes that are not in the file yet, oldest first.
    changes: Arc<Mutex<Vec<Change<T>>>>,
    /// This window's prefs as last loaded or written: what the changes go onto when the file is
    /// missing or garbled.
    own: Arc<Mutex<T>>,
    write: Arc<Mutex<()>>,
    /// `load` found the file garbled.
    broken: Arc<AtomicBool>,
    /// The garbled file `load` found (told at start); cleared once a good file is written.
    noted: Arc<AtomicBool>,
    /// A garbled file was kept aside and the good one not written yet.
    aside: Arc<AtomicBool>,
    /// A garbled file was kept aside and replaced that nobody has told the user about yet.
    garbled_new: Arc<AtomicBool>,
    /// `load` found the file there but unreadable (not missing, not garbled): the window started
    /// blind and reads it again (`reread`) until it can.
    unread: Arc<AtomicBool>,
    /// The last write found the command line's lock held for all of `CROSS_WAIT`: its changes
    /// wait, and the writer thread tries again by itself (`waiting_for_lock`).
    lock_wait: Arc<AtomicBool>,
    /// From now on nothing is written (`stop`): only a write already inside `write_atomic` can
    /// still land, whole or not at all.
    stopped: Arc<AtomicBool>,
    /// Never written (portable on a write-protected stick): changes live in memory only.
    memory_only: bool,
}

/// What a read of a file that could not be read at start found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reread {
    /// Still unreadable: nothing changes, try again later.
    Unreadable,
    /// Read (or gone: then the window's own stand): `view` has it, with the unwritten changes.
    Read,
    /// Garbled: noted like a garbled file at start (`broken`), kept aside by the next write.
    Garbled,
}

impl<T> Clone for Store<T> {
    fn clone(&self) -> Self {
        Store {
            path: self.path.clone(),
            changes: self.changes.clone(),
            own: self.own.clone(),
            write: self.write.clone(),
            broken: self.broken.clone(),
            noted: self.noted.clone(),
            aside: self.aside.clone(),
            garbled_new: self.garbled_new.clone(),
            unread: self.unread.clone(),
            lock_wait: self.lock_wait.clone(),
            stopped: self.stopped.clone(),
            memory_only: self.memory_only,
        }
    }
}

/// A lock that a panic elsewhere does not turn into a second one (the test rigs flush in Drop).
fn lock<X>(m: &Mutex<X>) -> MutexGuard<'_, X> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a garbled file is kept: `prefs.json.broken`.
pub fn broken_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".broken");
    path.with_file_name(name)
}

/// Defaults when the file is missing or garbled; an error when it is there but unreadable now.
pub fn read<T: DeserializeOwned + Default>(path: &Path) -> std::io::Result<T> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(serde_json::from_str(&t).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::InvalidData => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// Whole or not at all: a crash or a power cut mid-write leaves the old file. The temp file sits
/// beside the target and is this process's own (named by its id, and made create-new), so
/// neither a second instance writing at the same moment nor a file of the user's that happens to
/// have its name is ever written into or removed: a name already taken moves on to the next.
/// It is on the disk (`sync_all`, FlushFileBuffers) before it takes the name, so a power cut
/// right after cannot leave the name on zeros, and it is removed on every error. std's
/// rename replaces with POSIX semantics on NTFS: a reader holding the file open (another
/// instance, a scanner) does not block it, where MoveFileExW is refused. The new file takes the
/// folder's attributes and ACL, as before.
pub fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let pid = std::process::id();
    let mut n = 0;
    let (tmp, mut file) = loop {
        let tmp = path.with_extension(if n == 0 { format!("{pid}.tmp") } else { format!("{pid}-{n}.tmp") });
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 20 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let r = file.write_all(body).and_then(|_| file.sync_all());
    drop(file);
    let r = r.and_then(|_| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// A temp file this old is no write under way.
const STALE_TMP: std::time::Duration = std::time::Duration::from_secs(60);

/// `write_atomic`'s temp files for `path` that a process left when it ended mid-write (an exit
/// bounded on a slow share, a crash) go, once a minute old: they never stay for good.
/// Only the names it makes (`prefs.<pid>.tmp`, `prefs.<pid>-<n>.tmp`) in the store's own folder;
/// another instance's write under way is younger.
fn sweep_temps(path: &Path) {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(mid) = name.to_str().and_then(|n| n.strip_prefix(stem)).and_then(|n| n.strip_prefix('.')).and_then(|n| n.strip_suffix(".tmp")) else { continue };
        let ours = match mid.split_once('-') {
            Some((pid, n)) => digits(pid) && digits(n),
            None => digits(mid),
        };
        if ours && e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age >= STALE_TMP) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// How long a write waits for the command line's lock beside the file (`cross_lock`).
pub const CROSS_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The lock beside `path` (`<name>.lock`, the one the command line takes for lists.json: the
/// guard's `lock_or_busy_at` through the folder held as itself), waited for at most `CROSS_WAIT`,
/// as VibeDNS's window does. `Some(Some(lock))`: held until it drops; `None`: not taken within the
/// wait (another holds it, or is just letting go of it: the guard answers `Busy` for both, and
/// every answer but the ones below is tried again within the wait) or the store was stopped;
/// `Some(None)`: it can never be taken (the folder is not one the guard holds or can make, such as
/// a profile on a server, or a link, a folder or a file with another name sits at the
/// lock's name): the write goes on unlocked, as before, since the command line refuses to change
/// the file then. Polled 20 ms apart for the first second, then 100 ms.
fn cross_lock(path: &Path, stopped: &AtomicBool) -> Option<Option<crate::cli_guard::Lock>> {
    use crate::cli_guard as guard;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return Some(None) };
    let mut lock_name = name.to_os_string();
    lock_name.push(".lock");
    let Some(lock_name) = lock_name.to_str().map(str::to_string) else { return Some(None) };
    let start = std::time::Instant::now();
    if stopped.load(Ordering::SeqCst) {
        return None;
    }
    // The folder is held once for the whole wait, made when missing, so the very first save of a
    // fresh profile takes the lock too (unlocked, a first change and a command line's change at
    // the same instant lost one); a folder that cannot be made writes unlocked, and fails, as before.
    // The guard makes the folder but not a missing one above it: a fresh portable copy's
    // `VibePing-data` is made first (one folder; in the profile that is AppData, always there).
    if let Some(up) = dir.parent() {
        let _ = std::fs::create_dir(up);
    }
    let Ok(folder) = guard::own_folder(dir, &[], true) else { return Some(None) };
    loop {
        // Stopped (the exit gave up): no lock is taken any more.
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        match folder.lock_or_busy(&lock_name) {
            Ok(l) => return Some(Some(l)),
            Err(guard::AtError::Link | guard::AtError::NotAFile | guard::AtError::NotAFolder | guard::AtError::Name) => return Some(None),
            Err(_) => {}
        }
        let waited = start.elapsed();
        if waited >= CROSS_WAIT {
            return None;
        }
        let pause = if waited < std::time::Duration::from_secs(1) { 20 } else { 100 };
        std::thread::sleep(std::time::Duration::from_millis(pause));
    }
}

impl<T: Serialize + DeserializeOwned + Default + Clone + PartialEq + Send + 'static> Store<T> {
    pub fn new(path: PathBuf) -> Store<T> {
        Store {
            path,
            changes: Default::default(),
            own: Default::default(),
            write: Default::default(),
            broken: Default::default(),
            noted: Default::default(),
            aside: Default::default(),
            garbled_new: Default::default(),
            unread: Default::default(),
            lock_wait: Default::default(),
            stopped: Default::default(),
            memory_only: false,
        }
    }

    /// A store that reads `path` but never writes anything (portable mode on a write-protected
    /// stick): the window's changes live in memory and are lost at exit.
    pub fn memory_only(path: PathBuf) -> Store<T> {
        Store { memory_only: true, ..Store::new(path) }
    }

    pub fn is_memory_only(&self) -> bool {
        self.memory_only
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The prefs, defaults when missing, garbled or unreadable now. Reads only; a garbled file
    /// is noted (`broken`) and kept aside by the first write, an unreadable one is noted
    /// (`unread`) and read again by `reread`. Stale temp files of an earlier write go (not from
    /// a memory-only store, which removes nothing either).
    pub fn load(&self) -> T {
        if !self.memory_only {
            sweep_temps(&self.path);
        }
        let v = match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| {
                self.broken.store(true, Ordering::Relaxed);
                self.noted.store(true, Ordering::SeqCst);
                T::default()
            }),
            Err(e) => {
                self.unread.store(e.kind() != std::io::ErrorKind::NotFound, Ordering::SeqCst);
                T::default()
            }
        };
        *lock(&self.own) = v.clone();
        v
    }

    /// `load` found the file there but could not read it: the window starts blind (its changes
    /// wait in memory, nothing is written) until `reread` can.
    pub fn unread(&self) -> bool {
        self.unread.load(Ordering::SeqCst)
    }

    /// Read a file `load` could not read, again (off the window's thread: it is the disk). Read:
    /// what it holds becomes this window's base (`view`). Under the write lock, so it never
    /// undoes a write under way.
    pub fn reread(&self) -> Reread {
        let _w = lock(&self.write);
        let r = match std::fs::read(&self.path) {
            Ok(b) => match serde_json::from_slice::<T>(&b) {
                Ok(v) => {
                    *lock(&self.own) = v;
                    Reread::Read
                }
                Err(_) => {
                    self.broken.store(true, Ordering::Relaxed);
                    self.noted.store(true, Ordering::SeqCst);
                    Reread::Garbled
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Reread::Read,
            Err(_) => Reread::Unreadable,
        };
        if r != Reread::Unreadable {
            self.unread.store(false, Ordering::SeqCst);
        }
        r
    }

    /// Take the file as it is now as this window's base (`view`), so what another program wrote
    /// since (the command line's `list save`) shows. Only a file that reads cleanly: a missing,
    /// garbled or unreadable one leaves the base as it was (those keep their own rules), and so
    /// does a memory-only store (its base holds the window's changes). Under the write lock, off the
    /// window's thread (it is the disk).
    pub fn refresh(&self) {
        if self.memory_only {
            return;
        }
        let _w = lock(&self.write);
        if let Ok(b) = std::fs::read(&self.path)
            && let Ok(v) = serde_json::from_slice::<T>(&b)
        {
            *lock(&self.own) = v;
        }
    }

    /// The prefs as this window sees them: the last read or write with its unwritten changes on
    /// top. Memory only, never the disk (the window's thread asks).
    pub fn view(&self) -> T {
        let changes = lock(&self.changes);
        let mut v = lock(&self.own).clone();
        for f in changes.iter() {
            f(&mut v);
        }
        v
    }

    /// `load` found the file garbled (the window tells the user).
    pub fn broken(&self) -> bool {
        self.broken.load(Ordering::Relaxed)
    }

    /// Whether a garbled file was kept aside and replaced since this was last asked (not the one
    /// `load` found at start, which the window tells by `broken`): the window says so once.
    pub fn take_garbled(&self) -> bool {
        self.garbled_new.swap(false, Ordering::SeqCst)
    }

    /// One change of this window's: kept until it is in the file, and written now (`flush`). Call
    /// it off the UI thread (it reads the file).
    pub fn change(&self, f: Change<T>) {
        self.push(f);
        self.flush();
    }

    /// One change of this window's, kept (memory only: the window's thread may call it) until a
    /// `flush` puts it in the file.
    pub fn push(&self, f: Change<T>) {
        lock(&self.changes).push(f);
    }

    /// From now on nothing is written: `flush` checks it after taking the store's write, after the
    /// lock is taken and right before writing, so only a write already inside `write_atomic` can
    /// still land (whole or not at all). Changes still waiting are lost, as they are when the
    /// process ends.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// Whether `stop` was called.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Whether the last write met the command line's lock held for all of its wait and left its
    /// changes waiting: the writer thread tries again by itself.
    pub fn waiting_for_lock(&self) -> bool {
        self.lock_wait.load(Ordering::SeqCst) && !lock(&self.changes).is_empty()
    }

    /// Write the unwritten changes: read the file afresh, put every change onto it in order,
    /// write the result, and only then forget the changes. While the file cannot be read nothing
    /// is written and the changes wait for the next write (one still waiting at exit is lost:
    /// never this window's defaults over a file it could not read). A garbled file is kept aside
    /// right before its replacement is written (never written over), and a garbled or missing one
    /// is replaced by this window's own prefs with the changes.
    pub fn flush(&self) {
        let _w = lock(&self.write);
        // Stopped while this waited for the write: nothing more lands.
        if self.stopped() {
            return;
        }
        let n = lock(&self.changes).len();
        if n == 0 {
            return;
        }
        // Memory only: the changes go onto this window's own prefs, and nothing touches the disk.
        if self.memory_only {
            let mut changes = lock(&self.changes);
            let mut own = lock(&self.own);
            for f in changes.drain(..n) {
                f(&mut own);
            }
            return;
        }
        // Across processes: the lock the command line takes beside lists.json while it changes it
        // (`lists.json.lock`), so a window's save and a `list save` at the same instant never write
        // over each other: the whole read, change and write below happen under it. Not taken
        // within `CROSS_WAIT`: nothing is written now and the changes wait (the writer thread tries
        // again by itself).
        let held = cross_lock(&self.path, &self.stopped);
        self.lock_wait.store(held.is_none(), Ordering::SeqCst);
        let Some(_held) = held else { return };
        // The exit may have given up while this waited for the lock.
        if self.stopped() {
            return;
        }
        // Garbled: this window's own prefs, and the file kept aside only as they are written (below).
        let (base, garbled) = match std::fs::read(&self.path) {
            Ok(b) => match serde_json::from_slice::<T>(&b) {
                Ok(v) => (Some(v), false),
                Err(_) => (Some(lock(&self.own).clone()), true),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Some(lock(&self.own).clone()), false),
            Err(_) => (None, false),
        };
        let Some(mut v) = base else { return };
        let todo: Vec<Change<T>> = lock(&self.changes)[..n].to_vec();
        for f in &todo {
            f(&mut v);
        }
        // Stopped while the changes went onto the file: nothing lands.
        if self.stopped() {
            return;
        }
        // A garbled file is kept aside (replacing an older copy) only now, once, as its
        // replacement is written under the lock, as VibeDNS's store does: never written over, a
        // stop before this leaves it in place, and while it cannot be moved nothing is written.
        if garbled {
            if std::fs::rename(&self.path, broken_path(&self.path)).is_err() {
                return;
            }
            self.aside.store(true, Ordering::SeqCst);
        }
        let ok = serde_json::to_vec_pretty(&v).map(|b| write_atomic(&self.path, &b).is_ok()).unwrap_or(false);
        if ok {
            // Both at once: `view` never sees the changes gone and the base without them.
            let mut changes = lock(&self.changes);
            *lock(&self.own) = v;
            changes.drain(..n);
            drop(changes);
            // Kept aside and replaced: now it is true to say so (unless it is the one told at start).
            if self.aside.swap(false, Ordering::SeqCst) && !self.noted.load(Ordering::SeqCst) {
                self.garbled_new.store(true, Ordering::SeqCst);
            }
            self.noted.store(false, Ordering::SeqCst);
        }
    }
}
