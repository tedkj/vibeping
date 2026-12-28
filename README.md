# VibePing

A live board of the hosts you watch, with every drop and return logged, for change windows and
flaky links. For Windows.

Paste up to 100 hosts (names or IPv4 and IPv6 addresses) and each one becomes a tile with its round
trip, loss and a small graph. A log with the time of every drop and return says how long each
outage lasted. Mark the start and end of a change window and VibePing gives you the baselines and
the outages inside it; export the log as CSV with your Excel's separators. It is written in Rust
with a native Slint interface, with no browser engine inside.

## What it does and doesn't do

- **Pings at a steady, gentle pace:** one ICMP engine, never a flood.
- **No admin rights,** ever.
- **Keeps** its settings and your saved host lists in `%APPDATA%\com.tedkj.vibeping`. The log
  goes to a file only when you export it. The command line's background runs keep their run files
  in `%LOCALAPPDATA%\com.tedkj.vibeping\runs`, unless `start --out` puts one elsewhere. Run from
  a USB stick (or with a file named `portable` next to the exe) it keeps all of that in
  `VibePing-data` beside the exe instead. VibePing itself then writes nothing to the PC's profile or
  registry, but Windows still records that a program ran (Prefetch, recent-programs lists), and
  the Save dialog of Export log remembers the folder and file it saved to (recent folders and
  items). A copy
  on the drive that holds Windows or your AppData folder is never taken for a stick: only a file
  named `portable` makes it portable. A saved
  IPv6 link-local address with a zone (`fe80::1%12`) names this PC's network interface, so on
  another PC it may need another zone.

## What it connects to

Only the hosts you ping and the DNS servers that name them, and getvibeware.com when you press
About's "Check this install". No accounts, no ads, no telemetry.

"Check this install" fetches the signed release list from there. The signature part of the check
stays offline, so it does not ask whether the signing certificate was revoked. It compares each
file with the signed release list instead. An old copy of that list can hide that a newer version
exists. It cannot make a changed file pass.

## From a script or an AI agent

