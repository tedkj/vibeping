//! The window's brain. It lives on the UI thread: it applies lists, starts and stops runs, and
//! on a 250 ms timer (only while something runs or is under way) takes the board's news into
//! the log and redraws the tiles that changed. The .slint files lay out what it hands them;
//! every number, word and colour choice is made here.

use crate::check::{Dot, Fetched, Local, Release, Rows};
use crate::board::{Board, Engine, INTERVALS_MS, Network, NoteKind, PAYLOAD, Waker, lock};
use crate::clock::{self, Clock, FakeClock, ToLocal};
use crate::export::CsvFormat;
use crate::hosts::{self, Family, Parsed, Resolve, Target, Unresolved};
use crate::lists::{Lists, MAX_LISTS, SavedList, list_name};
use crate::log::{self, Event, HostRef, Log};
use crate::portable::Mode;
use crate::prefs::{Change, Reread, Store, write_atomic};
use crate::stats::{Sample, State as HostState};
use crate::{AppWindow, CheckDot, CheckRow, DetailInfo, DialogKind, EventRow, Prefs, StatItem, SummaryInfo, Theme, TileRow, ToastItem, ToastKind};
use slint::platform::Key;
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, SharedString, Timer, TimerMode, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the window looks at the board while something runs.
pub const POLL_MS: u64 = 250;
/// Probes in a tile's sparkline: 60 bars of 2 px with a 1 px gap (180 px).
pub const BARS: usize = 60;
/// Name lookups at once.
const RESOLVERS: usize = 8;
/// A list file bigger than this is not a list.
const MAX_FILE: u64 = 1024 * 1024;
/// A host's own events shown in the detail panel.
const DETAIL_EVENTS: usize = 300;
/// After a change, when the window looks whether a writer thread met a garbled file.
const PREFS_TELL_MS: u64 = 500;
/// How often a state file that could not be read at start is read again.
const RETRY_MS: u64 = 2000;
/// At exit, how long the window waits for the writer threads, and then for the last write.
const FINISH_MS: u64 = 2000;

/// Where to save the log: the system's dialog, from a suggested file name.
pub type SaveAs = Box<dyn Fn(&str) -> Option<PathBuf>>;

/// What the controller needs from the outside world; the tests hand it fakes.
pub struct Services {
    /// Installed, or portable (settings and lists beside the exe, or in memory on a stick that
    /// cannot be written).
    pub mode: Mode,
    pub net: Arc<dyn Network>,
    pub resolve: Arc<dyn Resolve>,
    pub clock: Arc<dyn Clock>,
    /// Tests: no threads anywhere. Names resolve inline, files are read and written inline, and
    /// the engine runs only when `step` says, on this clock.
    pub manual: Option<Arc<FakeClock>>,
    pub to_local: ToLocal,
    pub copy: Box<dyn Fn(&str) -> bool>,
    pub save_as: SaveAs,
    pub reveal: Box<dyn Fn(&Path)>,
    /// The CSV's separators: the user's locale (asked at each export).
    pub csv_format: Box<dyn Fn() -> CsvFormat>,
    /// A web page in the browser (About's link).
    pub open_url: Box<dyn Fn(&str)>,
    /// The install check's offline half, on its worker: this copy's files, their signatures and
    /// hashes (`trust::inspect_from`; true: installed, so the uninstaller too).
    pub inspect: Fetcher<bool, Local>,
    /// The install check's online half, on its worker: the release list at a path on the site,
    /// waited for at most `release.wait`. Only `main` hands in the real one (the exe's
    /// `net::fetch_release_list`, in no test build); the tests hand in fakes.
    pub fetch: Fetcher<str, Fetched>,
    /// What the check holds the list to: the app, its version, the list's key, the code signer.
    pub release: Release,
}

/// A blocking call the check's worker makes.
pub type Fetcher<A, R> = Arc<dyn Fn(&A) -> R + Send + Sync>;

impl Services {
    /// The real services, in this mode (`portable::detect`, decided in `main`). `fetch` is the
    /// release-list fetcher: `main` hands in the exe's `net::fetch_release_list`, and is the only
    /// place that names it.
    pub fn system(mode: Mode, fetch: Fetcher<str, Fetched>) -> Services {
        // The exe's identity as this process started from it, taken now, before an install
        // could replace it, and handed to every check.
        let started = crate::trust::exe_identity();
        Services {
            mode,
            net: Arc::new(crate::icmp::Icmp),
            resolve: Arc::new(hosts::System),
            clock: Arc::new(clock::System::new()),
            manual: None,
            to_local: clock::local,
            copy: Box::new(|t| crate::host::copy_text(t).is_ok()),
            save_as: Box::new(crate::host::save_dialog),
            reveal: Box::new(|p| {
                let _ = crate::host::reveal(p, true);
            }),
            csv_format: Box::new(crate::host::csv_format),
            // The shell can take a moment: never on the window's thread.
            open_url: Box::new(|u| {
                let u = u.to_string();
                std::thread::spawn(move || {
                    let _ = crate::host::open_url(&u);
                });
            }),
            inspect: Arc::new(move |installed: &bool| crate::trust::inspect_from(started, &crate::trust::own_exe(), *installed)),
            fetch,
            release: Release::this(),
        }
    }
}

/// How often the window looks whether a running check has its answer.
const CHECK_POLL_MS: u64 = 50;

/// What the window says of a garbled `file` it read at start or once it could be read: a store
/// that writes keeps the file aside at its first write; a memory-only one (a read-only portable
/// copy) writes nothing, so the file stays as it is.
fn garbled_text(file: &str, lost: &str, memory_only: bool) -> String {
    if memory_only { format!("{file} could not be read: {lost}, and the file is left as it is.") } else { format!("{file} could not be read: {lost}, and the old file will be kept as {file}.broken.") }
}

/// What Windows records of any program it runs, and what its Save dialog keeps of an export:
/// said where portable mode is (the chip's tip).
const PORTABLE_TRACE: &str = "Nothing goes to this PC's profile or registry, but Windows still records that a program ran (Prefetch, recent-programs lists), and the Save dialog of Export log remembers the folder and file it saved to (recent folders and items).";

/// `fetch` on a thread of its own, waited for at most `deadline` (FETCH_DEADLINE):
/// past it the answer is `TimedOut`, whatever the site or a proxy is doing, and the thread is
/// left to end by itself (the real fetcher's read loop stops at the same deadline, and WinHTTP's
/// own timeouts bound each step); its late answer goes nowhere.
fn fetch_within(fetch: Fetcher<str, Fetched>, path: String, deadline: Duration) -> Fetched {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(fetch(&path));
    });
    match rx.recv_timeout(deadline) {
        Ok(f) => f,
        Err(RecvTimeoutError::Timeout) => Fetched::TimedOut,
        Err(RecvTimeoutError::Disconnected) => Fetched::Failed("the fetch stopped before it answered".into()),
    }
}

/// A thread that saves one file's changes, in order: the window hands each change to the store
/// (memory) and a nudge to this thread, which writes: the store puts every unwritten change onto
/// the file as read right before the write (another instance's changes included), onto this
/// window's own when the file is garbled or missing, and writes nothing while the file cannot
/// be read. Never on the window's thread.
fn writer<T>(store: Store<T>, pending: Arc<AtomicUsize>) -> Sender<()>
where
    T: serde::Serialize + serde::de::DeserializeOwned + Default + Clone + PartialEq + Send + 'static,
{
    let (tx, rx) = channel::<()>();
    std::thread::spawn(move || {
        loop {
            // Changes left waiting by the command line's lock are tried again once a second by
            // themselves (no other change needed); otherwise the thread sleeps until a nudge.
            let nudged = if store.waiting_for_lock() {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(()) => true,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else if rx.recv().is_ok() {
                true
            } else {
                break;
            };
            store.flush();
            if nudged {
                pending.fetch_sub(1, Ordering::SeqCst);
            }
            if store.stopped() {
                break;
            }
        }
        // Stopped: the nudges still queued are let go, so a wait on `pending` never hangs on them.
        while rx.try_recv().is_ok() {
            pending.fetch_sub(1, Ordering::SeqCst);
        }
    });
    tx
}

/// A change as the store keeps it: the file's value is sanitized first (a hand-edited file
/// keeps only what the window could have written), then changed.
fn sanitizing<T: Default + 'static>(f: Change<T>, sanitize: fn(T) -> T) -> Change<T> {
    Arc::new(move |p: &mut T| {
        *p = sanitize(std::mem::take(p));
        f(p);
    })
}

/// A lookup's answer, for the window to apply: the board and host it was for and which lookup
/// of that host it was (a newer Re-resolve makes an older answer moot).
struct Answer {
    board: u32,
    host: usize,
    want: u64,
    rerun: bool,
    result: Result<Target, Unresolved>,
}

type Slot<T> = Arc<Mutex<Option<T>>>;

/// A save whose landing in lists.json is still to be checked: the list's name and its toast.
type SaveCheck = (String, i32);

/// prefs.json and lists.json in `App::blind`.
const PREFS: usize = 0;
const LISTS: usize = 1;

/// A state file read blind: still to be read, a read under way, the toast that told it.
#[derive(Default)]
struct Blind {
    on: bool,
    read: Option<Slot<Reread>>,
    toast: Option<i32>,
}

