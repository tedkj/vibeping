//! VibePing: the change-window board. 5 to 100 hosts as tiles with live round trip, loss and a
//! sparkline, and a timestamped log of every drop and return with its outage. A VibeWare app:
//! Rust and Slint on the software renderer, one small exe, no runtime beside it.
//!
//! The engine (`hosts`, `stats`, `board`, `icmp`, `clock`) measures; `log` and `export` say what
//! happened; `lists` keeps the saved lists; `controller` ties it to the window, which only lays
//! out and draws. `cli` is the same engine without the window, for scripts and agents.

pub mod board;
pub mod check;
pub mod cli;
// The command line's shared plumbing is the vibeware-cli library, the same for every
// VibeWare app; the module names are the ones these files had here.
pub use vibeware_cli::{cli_core, cli_guard, cli_runs};
pub mod clock;
pub mod controller;
pub mod export;
pub mod host;
pub mod hosts;
pub mod icmp;
pub mod launch;
pub mod lists;
pub mod log;
pub mod portable;
pub mod prefs;
pub mod stats;
pub mod text;
pub mod trust;

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

slint::include_modules!();

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What the window remembers between runs (prefs.json in %APPDATA%\com.tedkj.vibeping). The
/// lists, with their family and interval, are lists.json's.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// "dark" or "light" once the user has picked one; until then the system's choice.
    pub theme: Option<String>,
    /// "state" sorts the tiles by state; anything else keeps the list's order.
    pub sort: String,
}

impl Prefs {
    pub fn dark(&self) -> bool {
        match self.theme.as_deref() {
            Some("dark") => true,
            Some("light") => false,
            _ => host::system_dark(),
        }
    }

    pub fn by_state(&self) -> bool {
        self.sort == "state"
    }

    /// Only the values the window offers survive a hand-edited file; the rest fall back.
    pub fn sanitized(mut self) -> Prefs {
        if !matches!(self.theme.as_deref(), None | Some("dark") | Some("light")) {
            self.theme = None;
        }
        if self.sort != "state" {
            self.sort = String::new();
        }
        self
    }
}

/// The window with its basics wired: theme, version, copying. The controller adds the rest (the
/// theme switch too: it saves on the prefs thread).
pub fn window(prefs: prefs::Store<Prefs>) -> Result<AppWindow, slint::PlatformError> {
    let ui = AppWindow::new()?;
    let p = prefs.load().sanitized();
    ui.global::<Theme>().set_dark(p.dark());
    ui.set_version(VERSION.into());
    ui.on_copy_text(|t| host::copy_text(&t).is_ok());
    Ok(ui)
}
