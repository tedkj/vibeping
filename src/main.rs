// VibePing: one process, no browser engine, the software renderer.
#![windows_subsystem = "windows"]

use slint::ComponentHandle;

/// The real release-list fetcher (WinHTTP), the exe's alone: it is in no test build, not the
/// lib's, not the integration tests', not this exe's own unit tests', so no test can go online
/// (tests/pe.rs checks this line).
#[cfg(not(test))]
mod net;

/// The window's Win32 handle, for `host::fit_to_work_area`.
fn hwnd_of(w: &slint::winit_030::winit::window::Window) -> Option<isize> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

fn main() -> Result<(), slint::PlatformError> {
    // DLL hardening, first of all: every DLL loaded from here on comes from
    // System32, never from the exe's own folder (a USB stick's, which anyone holding it can
    // write, or the per-user install folder, which the user's own programs can write). The static
    // imports are covered by the link flag /DEPENDENTLOADFLAG:0x800 (build.rs).
    // SAFETY: a process-wide setting with a valid flag; nothing has been loaded by name yet.
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    // No Windows "No Disk" box: a file call on an empty card reader or drive gets its error back
    // instead of a modal box. tests/pe.rs checks this block comes next.
    // SAFETY: a process-wide setting with a valid flag, the bits already set kept.
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SetErrorMode};
        SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS);
    }
    // The command line: `VibePing.exe [<file>]`, the file a path (args_os: any name). A second
    // argument, or an option (`--...`; a file literally named so is `.\--name`), ends the process
    // before any window or file (exit code 2). Several files dropped on the exe (launch.rs, told
    // by their shape): the first is the list, and a toast says the others were left out.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let (args, left_out) = match vibeping::launch::several(&args) {
        Some((first, note)) => (vec![first], Some(note)),
        None => (args, None),
    };
    if args.len() > 1 || args.iter().any(|a| a.to_string_lossy().starts_with("--")) {
        std::process::exit(2);
    }
    // Portable (a `portable` file beside the exe, or a removable disk) is decided before any
    // prefs are read, from the exe's final path.
    let exe = vibeping::portable::final_path(&std::env::current_exe().unwrap_or_default());
    #[allow(unused_mut)]
    let mut mode = vibeping::portable::detect(&exe);
    #[allow(unused_mut)]
    let mut paths = match &mode {
        vibeping::portable::Mode::Installed => vibeping::host::paths(),
        vibeping::portable::Mode::Portable { dir } | vibeping::portable::Mode::ReadOnly { dir, .. } => vibeping::portable::paths(dir),
    };
    // Live checks and measurements only: the app's folders in a place of the developer's choosing,
    // so nothing touches the real profile. It wins over portable. Never in a shipped build.
    #[cfg(feature = "dev-hooks")]
    if let Some(home) = std::env::var_os("VIBEPING_DEV_HOME").map(std::path::PathBuf::from) {
        paths = vibeping::host::Paths { config: home.join("config"), local_data: home.join("local") };
        mode = vibeping::portable::Mode::Installed;
    }
    // The probe hands back the value it was asked about, and `main` goes on with that one only: the
    // old binding is gone (`dev_probe`).
    #[cfg(feature = "dev-hooks")]
    let paths = dev_probe(paths);
    // A portable copy whose folder cannot be written, or whose data folder is a link, reads its
    // saved settings and lists and writes nothing.
    let read_only = matches!(mode, vibeping::portable::Mode::ReadOnly { .. });
    let prefs = if read_only { vibeping::prefs::Store::memory_only(paths.config.join("prefs.json")) } else { vibeping::prefs::Store::new(paths.config.join("prefs.json")) };
    let lists = if read_only { vibeping::prefs::Store::memory_only(paths.config.join("lists.json")) } else { vibeping::prefs::Store::new(paths.config.join("lists.json")) };
    let ui = vibeping::window(prefs.clone())?;
    // The one place that names the real release-list fetcher (tests/pe.rs checks it): every test
    // hands the controller a fake, so no test goes online. This exe's unit-test build has no
    // `net` and never runs `main`: it gets a stand-in that fetches nothing.
    #[cfg(not(test))]
    let fetch = std::sync::Arc::new(net::fetch_release_list);
    #[cfg(test)]
    let fetch = std::sync::Arc::new(|_: &str| vibeping::check::Fetched::Failed("a test build has no fetcher".into()));
    let app = vibeping::controller::App::attach(&ui, prefs, lists, vibeping::controller::Services::system(mode, fetch));
    // `VibePing.exe <file>`: that list, started.
    if let Some(file) = args.into_iter().next() {
        app.open_file(std::path::PathBuf::from(file));
    }
    if let Some(note) = left_out {
        app.toast(&note, vibeping::ToastKind::Info, None);
    }
    // The window opens at its preferred size; on a small or highly scaled screen that runs past
    // the taskbar, so the first window event once it is on screen fits it into the monitor's work
    // area, once (a minimized start waits for the restore).
    let fitted = std::cell::Cell::new(false);
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor};
        ui.window().on_winit_window_event(move |window, _| {
            if !fitted.get() && window.with_winit_window(hwnd_of).flatten().and_then(vibeping::host::fit_to_work_area).is_some() {
                fitted.set(true);
            }
            EventResult::Propagate
        });
    }
    let ran = ui.run();
    app.finish(); // the run stops; the last changes are written, within a bound (a stuck share loses them)
    app.stop_prefs(); // then nothing more is written, the writers' retry included
    ran
}

/// Live checks only: with VIBEPING_DEV_PROBE set, `main` writes the
/// app's data folders, one a line on stdout, and ends (exit 0) right after the dev home, before
/// any of them is used and before any window. Else it hands back the value it was given,
/// unchanged, and `main` goes on with it (`let paths = dev_probe(paths);`), so the folders the
/// probe names are the ones `main` uses. tests/pe.rs asks this before it starts the exe for real
/// (`run_exe`): every folder must be inside the scratch dev home it gave, so an override that is
/// gone, compiled out or too late fails there, by what the exe does.
#[cfg(feature = "dev-hooks")]
fn dev_probe(paths: vibeping::host::Paths) -> vibeping::host::Paths {
    use std::io::Write;
    if std::env::var_os("VIBEPING_DEV_PROBE").is_some() {
        let mut out = std::io::stdout().lock();
        for f in [&paths.config, &paths.local_data] {
            let _ = writeln!(out, "{}", f.display());
        }
        let _ = out.flush();
        std::process::exit(0);
    }
    paths
}
