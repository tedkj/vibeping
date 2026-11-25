// VibePing-cli.exe: VibePing's command line for scripts and AI agents (src/cli.rs). A console
// program beside the window's exe, so every shell waits for it and reads its stdout; it never
// makes a window.

fn main() {
    // DLL hardening, first of all, as in the window's exe (VibeLink LINK-1): every DLL loaded from
    // here on comes from System32, never from the exe's own folder. The static imports are
    // covered by the link flag /DEPENDENTLOADFLAG:0x800 (build.rs).
    // SAFETY: a process-wide setting with a valid flag; nothing has been loaded by name yet.
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    // No Windows "No Disk" box (review fix-popup, RX1), and no crash dialog either: a script or
    // an agent must never be left waiting on a box nobody sees. tests/pe.rs checks this block
    // comes next.
    // SAFETY: a process-wide setting with valid flags, the bits already set kept.
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode};
        SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    // The command, its document on stdout, its exit code (tests/pe.rs checks this is all); the
    // services are built inside the command line's run, after its panic hook is in place.
    std::process::exit(vibeping::cli::run(std::env::args_os().skip(1).collect(), || vibeping::cli::Services::system(folders())));
}

/// The app's folders, the window's own, fetched without Windows checking that they are there
/// (`host::paths_unverified`: a profile redirected to a share is never contacted; the command line
/// judges the text before anything opens it).
fn folders() -> vibeping::host::Paths {
    #[allow(unused_mut)]
    let mut paths = vibeping::host::paths_unverified();
    // Live checks only: the app's folders in a place of the developer's choosing, as the
    // window's exe takes them, so nothing touches the real profile. Never in a shipped build.
    #[cfg(feature = "dev-hooks")]
    if let Some(home) = std::env::var_os("VIBEPING_DEV_HOME").map(std::path::PathBuf::from) {
        paths = vibeping::host::Paths { config: home.join("config"), local_data: home.join("local") };
    }
    paths
}