/// An export under way: where its answer lands, the last log line it holds, and whether the
/// window closes after it.
struct Export {
    slot: Slot<Result<PathBuf, String>>,
    last: Option<u64>,
    lines: usize,
    then_close: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Shown {
    host: usize,
    version: u64,
    selected: bool,
    running: bool,
}

#[derive(Default)]
struct State {
    prefs: Prefs,
    lists: Lists,
    /// The board's list as applied; an empty name is a list not saved (or no longer).
    current: SavedList,
    board_id: u32,
    board: Option<Arc<Mutex<Board>>>,
    engine: Option<Engine>,
    /// Per host: the lookup whose answer counts.
    want: Vec<u64>,
    want_seq: u64,
    /// The selected host (its index on the board).
    selected: Option<usize>,
    /// The tiles' order (host indices) and what each position shows.
    order: Vec<usize>,
    shown: Vec<Option<Shown>>,
    cols: usize,
    detail_key: Option<(usize, u64, (i64, i64))>,
    detail_log: Option<(usize, u64, usize)>,
    /// The last log line exported (its id).
    exported: Option<u64>,
    export: Option<Export>,
    /// Tests: an export's write held back (as on a slow share) until `release_exports`.
    held_write: Option<Box<dyn FnOnce()>>,
    opening: Option<(PathBuf, Slot<Result<String, String>>)>,
    /// lists.json read again (`sync_lists`): done when the slot fills; with the name and toast of a
    /// save whose landing it checks.
    lists_sync: Option<(Slot<()>, Option<SaveCheck>)>,
    edit: Parsed,
    edit_family: Family,
    /// What the paste box and the name field held when their dialog opened: Escape puts it back.
    edit_opened: String,
    save_opened: String,
    /// The run's local failure was told (once per run).
    local_told: bool,
    /// The user chose to close: no more questions.
    closing: bool,
    scroll_seq: i32,
    toast_seq: i32,
    toast_paths: HashMap<i32, PathBuf>,
    /// Each toast's timer generation (only the newest timer counts) and its full time in ms.
    toast_time: HashMap<i32, (u64, u64)>,
    /// The install check: its number (an answer for another one does nothing), and while it
    /// runs, where its answer comes from.
    check_seq: u64,
    check_rx: Option<Receiver<(u64, Rows)>>,
}

/// The log as the window's list sees it: newest first, each row made when it is shown (only the
/// visible ones are asked for).
pub struct LogModel {
    log: Rc<RefCell<Log>>,
    /// The log's order as shown (`Log::newest_first`), made again when the log changes.
    view: RefCell<Vec<u32>>,
    to_local: ToLocal,
    notify: ModelNotify,
}

impl LogModel {
    fn refresh(&self) {
        *self.view.borrow_mut() = self.log.borrow().newest_first();
    }
}

impl Model for LogModel {
    type Data = EventRow;
    fn row_count(&self) -> usize {
        self.view.borrow().len()
    }
    fn row_data(&self, row: usize) -> Option<EventRow> {
        let log = self.log.borrow();
        let i = *self.view.borrow().get(row)?;
        Some(event_row(log.events.get(i as usize)?, self.to_local, true))
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

pub fn event_row(e: &Event, to_local: ToLocal, with_host: bool) -> EventRow {
    let (text, dur, _, tone) = e.text();
    EventRow {
        time: s(to_local(e.wall_ms).time()),
        host: s(if with_host { e.title.as_str() } else { "" }),
        text: s(text),
        duration: s(dur.map(clock::duration).unwrap_or_default()),
        tone,
    }
}

pub struct App {
    ui: Weak<AppWindow>,
    svc: Services,
    prefs_store: Store<Prefs>,
    lists_store: Store<Lists>,
    prefs_tx: Sender<()>,
    lists_tx: Sender<()>,
    /// Nudges sent to the writer threads and not yet done.
    pending: Arc<AtomicUsize>,
    /// Files that could not be read at start: read again every `RETRY_MS` until they
    /// can be, each read on its own thread (its answer lands in the slot).
    blind: RefCell<[Blind; 2]>,
    retry: Timer,
    /// Tests: hold exports' writes (`hold_exports`).
    hold_exports: Cell<bool>,
    st: RefCell<State>,
    log: Rc<RefCell<Log>>,
    log_model: Rc<LogModel>,
    tiles: Rc<VecModel<TileRow>>,
    stats: Rc<VecModel<StatItem>>,
    detail_events: Rc<VecModel<EventRow>>,
    list_names: Rc<VecModel<SharedString>>,
    toasts: Rc<VecModel<ToastItem>>,
    /// Lookups under way on the resolver threads, and where their answers land.
    lookups: Arc<AtomicUsize>,
    answers: Arc<Mutex<Vec<Answer>>>,
    timer: Timer,
    /// The detail chart's plot size in pixels (reported by the window).
    chart: Cell<(f32, f32)>,
    check_rows: Rc<VecModel<CheckRow>>,
    check_timer: Timer,
    me: RefCell<std::rc::Weak<App>>,
}

fn s(t: impl AsRef<str>) -> SharedString {
    t.as_ref().into()
}

fn key_is(text: &str, k: Key) -> bool {
    let c: char = k.into();
    text.chars().eq(std::iter::once(c))
}

impl App {
    /// Wire the controller to a window made by `crate::window`. `lists` is lists.json's store.
    pub fn attach(ui: &AppWindow, prefs_store: Store<Prefs>, lists_store: Store<Lists>, svc: Services) -> Rc<App> {
        let prefs = prefs_store.load().sanitized();
        let lists = lists_store.load().sanitized();
        let pending = Arc::new(AtomicUsize::new(0));
        let prefs_tx = writer(prefs_store.clone(), pending.clone());
        let lists_tx = writer(lists_store.clone(), pending.clone());
        let log = Rc::new(RefCell::new(Log::default()));
        let log_model = Rc::new(LogModel { log: log.clone(), view: RefCell::new(Vec::new()), to_local: svc.to_local, notify: ModelNotify::default() });
        let app = Rc::new(App {
            ui: ui.as_weak(),
            svc,
            prefs_store,
            lists_store,
            prefs_tx,
            lists_tx,
            pending,
            blind: Default::default(),
            retry: Timer::default(),
            hold_exports: Cell::new(false),
            st: RefCell::new(State { prefs, lists, cols: 1, ..State::default() }),
            log,
            log_model,
            tiles: Rc::new(VecModel::default()),
            stats: Rc::new(VecModel::default()),
            detail_events: Rc::new(VecModel::default()),
            list_names: Rc::new(VecModel::default()),
            toasts: Rc::new(VecModel::default()),
            lookups: Arc::new(AtomicUsize::new(0)),
            answers: Arc::new(Mutex::new(Vec::new())),
            timer: Timer::default(),
            chart: Cell::new((0.0, 0.0)),
            check_rows: Rc::new(VecModel::default()),
            check_timer: Timer::default(),
            me: RefCell::new(std::rc::Weak::new()),
        });
        *app.me.borrow_mut() = Rc::downgrade(&app);
        ui.set_tiles(ModelRc::from(app.tiles.clone()));
        ui.set_events(ModelRc::from(app.log_model.clone()));
        ui.set_stats(ModelRc::from(app.stats.clone()));
        ui.set_detail_events(ModelRc::from(app.detail_events.clone()));
        ui.set_lists(ModelRc::from(app.list_names.clone()));
        ui.set_toasts(ModelRc::from(app.toasts.clone()));
        ui.set_check_rows(ModelRc::from(app.check_rows.clone()));
        app.show_rows(&Rows::idle());
        // About's version line.
        let bits = if cfg!(target_pointer_width = "64") { "64-bit" } else { "32-bit" };
        let how = if app.svc.mode.portable() { "portable" } else { "installed for you" };
        ui.set_about_line(s(format!("version {} · {bits} · {how}", crate::VERSION)));
        // The Portable chip and its tip: where the settings are, and what Windows still records.
        ui.set_portable(app.svc.mode.portable());
        let data = app.svc.mode.dir().map(|d| d.join(crate::portable::DATA).to_string_lossy().into_owned()).unwrap_or_default();
        ui.set_portable_tip(s(match &app.svc.mode {
            Mode::Portable { .. } => format!("Settings and saved lists are kept in {data}. {PORTABLE_TRACE}"),
            // A link is no folder that cannot be written: VibePing writes nothing through it.
            Mode::ReadOnly { link: Some(link), .. } => format!("{} is a link, so VibePing writes nothing there: changes are kept until VibePing closes. {PORTABLE_TRACE}", link.display()),
            Mode::ReadOnly { link: None, .. } => format!("{data} cannot be written: settings and saved lists are kept until VibePing closes. {PORTABLE_TRACE}"),
            Mode::Installed => String::new(),
        }));
        app.wire(ui);
        let last = app.st.borrow().lists.last.clone();
        if let Some(l) = last.filter(|l| hosts::parse(&l.text).ok()) {
            app.apply(l, false, false);
        }
        app.rebuild();
        if app.prefs_store.broken() {
            app.toast(&garbled_text("prefs.json", "the settings are back to their defaults", app.prefs_store.is_memory_only()), ToastKind::Error, None);
        }
        if app.lists_store.broken() {
            app.toast(&garbled_text("lists.json", "no saved lists are shown", app.lists_store.is_memory_only()), ToastKind::Error, None);
        }
        if matches!(app.svc.mode, Mode::ReadOnly { .. }) {
            app.toast("Portable, read-only: settings and saved lists will not be kept.", ToastKind::Info, None);
        }
        // There but unreadable (another program holds it): start blind, say so, read it again.
        if app.prefs_store.unread() {
            let t = app.toast_id("prefs.json could not be read: the settings will apply once it can be, and nothing is saved over it until then.", ToastKind::Error, None);
            app.blind.borrow_mut()[PREFS] = Blind { on: true, read: None, toast: Some(t) };
        }
        if app.lists_store.unread() {
            let t = app.toast_id("lists.json could not be read: the saved lists will appear once it can be, and nothing is saved over it until then.", ToastKind::Error, None);
            app.blind.borrow_mut()[LISTS] = Blind { on: true, read: None, toast: Some(t) };
        }
        if app.blind.borrow().iter().any(|b| b.on) {
            let w = Rc::downgrade(&app);
            app.retry.start(TimerMode::Repeated, Duration::from_millis(RETRY_MS), move || {
                if let Some(a) = w.upgrade() {
                    a.read_again();
                }
            });
        }
        app
    }

    fn wire(self: &Rc<Self>, ui: &AppWindow) {
        macro_rules! on {
            ($setter:ident, |$a:ident $(, $arg:ident)*| $body:expr) => {{
                let w = Rc::downgrade(self);
                ui.$setter(move |$($arg),*| {
                    let Some($a) = w.upgrade() else { return Default::default() };
                    $body
                });
            }};
        }
        on!(on_toggle_theme, |a| a.toggle_theme());
        on!(on_copy_text, |a, t| (a.svc.copy)(&t));
        on!(on_toast_dismissed, |a, id| a.drop_toast(id));
        on!(on_toast_action, |a, id| a.toast_action(id));
        on!(on_dialogs_closed, |a| a.dialogs_closed());
        on!(on_list_picked, |a, i| a.list_picked(i));
        on!(on_save_as, |a| a.open_save_as());
        on!(on_delete_list, |a| a.ask_delete());
        on!(on_edit_list, |a| a.open_edit());
        on!(on_start_clicked, |a| a.start_clicked());
        on!(on_interval_picked, |a, i| a.interval_picked(i));
        on!(on_mark_clicked, |a| a.mark_clicked());
        on!(on_reresolve, |a| a.reresolve());
        on!(on_export_log, |a| a.export(false));
        on!(on_sort_picked, |a, i| a.sort_picked(i));
        on!(on_tile_clicked, |a, i| a.tile_clicked(i));
        on!(on_tile_opened, |a, i| a.tile_opened(i));
        on!(on_columns, |a, n| a.st.borrow_mut().cols = n.max(1) as usize);
        on!(on_key, |a, t, c, sh| a.key(&t, c, sh));
        on!(on_chart_resized, |a, w, h| a.chart_resized(w, h));
        on!(on_edit_edited, |a, t| a.edit_edited(&t));
        on!(on_edit_family_picked, |a, i| a.edit_family_picked(i));
        on!(on_edit_apply, |a| a.edit_apply());
        on!(on_save_edited, |a, t| a.save_edited(&t));
        on!(on_save_confirm, |a| a.save_confirm());
        on!(on_edit_escaped, |a| a.edit_escaped());
        on!(on_save_escaped, |a| a.save_escaped());
        on!(on_ask_yes_clicked, |a| a.ask_yes());
        on!(on_ask_other_clicked, |a| a.ask_other());
        on!(on_dialog_cancel, |a| a.close_dialog());
        let w = Rc::downgrade(self);
        ui.window().on_close_requested(move || match w.upgrade() {
            Some(a) => a.close_requested(),
            None => CloseRequestResponse::HideWindow,
        });
        on!(on_check_install, |a| a.check_install());
        on!(on_open_site, |a| (a.svc.open_url)(crate::check::SITE));
    }

    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    // ---------- About's install check ----------

    /// "Check this install": one at a time, on a worker (it reads the files and may go online);
    /// the window looks for the answer every CHECK_POLL_MS meanwhile and goes on. Closing About
    /// leaves it running: the answer lands in the rows, which About shows when it opens again.
    fn check_install(&self) {
        let Some(ui) = self.ui() else { return };
        let seq = {
            let mut st = self.st.borrow_mut();
            if st.check_rx.is_some() {
                return;
            }
            st.check_seq += 1;
            st.check_seq
        };
        let (tx, rx) = channel();
        self.st.borrow_mut().check_rx = Some(rx);
        ui.set_checking(true);
        let (inspect, fetch, release) = (self.svc.inspect.clone(), self.svc.fetch.clone(), self.svc.release.clone());
        // Installed: the uninstaller and the command line are checked too. A portable copy has
        // no uninstaller: its exe, and the command line when it is beside it.
        let installed = !self.svc.mode.portable();
        std::thread::spawn(move || {
            let local = inspect(&installed);
            // The exe updated or replaced under this one while it ran: nothing to compare.
            let rows = if local.replaced {
                crate::check::replaced_rows(&release, &local)
            } else {
                let fetched = fetch_within(fetch, crate::check::list_path(release.app), release.wait);
                crate::check::rows(&release, &local, fetched)
            };
            let _ = tx.send((seq, rows));
        });
        let w = self.me.borrow().clone();
        self.check_timer.start(TimerMode::Repeated, Duration::from_millis(CHECK_POLL_MS), move || {
            if let Some(a) = w.upgrade() {
                a.poll_check();
            }
        });
    }

    /// The check's answer, once it is there: the rows, and the button back.
    fn poll_check(&self) {
        let got = {
            let st = self.st.borrow();
            let Some(rx) = st.check_rx.as_ref() else { return };
            match rx.try_recv() {
                Ok((seq, rows)) => Some((seq == st.check_seq).then_some(rows)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Some(Rows::stopped())),
            }
        };
        let Some(rows) = got else { return };
        self.check_timer.stop();
        self.st.borrow_mut().check_rx = None;
        if let Some(rows) = rows {
            self.show_rows(&rows);
        }
        if let Some(ui) = self.ui() {
            ui.set_checking(false);
            ui.set_checked(true);
        }
    }

    fn show_rows(&self, rows: &Rows) {
        let dot = |d: Dot| match d {
            Dot::Idle => CheckDot::Idle,
            Dot::Ok => CheckDot::Ok,
            Dot::Warn => CheckDot::Warn,
            Dot::Danger => CheckDot::Danger,
        };
        let all: Vec<CheckRow> = rows.all().iter().map(|(name, r)| CheckRow { name: s(name), text: s(&r.text), dot: dot(r.dot) }).collect();
        self.check_rows.set_vec(all);
    }

    fn now(&self) -> (u64, i64) {
        (self.svc.clock.now_ms(), self.svc.clock.wall_ms())
    }

    // ---------- prefs and lists ----------

    /// One change to the prefs: at once in memory, and by the prefs thread onto the newest saved
    /// ones (another instance's changes stay). A file found garbled on the way is told shortly
    /// after.
    pub fn save_prefs(&self, change: impl Fn(&mut Prefs) + Send + Sync + 'static) {
        let f: Change<Prefs> = Arc::new(change);
        f(&mut self.st.borrow_mut().prefs);
        self.prefs_store.push(sanitizing(f, Prefs::sanitized));
        self.nudge(&self.prefs_tx);
    }

    /// The same for lists.json: the saved lists and the last applied one.
    fn save_lists(&self, change: impl Fn(&mut Lists) + Send + Sync + 'static) {
        let f: Change<Lists> = Arc::new(change);
        f(&mut self.st.borrow_mut().lists);
        self.lists_store.push(sanitizing(f, Lists::sanitized));
        self.nudge(&self.lists_tx);
    }

    /// A writer thread: write the store's changes now.
    fn nudge(&self, tx: &Sender<()>) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if tx.send(()).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
        self.tell_garbled_later();
    }

    /// The retry timer: each file still unread is read again, off the window's thread (inline
    /// in the tests). Once it can be read, the window takes what it holds with its own unwritten
    /// changes on top (`Store::view`): the saved lists appear, the theme and sort apply.
    fn read_again(&self) {
        for which in [PREFS, LISTS] {
            if let Some(r) = self.read_one(which) {
                self.was_read(which, r);
            }
        }
        if !self.blind.borrow().iter().any(|b| b.on) {
            self.retry.stop();
        }
    }

    /// One file's read: the answer of the read under way, else a new read started.
    fn read_one(&self, which: usize) -> Option<Reread> {
        let mut blind = self.blind.borrow_mut();
        let b = &mut blind[which];
        if !b.on {
            return None;
        }
        if let Some(slot) = &b.read {
            let r = lock(slot).take()?;
            b.read = None;
            if r != Reread::Unreadable {
                return Some(r);
            }
        }
        let read: Box<dyn FnOnce() -> Reread + Send> = if which == PREFS {
            let s = self.prefs_store.clone();
            Box::new(move || s.reread())
        } else {
            let s = self.lists_store.clone();
            Box::new(move || s.reread())
        };
        if self.svc.manual.is_some() {
            return Some(read()).filter(|r| *r != Reread::Unreadable);
        }
        let slot: Slot<Reread> = Arc::new(Mutex::new(None));
        let out = slot.clone();
        std::thread::spawn(move || *lock(&out) = Some(read()));
        b.read = Some(slot);
        None
    }

    /// A file that could not be read at start was read: the window takes it in.
    fn was_read(&self, which: usize, r: Reread) {
        let toast = {
            let mut blind = self.blind.borrow_mut();
            blind[which].on = false;
            blind[which].toast.take()
        };
        if let Some(t) = toast {
            self.drop_toast(t);
        }
        let garbled = r == Reread::Garbled;
        // The changes that waited for the file go into it now, not at the next change.
        if !garbled {
            self.nudge(if which == PREFS { &self.prefs_tx } else { &self.lists_tx });
        }
        if which == PREFS {
            if garbled {
                self.toast(&garbled_text("prefs.json", "the settings are back to their defaults", self.prefs_store.is_memory_only()), ToastKind::Error, None);
            }
            let p = self.prefs_store.view().sanitized();
            if let Some(ui) = self.ui() {
                ui.global::<Theme>().set_dark(p.dark());
            }
            self.st.borrow_mut().prefs = p;
        } else {
            if garbled {
                self.toast(&garbled_text("lists.json", "no saved lists are shown", self.lists_store.is_memory_only()), ToastKind::Error, None);
            }
            let ls = self.lists_store.view().sanitized();
            let last = ls.last.clone();
            let (empty, dropped) = {
                let mut st = self.st.borrow_mut();
                // A list saved blind that the file had no room for: said, and the
                // board's list is an unsaved one again.
                let n = st.current.name.clone();
                let dropped = (st.board.is_some() && !n.is_empty() && ls.find(&n).is_none()).then_some(n);
                if dropped.is_some() {
                    st.current.name = String::new();
                }
                st.lists = ls;
                (st.board.is_none(), dropped)
            };
            if let Some(n) = dropped {
                self.toast(&format!("“{n}” could not be saved: {MAX_LISTS} saved lists. Delete one and save it again."), ToastKind::Error, None);
            }
            // The list it would have restored at start, unless the window has one by now.
            if empty && let Some(l) = last.filter(|l| hosts::parse(&l.text).ok()) {
                self.apply(l, false, false);
            }
        }
        self.rebuild();
        // An open Save as learns what its name would replace.
        if let Some(ui) = self.ui().filter(|u| u.get_dialog() == DialogKind::SaveAs) {
            self.save_edited(&ui.get_save_name());
        }
    }

    fn tell_garbled_later(&self) {
        let w = self.me.borrow().clone();
        Timer::single_shot(Duration::from_millis(PREFS_TELL_MS), move || {
            if let Some(a) = w.upgrade() {
                a.tell_garbled();
            }
        });
    }

    /// A file turned garbled while the window was open: said once, after it was kept aside and
    /// this window's own written in its place.
    fn tell_garbled(&self) {
        if self.prefs_store.take_garbled() {
            self.toast("prefs.json was damaged: it is kept as prefs.json.broken, and this window's settings are saved in its place.", ToastKind::Error, None);
        }
        if self.lists_store.take_garbled() {
            self.toast("lists.json was damaged: it is kept as lists.json.broken, and this window's lists are saved in its place.", ToastKind::Error, None);
        }
    }

    /// At exit (and in tests): let the writer threads write the last changes (at most
    /// `FINISH_MS`), then write what is still unwritten onto each file as it is now, on a thread
    /// of its own, waited for at most `FINISH_MS` too: a file on a share that stopped answering
    /// never holds the window's thread for good. A writer still busy then is not waited
    /// for: at exit the process ends it, and the changes it had not written are lost, unsaid
    /// (nothing can be said after the window is gone). The file is whole either way (old or
    /// new); a temp file it left goes at the next start (`prefs::Store::load`).
    pub fn finish_prefs(&self) {
        let start = Instant::now();
        let limit = Duration::from_millis(FINISH_MS);
        while self.pending.load(Ordering::SeqCst) > 0 && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(2));
        }
        if self.pending.load(Ordering::SeqCst) > 0 {
            return;
        }
        let (prefs, lists) = (self.prefs_store.clone(), self.lists_store.clone());
        let (tx, rx) = channel::<()>();
        std::thread::spawn(move || {
            prefs.flush();
            lists.flush();
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(limit);
    }

    /// The real exit (`main`, once, right after `finish`): both stores stopped, so nothing is
    /// written after it, the writers' once-a-second retry included, whatever the last save's own
    /// lock wait did. `finish_prefs` alone (the tests call it more than once) never stops.
    pub fn stop_prefs(&self) {
        self.prefs_store.stop();
        self.lists_store.stop();
    }

    /// At exit: the run stops (its thread ends on its own), the files are written.
    pub fn finish(&self) {
        if let Some(e) = self.st.borrow_mut().engine.take() {
            e.stop();
        }
        self.finish_prefs();
    }

    fn toggle_theme(&self) {
        let Some(ui) = self.ui() else { return };
        let theme = ui.global::<Theme>();
        let dark = !theme.get_dark();
        theme.set_dark(dark);
        self.save_prefs(move |p| p.theme = Some(if dark { "dark" } else { "light" }.into()));
    }

    // ---------- the list ----------

    /// Put a list on the board: its hosts parsed, its names looked up. A running board goes on
    /// with the new list (a new run); `start` starts it either way. `remember`: it becomes the
    /// list restored at the next start.
    fn apply(&self, l: SavedList, start: bool, remember: bool) {
        let parsed = hosts::parse(&l.text);
        if !parsed.ok() {
            self.toast(&format!("That list cannot be used: {}", parsed.note()), ToastKind::Error, None);
            return;
        }
        let was_running = self.running();
        self.stop_run();
        self.take_notes();
        {
            let mut st = self.st.borrow_mut();
            st.board_id += 1;
            let n = parsed.entries.len();
            st.board = Some(Arc::new(Mutex::new(Board::new(parsed.entries, l.family(), l.interval_ms))));
            st.want = vec![0; n];
            st.selected = None;
            st.order.clear();
            st.shown.clear();
            st.detail_key = None;
            st.detail_log = None;
            st.current = l.clone();
        }
        if remember {
            self.save_lists(move |ls| ls.last = Some(l.clone()));
        }
        self.resolve_names(false);
        if start || was_running {
            self.start_run();
        }
        self.run_timer();
        self.rebuild();
    }

    fn list_picked(&self, i: i32) {
        let Some(l) = self.st.borrow().lists.lists.get(i as usize).cloned() else { return };
        // The Select reports a pick of the list already shown too.
        if self.st.borrow().current == l {
            return;
        }
        self.apply(l, false, true);
    }

    /// Look the names up: every host written as a name (Re-resolve: again, and changes are
    /// logged). Threads in a small pool; the answers land in `answers` for the poll.
    fn resolve_names(&self, rerun: bool) {
        let (board_id, family, jobs) = {
            let mut st = self.st.borrow_mut();
            let Some(board) = st.board.clone() else { return };
            let mut b = lock(&board);
            let family = b.family;
            let mut jobs = Vec::new();
            for (i, h) in b.hosts.iter_mut().enumerate() {
                if h.entry.literal.is_some() {
                    continue;
                }
                st.want_seq += 1;
                st.want[i] = st.want_seq;
                h.resolving = true;
                h.version += 1;
                jobs.push((i, h.entry.clone(), st.want_seq));
            }
            (st.board_id, family, jobs)
        };
        if jobs.is_empty() {
            return;
        }
        if self.svc.manual.is_some() {
            for (i, e, want) in jobs {
                let result = hosts::resolve(&*self.svc.resolve, &e, family);
                self.answer(Answer { board: board_id, host: i, want, rerun, result });
            }
            return;
        }
        let queue = Arc::new(Mutex::new(jobs.into_iter().collect::<VecDeque<_>>()));
        let n = lock(&queue).len().min(RESOLVERS);
        for _ in 0..n {
            let (q, r, out, count) = (queue.clone(), self.svc.resolve.clone(), self.answers.clone(), self.lookups.clone());
            count.fetch_add(1, Ordering::SeqCst);
            let spawned = std::thread::Builder::new().name("lookup".into()).stack_size(256 * 1024).spawn(move || {
                loop {
                    let job = lock(&q).pop_front();
                    let Some((i, e, want)) = job else { break };
                    let result = hosts::resolve(&*r, &e, family);
                    lock(&out).push(Answer { board: board_id, host: i, want, rerun, result });
                }
                count.fetch_sub(1, Ordering::SeqCst);
            });
            if spawned.is_err() {
                self.lookups.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.run_timer();
    }

    /// A lookup answered: applied when it is for this board and the newest asked for its host.
    fn answer(&self, a: Answer) {
        let board = {
            let st = self.st.borrow();
            if !answer_counts(st.board_id, &st.want, a.board, a.host, a.want) {
                return;
            }
            st.board.clone()
        };
        if let Some(b) = board {
            let (now, wall) = self.now();
            lock(&b).resolved(a.host, a.result, a.rerun, now, wall);
        }
    }

    fn reresolve(&self) {
        self.resolve_names(true);
        self.take_notes();
        self.rebuild();
    }

    // ---------- runs ----------

    pub fn running(&self) -> bool {
        self.st.borrow().board.as_ref().is_some_and(|b| lock(b).running)
    }

    fn start_clicked(&self) {
        if self.running() {
            self.stop_run();
        } else {
            self.start_run();
        }
        self.take_notes();
        self.rebuild();
    }

    /// A new run of the board: every host's numbers start over, the log goes on.
    fn start_run(&self) {
        let Some(board) = self.st.borrow().board.clone() else { return };
        let (now, wall) = self.now();
        lock(&board).start(now, wall);
        let engine = match &self.svc.manual {
            Some(clock) => match self.svc.net.prober(Arc::new(Waker::new())) {
                Ok(p) => Engine::manual(board.clone(), p, clock.clone()),
                Err(e) => {
                    lock(&board).stop(now, wall);
                    self.toast(&e, ToastKind::Error, None);
                    return;
                }
            },
            None => Engine::spawn(board.clone(), self.svc.net.clone(), self.svc.clock.clone()),
        };
        let mut st = self.st.borrow_mut();
        st.engine = Some(engine);
        st.local_told = false;
        drop(st);
        self.run_timer();
    }

    /// Stop probing; what was measured stays on the board. Requests still out end uncounted
    /// (the engine's thread waits for them on its own).
    fn stop_run(&self) {
        let (board, engine) = {
            let mut st = self.st.borrow_mut();
            (st.board.clone(), st.engine.take())
        };
        if let Some(e) = engine {
            e.stop();
        }
        if let Some(b) = board {
            let (now, wall) = self.now();
            lock(&b).stop(now, wall);
        }
    }

    /// Tests: let `ms` of fake time pass (the engine probes as the schedule says), then look.
    pub fn step(&self, ms: u64) {
        let stepped = {
            let mut st = self.st.borrow_mut();
            match st.engine.as_mut() {
                Some(e) => {
                    e.step(ms);
                    true
                }
                None => false,
            }
        };
        if !stepped && let Some(c) = &self.svc.manual {
            c.advance(ms);
        }
        self.poll();
    }

    fn interval_picked(&self, i: i32) {
        let Some(&ms) = INTERVALS_MS.get(i.max(0) as usize) else { return };
        if self.st.borrow().current.interval_ms == ms {
            return;
        }
        let l = {
            let mut st = self.st.borrow_mut();
            st.current.interval_ms = ms;
            st.current.clone()
        };
        self.save_lists(move |ls| ls.last = Some(l.clone()));
        let board = self.st.borrow().board.clone();
        if let Some(b) = board {
            let (now, wall) = self.now();
            lock(&b).set_interval(ms, now, wall);
        }
        if let Some(e) = &self.st.borrow().engine {
            e.wake();
        }
        self.take_notes();
        self.rebuild();
    }

    fn mark_clicked(&self) {
        let Some(board) = self.st.borrow().board.clone() else { return };
        let (now, wall) = self.now();
        {
            let mut b = lock(&board);
            if !b.running {
                return;
            }
            if b.mark.is_none() { b.mark_start(now, wall) } else { b.mark_end(now, wall) }
        }
        self.take_notes();
        self.rebuild();
    }

    fn run_timer(&self) {
        if self.timer.running() {
            return;
        }
        let w = self.me.borrow().clone();
        self.timer.start(TimerMode::Repeated, Duration::from_millis(POLL_MS), move || {
            if let Some(a) = w.upgrade() {
                a.poll();
            }
        });
    }

    /// The timer's work: answers from the lookups, a file read or written, the board's news;
    /// then the window. Stops itself when nothing runs or is under way.
    pub fn poll(&self) {
        let answers = std::mem::take(&mut *lock(&self.answers));
        for a in answers {
            self.answer(a);
        }
        self.poll_file();
        self.poll_lists();
        self.poll_export();
        self.take_notes();
        // A run whose engine could not start (or stopped on its own) is over.
        let ended = {
            let st = self.st.borrow();
            st.engine.is_some() && !st.board.as_ref().is_some_and(|b| lock(b).running)
        };
        if ended {
            self.st.borrow_mut().engine = None;
        }
        self.tell_local_failure();
        self.rebuild();
        let busy = {
            let st = self.st.borrow();
            st.engine.is_some() || st.export.is_some() || st.opening.is_some() || st.lists_sync.is_some()
        } || self.lookups.load(Ordering::SeqCst) > 0
            || !lock(&self.answers).is_empty();
        if !busy {
            self.timer.stop();
        }
    }

    /// The board's news into the log, each line with the host's name and address as they are
    /// now. A run that could not start is told.
    fn take_notes(&self) {
        let (board_id, board) = {
            let st = self.st.borrow();
            (st.board_id, st.board.clone())
        };
        let Some(board) = board else { return };
        let named: Vec<_> = {
            let mut b = lock(&board);
            let notes = b.take_notes();
            notes
                .into_iter()
                .map(|n| {
                    let who = n.host.and_then(|i| b.hosts.get(i).map(|h| (i, h.entry.title(), h.target.map(|t| t.to_string()).unwrap_or_else(|| hosts::clean(&h.entry.host)))));
                    (n, who)
                })
                .collect()
        };
        if named.is_empty() {
            return;
        }
        let fatal: Vec<String> = named.iter().filter_map(|(n, _)| if let NoteKind::Fatal(e) = &n.kind { Some(e.clone()) } else { None }).collect();
        let before = self.log.borrow().events.len();
        let appended_only = {
            let mut log = self.log.borrow_mut();
            let last = log.events.last().map(|e| (e.at_ms, e.id));
            let all_after = named.iter().all(|(n, _)| last.is_none_or(|l| n.at_ms >= l.0));
            let dropped = log.dropped;
            let (notes, who): (Vec<_>, Vec<_>) = named.into_iter().unzip();
            let mut who = who.into_iter();
            log.add(notes, |_| match who.next().flatten() {
                Some((i, title, addr)) => (Some(HostRef { board: board_id, index: i }), title, addr),
                None => (None, String::new(), String::new()),
            });
            all_after && log.dropped == dropped
        };
        let after = self.log.borrow().events.len();
        self.log_model.refresh();
        if appended_only {
            self.log_model.notify.row_added(0, after - before);
        } else {
            self.log_model.notify.reset();
        }
        for e in fatal {
            self.toast(&format!("Could not start probing: {e}"), ToastKind::Error, None);
        }
    }

    /// Probes that cannot leave this computer (the adapter disabled, no route): told once per
    /// run in a toast; the status line says it while it lasts.
    fn tell_local_failure(&self) {
        let reason = {
            let st = self.st.borrow();
            if st.local_told {
                return;
            }
            let Some(b) = &st.board else { return };
            let b = lock(b);
            if b.local_failures == 0 {
                return;
            }
            b.local_reason
        };
        self.st.borrow_mut().local_told = true;
        if let Some((r, v6)) = reason {
            self.toast(&format!("Probes cannot leave this computer: {}. Those hosts count them as lost.", crate::icmp::words(r, v6)), ToastKind::Error, None);
        }
    }

    // ---------- the command line ----------

    /// `VibePing.exe <file>`: read the list (off the window's thread: it may be on a dead share),
    /// put it on the board and start.
    pub fn open_file(&self, path: PathBuf) {
        if self.svc.manual.is_some() {
            let r = read_list_file(&path);
            self.opened(&path, r);
            return;
        }
        let slot: Slot<Result<String, String>> = Arc::new(Mutex::new(None));
        let (out, p) = (slot.clone(), path.clone());
        std::thread::spawn(move || {
            let r = read_list_file(&p);
            *lock(&out) = Some(r);
        });
        self.st.borrow_mut().opening = Some((path, slot));
        self.rebuild();
        self.run_timer();
    }

    fn poll_file(&self) {
        let done = {
            let st = self.st.borrow();
            st.opening.as_ref().and_then(|(p, slot)| lock(slot).take().map(|r| (p.clone(), r)))
        };
        if let Some((p, r)) = done {
            self.st.borrow_mut().opening = None;
            self.opened(&p, r);
        }
    }

    fn opened(&self, path: &Path, r: Result<String, String>) {
        let shown = hosts::clean(&path.display().to_string());
        match r {
            Ok(text) => {
                let parsed = hosts::parse(&text);
                if !parsed.ok() {
                    self.toast(&format!("{shown} is not a list VibePing can use: {}", parsed.note()), ToastKind::Error, None);
                    return;
                }
                // A file's list is an unsaved one: Save as names it.
                // A file holds hosts only: the interval and family are the board's in place.
                let (family, interval_ms) = {
                    let c = &self.st.borrow().current;
                    (c.family.clone(), c.interval_ms)
                };
                self.apply(SavedList { name: String::new(), text, family, interval_ms }, true, true);
                self.toast(&format!("Started the list from {shown}."), ToastKind::Info, None);
            }
            Err(e) => self.toast(&format!("Could not read {shown}: {e}"), ToastKind::Error, None),
        }
    }

    // ---------- the dialogs ----------

    fn open_dialog(&self, kind: DialogKind) {
        if let Some(ui) = self.ui() {
            ui.set_dialog(kind);
        }
    }

    fn close_dialog(&self) {
        self.open_dialog(DialogKind::None);
    }

    fn open_edit(&self) {
        let (text, family) = {
            let st = self.st.borrow();
            (st.current.text.clone(), st.current.family())
        };
        {
            let mut st = self.st.borrow_mut();
            st.edit_family = family;
            st.edit_opened = text.clone();
        }
        if let Some(ui) = self.ui() {
            ui.set_edit_text(s(&text));
            ui.set_edit_family(family.index());
        }
        self.edit_edited(&text);
        self.open_dialog(DialogKind::Edit);
    }

    fn edit_edited(&self, text: &str) {
        let p = hosts::parse(text);
        if let Some(ui) = self.ui() {
            ui.set_edit_note(s(p.note()));
            ui.set_edit_ok(p.ok());
        }
        self.st.borrow_mut().edit = p;
    }

    fn edit_family_picked(&self, i: i32) {
        let f = Family::from_index(i);
        self.st.borrow_mut().edit_family = f;
        if let Some(ui) = self.ui() {
            ui.set_edit_family(f.index());
        }
    }

    fn edit_apply(&self) {
        let Some(ui) = self.ui() else { return };
        let text = ui.get_edit_text().to_string();
        if !hosts::parse(&text).ok() {
            return;
        }
        let l = {
            let st = self.st.borrow();
            SavedList { text, family: st.edit_family.key().into(), ..st.current.clone() }
        };
        self.close_dialog();
        if l.same_content(&self.st.borrow().current) && self.st.borrow().board.is_some() {
            return;
        }
        self.apply(l, false, true);
    }

    /// Escape in the paste box: what was typed since the dialog opened goes, and the key goes no
    /// further; with nothing to put back it goes on (the dialog closes).
    fn edit_escaped(&self) -> bool {
        let Some(ui) = self.ui() else { return false };
        let opened = self.st.borrow().edit_opened.clone();
        if ui.get_edit_text() == opened.as_str() {
            return false;
        }
        ui.set_edit_text(s(&opened));
        self.edit_edited(&opened);
        true
    }

    /// The same for the name in Save as.
    fn save_escaped(&self) -> bool {
        let Some(ui) = self.ui() else { return false };
        let opened = self.st.borrow().save_opened.clone();
        if ui.get_save_name() == opened.as_str() {
            return false;
        }
        ui.set_save_name(s(&opened));
        self.save_edited(&opened);
        true
    }

    fn open_save_as(&self) {
        let name = self.st.borrow().current.name.clone();
        self.st.borrow_mut().save_opened = name.clone();
        if let Some(ui) = self.ui() {
            ui.set_save_name(s(&name));
        }
        self.save_edited(&name);
        self.open_dialog(DialogKind::SaveAs);
        // The lists as the file holds them now: one the command line saved since says so too.
        self.sync_lists(None);
    }

    /// lists.json read again off the window's thread (inline in the tests), once any write of this
    /// window's has landed (at most `FINISH_MS`): the window had read it only at start, and the
    /// command line may have saved or deleted lists since. `saved`: a save to check, its name and
    /// its toast. Not while the file cannot be read (the blind start's own reading goes on).
    fn sync_lists(&self, saved: Option<SaveCheck>) {
        if self.blind.borrow()[LISTS].on {
            return;
        }
        // A check still waiting is kept: a newer read answers it as well.
        let saved = saved.or_else(|| self.st.borrow_mut().lists_sync.take().and_then(|(_, s)| s));
        let (store, pending) = (self.lists_store.clone(), self.pending.clone());
        let work = move || {
            let start = Instant::now();
            while pending.load(Ordering::SeqCst) > 0 && start.elapsed() < Duration::from_millis(FINISH_MS) {
                std::thread::sleep(Duration::from_millis(2));
            }
            store.refresh();
        };
        if self.svc.manual.is_some() {
            work();
            return self.lists_synced(saved);
        }
        let slot: Slot<()> = Arc::new(Mutex::new(None));
        let out = slot.clone();
        std::thread::spawn(move || {
            work();
            *lock(&out) = Some(());
        });
        self.st.borrow_mut().lists_sync = Some((slot, saved));
        self.run_timer();
    }

    fn poll_lists(&self) {
        let done = {
            let st = self.st.borrow();
            st.lists_sync.as_ref().is_some_and(|(slot, _)| lock(slot).is_some())
        };
        // Taken in its own statement: a borrow in the `if let` would last through the call,
        // which borrows the state again.
        let taken = if done { self.st.borrow_mut().lists_sync.take() } else { None };
        if let Some((_, saved)) = taken {
            self.lists_synced(saved);
        }
    }

    /// lists.json was read again: the picker and an open Save as follow it. A save it checks that
    /// is not in the file (another program filled it to 200 lists first) is said, and the board's
    /// list is an unsaved one again, as after a save made while the file could not be read.
    fn lists_synced(&self, saved: Option<SaveCheck>) {
        let ls = self.lists_store.view().sanitized();
        let lost = {
            let mut st = self.st.borrow_mut();
            let lost = saved.filter(|(n, _)| ls.find(n).is_none());
            if lost.as_ref().is_some_and(|(n, _)| st.current.name == *n) {
                st.current.name = String::new();
            }
            st.lists = ls;
            lost
        };
        if let Some((n, id)) = lost {
            self.drop_toast(id);
            self.toast(&format!("“{n}” could not be saved: {MAX_LISTS} saved lists. Delete one and save it again."), ToastKind::Error, None);
        }
        self.rebuild();
        if let Some(ui) = self.ui().filter(|u| u.get_dialog() == DialogKind::SaveAs) {
            self.save_edited(&ui.get_save_name());
        }
    }

    fn save_edited(&self, name: &str) {
        let n = list_name(name);
        let blind = self.blind.borrow()[LISTS].on;
        let (note, ok) = {
            let st = self.st.borrow();
            match st.lists.find(&n) {
                Some(l) => (format!("Replaces the saved list “{}”.", l.name), true),
                None if n.is_empty() => ("Give the list a name.".to_string(), false),
                // What lists.json holds is not known yet; a list of this name there goes.
                None if blind => ("The saved lists cannot be read yet: a saved list of this name will be replaced.".to_string(), true),
                None if !st.lists.has_room_for(&n) => (format!("{MAX_LISTS} saved lists: delete one to save another."), false),
                None => (String::new(), true),
            }
        };
        if let Some(ui) = self.ui() {
            ui.set_save_note(s(note));
            ui.set_save_ok(ok);
        }
    }

    fn save_confirm(&self) {
        let Some(ui) = self.ui() else { return };
        let name = list_name(&ui.get_save_name());
        if name.is_empty() {
            return;
        }
        // Never "Saved" for a list that would not fit.
        if !self.st.borrow().lists.has_room_for(&name) {
            self.toast(&format!("{MAX_LISTS} saved lists: delete one to save another."), ToastKind::Error, None);
            return;
        }
        let l = {
            let mut st = self.st.borrow_mut();
            st.current.name = name.clone();
            st.current.clone()
        };
        let (a, b) = (l.clone(), l.clone());
        self.save_lists(move |ls| {
            // A file found full when the change goes onto it: the last list is an
            // unsaved one then, never named as saved.
            let saved = ls.save_as(a.clone());
            ls.last = Some(if saved { b.clone() } else { SavedList { name: String::new(), ..b.clone() } });
        });
        self.close_dialog();
        if self.blind.borrow()[LISTS].on {
            // What lists.json holds is not known yet: whether it has room is not either.
            self.toast(&format!("The list “{name}” will be saved once lists.json can be read."), ToastKind::Info, None);
        } else {
            let id = self.toast_id(&format!("Saved the list “{name}”."), ToastKind::Ok, None);
            // Whether it landed: the command line may have filled the file since it was read.
            self.sync_lists(Some((name, id)));
        }
        self.rebuild();
    }

    fn ask_delete(&self) {
        let Some(name) = self.picked_list() else { return };
        // The delete goes onto lists.json once read, a list of this name there too.
        let text = if self.blind.borrow()[LISTS].on {
            "The saved list goes, and so does a saved list of this name in lists.json, which cannot be read yet. The board stays as it is, and so does the log."
        } else {
            "The saved list goes. The board stays as it is, and so does the log."
        };
        if let Some(ui) = self.ui() {
            ui.set_ask_title(s(format!("Delete the list “{name}”?")));
            ui.set_ask_text(s(text));
            ui.set_ask_yes(s("Delete"));
            ui.set_ask_other(s(""));
            ui.set_ask_danger(true);
        }
        self.open_dialog(DialogKind::Delete);
    }

    /// The saved list the picker shows (the board's, unchanged since it was saved).
    fn picked_list(&self) -> Option<String> {
        let st = self.st.borrow();
        let c = &st.current;
        st.lists.find(&c.name).filter(|l| !c.name.is_empty() && l.same_content(c)).map(|l| l.name.clone())
    }

    fn ask_yes(&self) {
        let kind = self.ui().map(|u| u.get_dialog()).unwrap_or(DialogKind::None);
        match kind {
            DialogKind::Delete => {
                let Some(name) = self.picked_list() else { return self.close_dialog() };
                {
                    let mut st = self.st.borrow_mut();
                    if st.current.name.eq_ignore_ascii_case(&name) {
                        st.current.name = String::new();
                    }
                }
                let (n, last) = (name.clone(), self.st.borrow().current.clone());
                self.save_lists(move |ls| {
                    ls.delete(&n);
                    ls.last = Some(last.clone());
                });
                self.close_dialog();
                self.toast(&format!("Deleted the list “{name}”."), ToastKind::Ok, None);
                self.rebuild();
            }
            DialogKind::Close => self.export(true),
            _ => self.close_dialog(),
        }
    }

    fn ask_other(&self) {
        if self.ui().map(|u| u.get_dialog()) == Some(DialogKind::Close) {
            self.st.borrow_mut().closing = true;
            self.close_dialog();
            if let Some(ui) = self.ui() {
                let _ = ui.hide();
            }
        }
    }

    /// The window's close button: with news in the log not exported, it asks once: "Export the
    /// log first?". A second close while it asks closes.
    pub fn close_requested(&self) -> CloseRequestResponse {
        let Some(ui) = self.ui() else { return CloseRequestResponse::HideWindow };
        if self.st.borrow().closing || ui.get_dialog() == DialogKind::Close {
            return CloseRequestResponse::HideWindow;
        }
        let n = self.log.borrow().unexported(self.st.borrow().exported);
        if n == 0 {
            return CloseRequestResponse::HideWindow;
        }
        ui.set_about_open(false);
        ui.set_ask_title(s("Export the log first?"));
        ui.set_ask_text(s(format!(
            "{n} event{} since {}: closing the window loses {}.",
            if n == 1 { "" } else { "s" },
            if self.st.borrow().exported.is_some() { "the last export" } else { "the start" },
            if n == 1 { "it" } else { "them" }
        )));
        ui.set_ask_yes(s("Export…"));
        ui.set_ask_other(s("Close without exporting"));
        ui.set_ask_danger(false);
        self.open_dialog(DialogKind::Close);
        CloseRequestResponse::KeepWindowShown
    }

    // ---------- export ----------

    /// The whole log as CSV, to a file the system's dialog names (written off the window's
    /// thread). `then_close`: the window closes once it is written.
    fn export(&self, then_close: bool) {
        self.close_dialog();
        if self.log.borrow().events.is_empty() {
            return;
        }
        // One at a time, and never a click that does nothing: the window stays.
        if self.st.borrow().export.is_some() {
            self.toast("The last export is still being written: try again once it is done.", ToastKind::Info, None);
            return;
        }
        let name = {
            let st = self.st.borrow();
            let list = crate::host::file_name_part(&st.current.name);
            let stamp = (self.svc.to_local)(self.svc.clock.wall_ms()).stamp();
            if list.is_empty() { format!("VibePing log {stamp}.csv") } else { format!("VibePing {list} {stamp}.csv") }
        };
        let Some(path) = (self.svc.save_as)(&name) else { return };
        // The window's timer stood still while the dialog was open, the pinging did not.
        self.take_notes();
        let (text, last, lines) = {
            let log = self.log.borrow();
            (crate::export::csv(&log, self.svc.to_local, &(self.svc.csv_format)()), log.last_id(), log.events.len())
        };
        let slot: Slot<Result<PathBuf, String>> = Arc::new(Mutex::new(None));
        let (out, p) = (slot.clone(), path);
        let write = move || {
            let r = write_atomic(&p, text.as_bytes()).map(|_| p.clone()).map_err(|e| e.to_string());
            *lock(&out) = Some(r);
        };
        self.st.borrow_mut().export = Some(Export { slot, last, lines, then_close });
        if self.svc.manual.is_some() {
            if self.hold_exports.get() {
                self.st.borrow_mut().held_write = Some(Box::new(write));
                return;
            }
            write();
            self.poll_export();
        } else {
            std::thread::spawn(write);
            self.run_timer();
        }
    }

    /// Tests: exports' writes wait (as on a slow share) until `release_exports`.
    #[doc(hidden)]
    pub fn hold_exports(&self, hold: bool) {
        self.hold_exports.set(hold);
    }

    /// Tests: the held write happens now, and the window learns of it.
    #[doc(hidden)]
    pub fn release_exports(&self) {
        let w = self.st.borrow_mut().held_write.take();
        if let Some(w) = w {
            w();
            self.poll_export();
        }
    }

    fn poll_export(&self) {
        let done = {
            let st = self.st.borrow();
            st.export.as_ref().and_then(|e| lock(&e.slot).take())
        };
        let Some(r) = done else { return };
        let Some(ex) = self.st.borrow_mut().export.take() else { return };
        match r {
            Ok(path) => {
                {
                    let mut st = self.st.borrow_mut();
                    st.exported = st.exported.max(ex.last);
                }
                let file = hosts::clean(&path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default());
                self.toast(&format!("Exported {} line{} to {file}", ex.lines, if ex.lines == 1 { "" } else { "s" }), ToastKind::Ok, Some(path));
                if ex.then_close {
                    // News since the file's text was made is not in it: the question comes again.
                    self.take_notes();
                    self.close_dialog();
                    if self.close_requested() == CloseRequestResponse::HideWindow {
                        self.st.borrow_mut().closing = true;
                        if let Some(ui) = self.ui() {
                            let _ = ui.hide();
                        }
                    }
                }
            }
            Err(e) => self.toast(&format!("Could not export the log: {e}"), ToastKind::Error, None),
        }
        self.rebuild();
    }

    // ---------- the tiles and the keys ----------

    fn sort_picked(&self, i: i32) {
        let by_state = i == 1;
        if self.st.borrow().prefs.by_state() == by_state {
            return;
        }
        self.save_prefs(move |p| p.sort = if by_state { "state".into() } else { String::new() });
        self.rebuild();
    }

    fn tile_clicked(&self, i: i32) {
        let Ok(i) = usize::try_from(i) else { return };
        {
            let mut st = self.st.borrow_mut();
            st.selected = if st.selected == Some(i) { None } else { Some(i) };
        }
        self.rebuild();
    }

    /// A double-click: the tile ends selected (its second click toggled it off again).
    fn tile_opened(&self, i: i32) {
        let Ok(i) = usize::try_from(i) else { return };
        self.st.borrow_mut().selected = Some(i);
        self.rebuild();
    }

    fn key(&self, text: &str, _ctrl: bool, _shift: bool) -> bool {
        if key_is(text, Key::Escape) {
            if self.st.borrow().selected.is_some() {
                self.st.borrow_mut().selected = None;
                self.rebuild();
                return true;
            }
            return false;
        }
        let step: i64 = {
            let cols = self.st.borrow().cols.max(1) as i64;
            if key_is(text, Key::LeftArrow) {
                -1
            } else if key_is(text, Key::RightArrow) {
                1
            } else if key_is(text, Key::UpArrow) {
                -cols
            } else if key_is(text, Key::DownArrow) {
                cols
            } else {
                return false;
            }
        };
        {
            let mut st = self.st.borrow_mut();
            let n = st.order.len() as i64;
            if n == 0 {
                return false;
            }
            let pos = st.selected.and_then(|sel| st.order.iter().position(|&h| h == sel));
            let next = match pos {
                None => 0,
                Some(p) => (p as i64 + step).clamp(0, n - 1),
            };
            st.selected = Some(st.order[next as usize]);
            st.scroll_seq += 1;
        }
        self.rebuild();
        true
    }

    fn chart_resized(&self, w: f32, h: f32) {
        let new = (w.round(), h.round());
        if self.chart.get() != new {
            self.chart.set(new);
            if self.st.try_borrow_mut().is_ok() {
                self.rebuild();
            }
        }
    }

    /// The status line, with `Portable · ` in front of it in a portable copy.
    fn portable_status(&self, t: String) -> String {
        if self.svc.mode.portable() && !t.is_empty() { format!("Portable · {t}") } else { t }
    }

    // ---------- toasts ----------

    /// A toast, bottom right: errors stay 10 s, the rest 5 s. With `reveal` it offers "Show".
    pub fn toast(&self, text: &str, kind: ToastKind, reveal: Option<PathBuf>) {
        self.toast_id(text, kind, reveal);
    }

    /// A toast, and its id (to take it back when what it says is no longer true).
    fn toast_id(&self, text: &str, kind: ToastKind, reveal: Option<PathBuf>) -> i32 {
        let id = {
            let mut st = self.st.borrow_mut();
            st.toast_seq += 1;
            let id = st.toast_seq;
            if let Some(p) = reveal.clone() {
                st.toast_paths.insert(id, p);
            }
            id
        };
        while self.toasts.row_count() >= 3 {
            let old = self.toasts.row_data(0).map(|t| t.id).unwrap_or(0);
            self.drop_toast(old);
        }
        self.toasts.push(ToastItem { id, text: s(hosts::clean(text)), kind, action: if reveal.is_some() { s("Show") } else { s("") } });
        self.arm_toast(id, if kind == ToastKind::Error { 10_000 } else { 5_000 });
        id
    }

    /// A toast's timer, `ms` from now. Only its newest timer counts, and while a dialog or About
    /// is open it waits (`dialogs_closed` gives it its full time again).
    fn arm_toast(&self, id: i32, ms: u64) {
        let generation = {
            let mut st = self.st.borrow_mut();
            let t = st.toast_time.entry(id).or_insert((0, ms));
            t.0 += 1;
            t.0
        };
        let w = self.me.borrow().clone();
        Timer::single_shot(Duration::from_millis(ms), move || {
            let Some(a) = w.upgrade() else { return };
            let current = a.st.borrow().toast_time.get(&id).is_some_and(|t| t.0 == generation);
            if current && !a.ui().is_some_and(|ui| ui.get_about_open() || ui.get_dialog() != DialogKind::None) {
                a.drop_toast(id);
            }
        });
    }

    fn dialogs_closed(&self) {
        let all: Vec<(i32, u64)> = self.st.borrow().toast_time.iter().map(|(id, t)| (*id, t.1)).collect();
        for (id, ms) in all {
            self.arm_toast(id, ms);
        }
    }

    fn drop_toast(&self, id: i32) {
        if let Some(i) = self.toasts.iter().position(|t| t.id == id) {
            self.toasts.remove(i);
        }
        self.st.borrow_mut().toast_time.remove(&id);
        self.st.borrow_mut().toast_paths.remove(&id);
    }

    fn toast_action(&self, id: i32) {
        let p = self.st.borrow().toast_paths.get(&id).cloned();
        if let Some(p) = p {
            (self.svc.reveal)(&p);
        }
        self.drop_toast(id);
    }

    // ---------- drawing ----------

    /// Everything on screen from the current state: the tiles that changed, the strip, the
    /// status line, the detail.
    pub fn rebuild(&self) {
        let Some(ui) = self.ui() else { return };
        let (now, wall) = self.now();
        let to_local = self.svc.to_local;
        let mut st = self.st.borrow_mut();
        // ---- the bar ----
        let names = st.lists.names();
        if self.list_names.row_count() != names.len() || self.list_names.iter().zip(names.iter()).any(|(a, b)| a.as_str() != b) {
            self.list_names.set_vec(names.iter().map(s).collect::<Vec<_>>());
        }
        let picked = {
            let c = &st.current;
            st.lists.position(&c.name).filter(|&i| !c.name.is_empty() && st.lists.lists[i].same_content(c))
        };
        ui.set_list_index(picked.map_or(-1, |i| i as i32));
        ui.set_list_placeholder(s(match (&st.board, st.current.name.as_str()) {
            (None, _) => "No list yet".to_string(),
            (Some(_), "") => "Unsaved list".to_string(),
            (Some(_), n) if picked.is_none() => format!("{} · edited", hosts::clean(n)),
            (Some(_), n) => hosts::clean(n),
        }));
        ui.set_interval(INTERVALS_MS.iter().position(|&v| v == st.current.interval_ms).unwrap_or(2) as i32);
        ui.set_sort(st.prefs.by_state() as i32);
        ui.set_has_events(!self.log.borrow().events.is_empty());
        ui.set_events_note(s("Nothing has happened yet. Drops, returns and marks land here, newest first."));
        let log_len = self.log.borrow().events.len();
        ui.set_events_title(s(match (log_len, self.log.borrow().dropped) {
            (0, _) => "EVENTS".to_string(),
            (n, 0) => format!("EVENTS · {n}"),
            (n, d) => format!("EVENTS · {n} · {d} older dropped"),
        }));
        let list_title = if st.current.name.is_empty() { "Unsaved list".to_string() } else { hosts::clean(&st.current.name) };

        let Some(board) = st.board.clone() else {
            drop(st);
            sync(&self.tiles, Vec::new());
            ui.set_has_hosts(false);
            ui.set_running(false);
            ui.set_marked(false);
            ui.set_can_reresolve(false);
            ui.set_tiles_note(s("No hosts yet. Edit list: paste one host per line, an address or a name, then a label if you like. Up to 100."));
            ui.set_summary(SummaryInfo { hosts: s("—"), answering: s("—"), down: s("—"), outages: s("—"), longest: s("—"), ..Default::default() });
            ui.set_status_left(s(self.portable_status(if self.st.borrow().opening.is_some() { "Reading the list…" } else { "Ready · no list" }.to_string())));
            ui.set_status_warn(false);
            ui.set_status_right(s(format!("ICMP {PAYLOAD} bytes")));
            ui.set_window_title(s("VibePing"));
            ui.set_detail(DetailInfo::default());
            ui.set_detail_hint(s("Click a tile for its last minutes, its numbers and its own events."));
            return;
        };
        let b = lock(&board);
        let running = b.running;
        let n = b.hosts.len();
        // ---- the tiles ----
        let mut order = std::mem::take(&mut st.order);
        if st.prefs.by_state() {
            let ranks: Vec<u8> = b.hosts.iter().map(|h| h.state().rank()).collect();
            state_order(&mut order, &ranks);
        } else {
            order.clear();
            order.extend(0..n);
        }
        if st.selected.is_some_and(|i| i >= n) {
            st.selected = None;
        }
        st.shown.resize(n, None);
        let mut rows_changed = Vec::new();
        for (pos, &i) in order.iter().enumerate() {
            let h = &b.hosts[i];
            let want = Shown { host: i, version: h.version, selected: st.selected == Some(i), running };
            if st.shown[pos] != Some(want) || self.tiles.row_count() <= pos {
                st.shown[pos] = Some(want);
                rows_changed.push((pos, tile_row(h, i, want.selected, running)));
            }
        }
        st.order = order;
        drop_extra(&self.tiles, n);
        // ---- the strip and the status line ----
        let summary = summary(&b, now, to_local);
        let down = b.hosts.iter().filter(|h| h.state() == HostState::Down).count();
        let local: Vec<(u32, bool)> = b
            .hosts
            .iter()
            .filter(|h| h.state() == HostState::Down)
            .filter_map(|h| match h.stats.last_loss {
                Some(crate::stats::Loss::Local(st)) => Some((st, h.target.is_some_and(|t| t.ip.is_ipv6()))),
                _ => None,
            })
            .collect();
        let mut status = vec![list_title.clone(), format!("{n} host{}", if n == 1 { "" } else { "s" }), format!("every {}", log::interval(b.interval_ms))];
        if running || b.stopped_ms.is_some() {
            status.push(format!("{down} down"));
        }
        let unresolved = b.hosts.iter().filter(|h| h.target.is_none() && !h.resolving).count();
        let resolving = b.hosts.iter().filter(|h| h.resolving).count();
        if resolving > 0 {
            status.push(format!("resolving {resolving} name{}…", if resolving == 1 { "" } else { "s" }));
        } else if unresolved > 0 {
            status.push(format!("{unresolved} unresolved"));
        }
        let late: u64 = b.hosts.iter().map(|h| h.stats.late + h.stats.skipped).sum();
        if late > 0 {
            status.push(format!("{late} probes late (at most {} out at once)", crate::board::MAX_IN_FLIGHT));
        }
        if running {
            status.push(format!("running {}", clock::clock_text(now.saturating_sub(b.started_ms))));
        } else if let Some(stop) = b.stopped_ms {
            status.push(format!("stopped after {}", clock::clock_text(stop.saturating_sub(b.started_ms))));
        } else {
            status.push("ready".into());
        }
        let warn = !local.is_empty();
        if warn {
            status.push(format!(
                "{} host{} cannot be reached from this computer: {}",
                local.len(),
                if local.len() == 1 { "" } else { "s" },
                crate::icmp::words(local[0].0, local[0].1)
            ));
        }
        let names = b.hosts.iter().any(|h| h.entry.literal.is_none());
        let fam = match b.family {
            Family::Auto => "",
            Family::V4 => " · names as IPv4",
            Family::V6 => " · names as IPv6",
        };
        let right = format!("ICMP {PAYLOAD} bytes · timeout {}{fam}", log::interval(b.timeout_ms));
        let marked = b.mark.is_some();
        // ---- the detail ----
        let sel = st.selected;
        let chart = self.chart.get();
        let detail = sel.map(|i| {
            let h = &b.hosts[i];
            let key = (i, h.version, (chart.0 as i64, chart.1 as i64));
            let changed = st.detail_key != Some(key);
            st.detail_key = Some(key);
            (i, changed.then(|| detail(h, b.interval_ms, now, chart)))
        });
        if sel.is_none() {
            st.detail_key = None;
        }
        let scroll = sel.and_then(|i| st.order.iter().position(|&h| h == i)).map(|p| (p as i32, st.scroll_seq));
        let board_id = st.board_id;
        let host_titles: Option<String> = sel.map(|i| b.hosts[i].entry.title());
        drop(b);
        drop(st);

        for (pos, row) in rows_changed {
            if pos < self.tiles.row_count() {
                self.tiles.set_row_data(pos, row);
            } else {
                self.tiles.push(row);
            }
        }
        ui.set_has_hosts(n > 0);
        ui.set_running(running);
        ui.set_marked(marked);
        ui.set_can_reresolve(names);
        ui.set_tiles_note(s(""));
        ui.set_summary(summary);
        ui.set_status_left(s(self.portable_status(status.join(" · "))));
        ui.set_status_warn(warn);
        ui.set_status_right(s(right));
        ui.set_window_title(s(format!("{list_title} · VibePing")));
        ui.set_detail_hint(s("Click a tile for its last minutes, its numbers and its own events."));
        if let Some((pos, seq)) = scroll {
            ui.set_scroll_to(pos);
            ui.set_scroll_seq(seq);
        }
        match detail {
            None => {
                ui.set_detail(DetailInfo::default());
                sync(&self.stats, Vec::new());
                sync(&self.detail_events, Vec::new());
                self.st.borrow_mut().detail_log = None;
            }
            Some((i, built)) => {
                if let Some((d, stats)) = built {
                    ui.set_detail(d);
                    sync(&self.stats, stats);
                }
                let key = (i, self.log.borrow().last_id().unwrap_or(0), log_len);
                if self.st.borrow().detail_log != Some(key) {
                    self.st.borrow_mut().detail_log = Some(key);
                    let me = HostRef { board: board_id, index: i };
                    let log = self.log.borrow();
                    let rows: Vec<EventRow> = log.events.iter().rev().filter(|e| e.host == Some(me)).take(DETAIL_EVENTS).map(|e| event_row(e, to_local, false)).collect();
                    drop(log);
                    sync(&self.detail_events, rows);
                }
                let _ = host_titles;
                let _ = wall;
            }
        }
    }
}

/// A lookup's answer counts only for the board on screen and the newest lookup of its host
/// (an answer to an earlier list, or overtaken by a Re-resolve, does nothing).
pub fn answer_counts(board_id: u32, want: &[u64], board: u32, host: usize, lookup: u64) -> bool {
    board == board_id && want.get(host) == Some(&lookup)
}

/// Bring a model in line with `rows`, touching only the rows that changed.
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    let n = rows.len();
    for (i, r) in rows.into_iter().enumerate() {
        if i < model.row_count() {
            if model.row_data(i).as_ref() != Some(&r) {
                model.set_row_data(i, r);
            }
        } else {
            model.push(r);
        }
    }
    drop_extra(model, n);
}

fn drop_extra<T: Clone + 'static>(model: &VecModel<T>, n: usize) {
    while model.row_count() > n {
        model.remove(model.row_count() - 1);
    }
}

/// A list file as text: UTF-8 (with or without its BOM) or UTF-16 with its BOM (Notepad's
/// "Unicode"), at most 1 MB.
pub fn read_list_file(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE {
        return Err(format!("it is {} KB: a list is at most {} KB", meta.len() / 1024, MAX_FILE / 1024));
    }
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    decode(&b)
}

pub fn decode(b: &[u8]) -> Result<String, String> {
    let utf16 = |be: bool| -> Result<String, String> {
        let units: Vec<u16> = b[2..].as_chunks::<2>().0.iter().map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }).collect();
        String::from_utf16(&units).map_err(|_| "it is not valid UTF-16 text".to_string())
    };
    match b {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).map_err(|_| "it is not valid UTF-8 text".into()),
        [0xFF, 0xFE, ..] => utf16(false),
        [0xFE, 0xFF, ..] => utf16(true),
        _ => String::from_utf8(b.to_vec()).map_err(|_| "it is not text VibePing can read (UTF-8 or UTF-16 with its BOM)".into()),
    }
}