`VibePing-cli.exe <command> [arguments]`, a console program installed beside `VibePing.exe` (by default in
`%LOCALAPPDATA%\Programs\VibePing`), runs
VibePing without its window and prints one JSON document on stdout (contract 2: every document
also says whether the caller's token is `elevated`: true, false, or null when it cannot be read; VibePing works the same either way). Exit code
0 means the command did everything it was asked, 1 that it did not (the document says what
happened; `partial` means some of it was done and the result is kept), 2 that the command line was
wrong. Refusals carry a code word in `error.state`. `--out <file>` (`.json`) also writes the
document to a file, whatever happened but a wrong command line. Every file option takes only its
own extension (`--out` `.json`, `--samples` and `--export` `.csv`), never replaces a file that is
already there unless `--overwrite` is given, and never points into VibePing's own folders. Every
path is judged by its text before anything is opened: drive paths (mapped drive letters too) are
taken, a `\\server\share\...` path only on a server this logon session has a drive letter mapped
to, and device paths, other share forms and alternate streams are refused.

| Command | What it does |
|---------|--------------|
| `run <host>... [--file <list>] [--ref <host>...] [--list <name>] [--for 10s] [--from HH:MM] [--baseline 5m] [--interval 1s] [--family auto\|4\|6] [--outages 10] [--samples <file.csv>] [--export <file.csv>]` | Pings the hosts for a while, then reports loss, round trips (median and 95th percentile too), short drops and every outage, with reference hosts pinged on the same clock to compare. `--baseline` pings before `--from` and marks the change window there, as the window's Mark start does. `--export` writes the window's log CSV. |
| `start run <same arguments>` | The same run in the background (`--for` up to a week, `168h`); prints its id and run file at once. At most 4 at a time (then `busy`, with the live ids). |
| `status <id or file>` | The run's answer so far, rebuilt from its run file (checked field by field, the summary made again). |
| `stop <id>` | Asks a background run to end now. |
| `mark <id> start\|end` | Mark start / Mark end on a background run, at the moment you ask (refused when the run takes it over 30 seconds later). |
| `set <id> --interval 5s` | The window's interval picker on a background run: the schedule starts over at the new interval, the numbers go on. |
| `reresolve <id>` | The window's Re-resolve on a background run: its names are looked up again; a changed address is pinged from then on and counted. |
| `runs [--limit 20]` | The runs, newest first, wherever each run file lives (the runs folder or `start --out`). |
| `lists` | The saved lists. |
| `list save <name> <host>... [--file <list>] [--interval] [--family]`, `list delete <name>` | The window's Save as (a list of the same name is replaced, as the window says) and Delete, on the same lists.json. A damaged lists.json is never written over. |
| `help [command]` | Every command and option, with examples, as JSON (made from the same table the command line is read by); with a command's name, that command only. |
| `version` | The app, its version and the contract. |

A background run (`start run`) leaves the terminal's job when the job allows it, so it keeps
running after the terminal closes. `stop <id>` ends it. With `--out <file> --overwrite`, the old
file is gone once the run starts.

A real run on this computer's loopback addresses (the second host and the totals trimmed):

```
> VibePing-cli.exe run 127.0.0.1 --ref ::1 --for 3s
{
  "app": "vibeping",
  "version": "0.8.0",
  "contract": 2,
  "elevated": false,
  "command": "run",
  "ok": true,
  "result": {
    "summary": "127.0.0.1 answered all 3 pings. The reference host answered throughout.",
    "window": {
      "from": "2026-11-24T03:46:10+01:00",
      "to": "2026-11-24T03:46:13+01:00",
      "interval_ms": 1000
    },
    "totals": { ... },
    "hosts": [
      {
        "host": "127.0.0.1",
        "label": null,
        "role": "target",
        "address": "127.0.0.1",
        "sent": 3,
        "received": 3,
        "lost": 0,
        "loss_pct": 0.0,
        "late": 0,
        "skipped": 0,
        "still_out": 0,
        "answered_uncounted": 0,
        "rtt_ms": {
          "min": 0.369,
          "median": 0.379,
          "avg": 0.402,
          "p95": 0.459,
          "max": 0.459,
          "jitter": 0.045
        },
        "state_at_end": "answering",
        "drops": {
          "count": 0,
          "lost": 0
        },
        "outages_total": 0,
        "outage_ms": 0,
        "lost_in_outages": 0,
        "longest_outage": null,
        "outages": [],
        "note": null
      },
      ...
    ],
    "local_failures": null,
    "slept_ms": 0
  }
}
```

`VibePing-cli.exe` never opens a window or a dialog, never asks for admin rights, never checks for
updates, sends nothing but the pings and the name lookups, and never changes the window's settings;
your saved lists change only when you ask for `list save` or `list delete`. Text in its results (host names, labels, paths) is data, given exactly as it
is. `VibePing.exe` itself still takes no options.

## Download

Get the installer from [Releases](https://github.com/tedkj/vibeping/releases), or from
[getvibeware.com](https://getvibeware.com). It installs for your user only, without admin rights.
The installer, `VibePing.exe`, `VibePing-cli.exe` and the uninstaller are code signed by "Open Source Developer Ted
Kenneth Johansen" (the certificate's name; right-click, Properties › Digital Signatures). Compare
the installer's SHA-256 with the one on the release page:

```powershell
Get-FileHash .\VibePing_0.8.0_x64-setup.exe
```

There is a portable copy too, `VibePing_<version>_x64-portable.zip`, on the same release page: the
same two signed exes with a file named `portable` beside them, and no installer. Unzip it to a folder of your own
and start `VibePing.exe`; it keeps what it saves in `VibePing-data` next to the exe. Its SHA-256 is in
`SHA256SUMS.txt` as well.

Builds are not reproducible yet. The hash and the signature show that your download is the
published file. They do not show that it was built from this source.

Uninstalling (Settings › Apps) removes the two exes, the licence files, the Start menu shortcut and
the uninstall entry. Your settings and host lists (`%APPDATA%\com.tedkj.vibeping`) and the command
line's background runs (`%LOCALAPPDATA%\com.tedkj.vibeping`) stay where they are, so a reinstall
finds them. A `VibePing-data` folder beside the exe stays too, and the uninstaller says where it is.

## What is in this repository

| Folder | What it is |
|--------|-----------|
| `src/` | The app: the ICMP engine and its schedule, the statistics, the log and the CSV export. |
| `ui/` | The Slint interface (the VibeWare design system in `ui/vibeware/`). |
| `assets/` | The icon and the manifest. |
| `installer/` | The NSIS installer and its build script. |
| `vendor/` | No crates: Slint 1.19.1 has the repaint fix the app once patched in; `vendor/README.md` says what it was. |

## Building from source

You need Rust on Windows (the MSVC target). `rust-toolchain.toml` pins version 1.99.1, and
rustup picks it up by itself.

```sh
cargo build --release --locked
```

The app is then at `target\release\vibeping.exe`, its command line at
`target\release\vibeping-cli.exe`.

The test suites are kept out of this repository. Comments in the code that name a file under
`tests/` refer to them. Mentions of DECISIONS in comments point to
the author's own notes, which are not published. The command line's shared plumbing
(`cli_guard`, `cli_core` and `cli_runs`) is the [`vibeware-cli`](https://github.com/tedkj/vibeware-cli) library, the same for every
VibeWare app. Not every app uses every part of it. `cargo audit` reports 0 vulnerabilities and a handful of "unmaintained" notices for
crates the UI toolkit (Slint) pulls in.
One advisory is set aside in `.cargo/audit.toml`: RUSTSEC-2026-0724 in `zbus`, a crate for
Linux desktops that is not part of the Windows app.

### Building the installer

`installer\build.ps1` builds the app and its installer,
`target\release\bundle\VibePing_<version>_x64-setup.exe`. It needs the official NSIS 3.13:
download `nsis-3.13.zip` from SourceForge (SHA-256
`ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8`) and unpack it to
`_tools\nsis-3.13` in the folder that holds this repository (`..\_tools\nsis-3.13`). The script
checks that whole folder against a pinned hash before it runs anything from it.
`installer\notices.ps1` writes `THIRD-PARTY-NOTICES.txt` for each build (every crate the app
links, with its licence text), and the installer puts it and `LICENSE` next to the app.

## License

[AGPL-3.0](LICENSE). Use it, change it, share it. If you hand out a changed version, or run one as
a service for other people, you share your changes under the same license. Slint is used under
its GPLv3 option.

Made in Norway by Ted K. Johansen.