/// Give each state a run of slots, then fill them in list order to break ties.
fn state_order(order: &mut Vec<usize>, ranks: &[u8]) {
    let mut next = [0usize; HostState::NotStarted as usize + 1];
    for &rank in ranks {
        next[rank as usize] += 1;
    }
    let mut start = 0;
    for slot in &mut next {
        let count = *slot;
        *slot = start;
        start += count;
    }
    order.resize(ranks.len(), 0);
    for (i, &rank) in ranks.iter().enumerate() {
        let slot = &mut next[rank as usize];
        order[*slot] = i;
        *slot += 1;
    }
}

/// A tile from a host.
pub fn tile_row(h: &crate::board::Host, i: usize, selected: bool, running: bool) -> TileRow {
    let state = h.state();
    let word = match state {
        HostState::Unresolved if h.resolving => "resolving…",
        HostState::NotStarted if running => "waiting…",
        st => st.word(),
    };
    let addr = match (h.target, &h.unresolved) {
        (Some(t), _) => t.to_string(),
        (None, _) if h.resolving => hosts::clean(&h.entry.host),
        (None, Some(why)) => why.words(),
        (None, None) => hosts::clean(&h.entry.host),
    };
    let last = h.stats.last();
    let rtt = match last {
        Some(Sample { rtt_us: Some(us), .. }) => log::ms_text(us),
        Some(Sample { rtt_us: None, .. }) => "lost".to_string(),
        None => "—".to_string(),
    };
    let loss = h.stats.loss().map(|l| format!("{} loss", log::loss_text(l))).unwrap_or_default();
    let (bars, ticks, scale) = sparkline(&h.stats.history);
    let mut a11y = vec![addr.clone(), word.to_string()];
    if last.is_some() {
        a11y.push(rtt.clone());
        a11y.push(loss.clone());
    }
    if let (HostState::Down, Some(l)) = (state, h.stats.last_loss) {
        a11y.push(crate::icmp::loss_words(&l, h.target.is_some_and(|t| t.ip.is_ipv6())));
    }
    TileRow {
        index: i as i32,
        title: s(h.entry.title()),
        addr: s(addr),
        rtt: s(rtt),
        loss: s(loss),
        state: s(word),
        tone: state.tone(),
        scale: s(scale),
        bars: s(bars),
        ticks: s(ticks),
        selected,
        a11y: s(a11y.join(", ")),
    }
}

/// The scale's top: the smallest of 1, 2, 3, 4, 5, 6, 8 (times a power of ten) at or above `v`
/// ms, at least 0.1 ms. Fine enough not to waste the box, round enough to read.
pub fn nice_ceil(v: f64) -> f64 {
    let v = v.max(0.1);
    let mag = 10f64.powf(v.log10().floor());
    for m in [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0] {
        if m * mag >= v - 1e-9 {
            return (m * mag * 1e6).round() / 1e6;
        }
    }
    10.0 * mag
}

fn scale_label(ms: f64) -> String {
    if ms < 1.0 { format!("{ms:.1} ms") } else { format!("{ms:.0} ms") }
}

/// A tile's sparkline as path commands in a 180 x 24 pixel box: the last 60 probes, newest at
/// the right, a 2 px bar per reply on a 3 px pitch rising from the bottom up to 18 px (at least
/// 1 px, clipped at the scale), a lost probe a 2 x 4 px tick hanging from the top. The scale is
/// the tile's own: its replies' 95th percentile, rounded up to a readable value.
pub fn sparkline(history: &VecDeque<Sample>) -> (String, String, String) {
    let shown: Vec<&Sample> = history.iter().skip(history.len().saturating_sub(BARS)).collect();
    let mut v: Vec<u32> = shown.iter().filter_map(|s| s.rtt_us).collect();
    if shown.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    let scale_ms = if v.is_empty() {
        None
    } else {
        v.sort_unstable();
        let p95 = v[((v.len() - 1) as f64 * 0.95).round() as usize] as f64 / 1000.0;
        Some(nice_ceil(p95))
    };
    let (mut bars, mut ticks) = (String::new(), String::new());
    let left = BARS - shown.len();
    for (k, smp) in shown.iter().enumerate() {
        let x = (left + k) * 3;
        match (smp.rtt_us, scale_ms) {
            (Some(us), Some(sc)) => {
                let px = ((us as f64 / 1000.0 / sc) * 18.0).round().clamp(1.0, 18.0) as u32;
                bars.push_str(&format!("M{x} {}H{}V24H{x}Z", 24 - px, x + 2));
            }
            _ => ticks.push_str(&format!("M{x} 0H{}V4H{x}Z", x + 2)),
        }
    }
    (bars, ticks, scale_ms.map(scale_label).unwrap_or_default())
}

/// The summary strip.
fn summary(b: &Board, now: u64, to_local: ToLocal) -> SummaryInfo {
    let n = b.hosts.len();
    let started = b.running || b.stopped_ms.is_some();
    let count = |f: &dyn Fn(HostState) -> bool| b.hosts.iter().filter(|h| f(h.state())).count();
    let unresolved = count(&|s| s == HostState::Unresolved);
    let mut out = SummaryInfo {
        hosts: s(n.to_string()),
        hosts_sub: s(if unresolved > 0 { format!("{unresolved} unresolved") } else { String::new() }),
        answering: s("—"),
        down: s("—"),
        outages: s("—"),
        longest: s("—"),
        ..Default::default()
    };
    if !started {
        return out;
    }
    let end = b.stopped_ms.unwrap_or(now);
    let since = b.since_ms();
    let answering = count(&|s| matches!(s, HostState::Answering | HostState::Slow | HostState::Dropping));
    let (dropping, slow) = (count(&|s| s == HostState::Dropping), count(&|s| s == HostState::Slow));
    let down = count(&|s| s == HostState::Down);
    out.answering = s(answering.to_string());
    out.answering_sub = s(match (dropping, slow) {
        (0, 0) => String::new(),
        (d, 0) => format!("{d} dropping"),
        (0, sl) => format!("{sl} slow"),
        (d, sl) => format!("{d} dropping · {sl} slow"),
    });
    out.down = s(down.to_string());
    out.down_tone = if down > 0 { 3 } else { 0 };
    let outages: u32 = b.hosts.iter().map(|h| h.stats.outages_since(since)).sum();
    // The start's (or mark's) wall time: now's, less the monotonic time since.
    out.outages = s(outages.to_string());
    let t = to_local(b.since_wall());
    out.outages_sub = s(format!("since {:02}:{:02}", t.hour, t.minute));
    let longest = b.hosts.iter().filter_map(|h| h.stats.longest_since(since, end).map(|l| (l, h.entry.title()))).max_by_key(|x| x.0);
    if let Some((l, who)) = longest {
        out.longest = s(clock::duration(l));
        out.longest_sub = s(who);
    }
    if let Some(m) = b.mark {
        out.window = s(clock::clock_text(end.saturating_sub(m)));
        let t = to_local(b.mark_wall);
        out.window_sub = s(format!("from {:02}:{:02}", t.hour, t.minute));
    }
    out
}

/// The detail panel for a host: who, how it is doing, its chart in the plot's own pixels, and
/// its numbers.
fn detail(h: &crate::board::Host, interval_ms: u32, _now: u64, (w, hgt): (f32, f32)) -> (DetailInfo, Vec<StatItem>) {
    let state = h.state();
    let v6 = h.target.is_some_and(|t| t.ip.is_ipv6());
    let note = match (state, h.stats.last_loss, &h.unresolved) {
        (HostState::Unresolved, _, Some(why)) => format!("{}: {}", hosts::clean(&h.entry.host), why.words()),
        (HostState::Down | HostState::Dropping, Some(l), _) => format!("last loss: {}", crate::icmp::loss_words(&l, v6)),
        _ => String::new(),
    };
    let mut d = DetailInfo {
        shown: true,
        title: s(h.entry.title()),
        addr: s(match h.target {
            Some(t) if hosts::clean(&h.entry.host) != t.to_string() => format!("{} · {t}", hosts::clean(&h.entry.host)),
            Some(t) => t.to_string(),
            None => hosts::clean(&h.entry.host),
        }),
        state: s(state.word()),
        tone: state.tone(),
        note: s(note),
        ..Default::default()
    };
    let st = &h.stats;
    let ms = |v: Option<u32>| v.map(log::ms_text).unwrap_or_else(|| "—".into());
    let stats = vec![
        StatItem { caption: s("SENT"), value: s(st.sent.to_string()) },
        StatItem { caption: s("RECEIVED"), value: s(st.received.to_string()) },
        StatItem { caption: s("LOSS"), value: s(if st.sent > 0 { log::loss_text((st.sent - st.received) as f64 / st.sent as f64) } else { "—".into() }) },
        StatItem { caption: s("LATE"), value: s((st.late + st.skipped).to_string()) },
        StatItem { caption: s("BEST"), value: s(ms(st.best_us)) },
        StatItem { caption: s("MEDIAN"), value: s(ms(st.history_median_us())) },
        StatItem { caption: s("WORST"), value: s(ms(st.worst_us)) },
        StatItem { caption: s("JITTER"), value: s(st.jitter_us().map(|j| log::ms_text(j.round() as u32)).unwrap_or_else(|| "—".into())) },
    ];
    let (w, hh) = (w.floor() as i64, hgt.floor() as i64);
    if w < 20 || hh < 24 {
        return (d, stats);
    }
    // The span grows with the history in whole minutes, up to its full length (600 probes: ten
    // minutes at 1 s, two at 0.2 s).
    let full = crate::stats::HISTORY as u64 * interval_ms as u64;
    let have = match (st.history.front(), st.history.back()) {
        (Some(a), Some(b)) => b.at_ms - a.at_ms + interval_ms as u64,
        _ => 0,
    };
    let span = (have.div_ceil(60_000) * 60_000).clamp(60_000.min(full), full);
    d.x_left = s(if span >= 60_000 { format!("−{} min", span / 60_000) } else { format!("−{} s", span / 1000) });
    let (top, base) = (6i64, hh - 1);
    let mid = (top + base) / 2;
    d.y_top_at = top as f32;
    d.y_mid_at = mid as f32;
    let rect = |x0: i64, y0: i64, x1: i64, y1: i64| format!("M{x0} {y0}H{x1}V{y1}H{x0}Z");
    let mut grid = rect(0, top, w, top + 1);
    grid.push_str(&rect(0, mid, w, mid + 1));
    grid.push_str(&rect(0, base, w, base + 1));
    d.grid = s(grid);
    let Some(newest) = st.history.back().map(|x| x.at_ms) else {
        d.empty = s(if state == HostState::Unresolved { "No address to ping" } else { "No probes yet" });
        return (d, stats);
    };
    let mut v: Vec<u32> = st.history.iter().filter_map(|x| x.rtt_us).collect();
    let from = newest as i64 + interval_ms as i64 - span as i64;
    // Columns: as many as fit (each at least 2 px), each a slice of the span: min..max as a band,
    // the mean as a 2 px mark, a loss as a mark above the top line.
    let probes = (span / interval_ms.max(1) as u64).max(1) as i64;
    let cw = (w / probes).max(2);
    let cols = (w / cw).min(probes).max(1) as usize;
    let per = span as f64 / cols as f64;
    let x0 = w - cols as i64 * cw;
    let bw = if cw > 3 { cw - 1 } else { cw };
    let ymax = if v.is_empty() {
        1.0
    } else {
        v.sort_unstable();
        let p98 = v[((v.len() - 1) as f64 * 0.98).round() as usize] as f64 / 1000.0;
        nice_ceil(p98 * 1.05)
    };
    if !v.is_empty() {
        d.y_top = s(scale_label(ymax));
        d.y_mid = s(scale_label(ymax / 2.0));
    }
    let y = |ms: f64| -> i64 { base - ((ms / ymax).min(1.0) * (base - top) as f64).round() as i64 };
    let mut buckets: Vec<(u32, u32, f64, u32, bool)> = vec![(u32::MAX, 0, 0.0, 0, false); cols];
    for smp in &st.history {
        let c = (((smp.at_ms as i64 - from) as f64) / per).floor();
        if c < 0.0 {
            continue;
        }
        let b = &mut buckets[(c as usize).min(cols - 1)];
        match smp.rtt_us {
            Some(us) => {
                b.0 = b.0.min(us);
                b.1 = b.1.max(us);
                b.2 += us as f64;
                b.3 += 1;
            }
            None => b.4 = true,
        }
    }
    let (mut range, mut avg, mut loss) = (String::new(), String::new(), String::new());
    for (c, b) in buckets.iter().enumerate() {
        let x = x0 + c as i64 * cw;
        if b.3 > 0 {
            let (lo, hi) = (y(b.0 as f64 / 1000.0), y(b.1 as f64 / 1000.0));
            range.push_str(&rect(x, hi, x + bw, (lo + 1).max(hi + 1)));
            let m = y(b.2 / b.3 as f64 / 1000.0);
            avg.push_str(&rect(x, (m - 1).max(top), x + bw, (m + 1).max(top + 2)));
        }
        if b.4 {
            loss.push_str(&rect(x, 0, x + bw, 4));
        }
    }
    if v.is_empty() {
        d.empty = s("No replies in this span");
    }
    d.range = s(range);
    d.avg = s(avg);
    d.loss = s(loss);
    (d, stats)
}
