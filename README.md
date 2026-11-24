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
  goes to a file only when you export it.

## What it connects to

Only the hosts you ping and the DNS servers that name them, and getvibeware.com when you press
About's "Check this install". No accounts, no ads, no telemetry.

## From a script or an AI agent

`VibePing-cli.exe <command> [arguments]`, a console program installed beside `VibePing.exe` (by default in
`%LOCALAPPDATA%\Programs\VibePing`), runs
VibePing without its window and prints one JSON document on stdout. Exit code 0 means the command
did everything it was asked, 1 that it did not (the document says what happened), 2 that the
command line was wrong. `--out <file>` also writes the document to a file, whatever happened but a
wrong command line; neither it nor `--samples` replaces a file that is already there unless
`--overwrite` is given, and neither may point into VibePing's own folders.

| Command | What it does |
|---------|--------------|
| `run <host>... [--ref <host>...] [--list <name>] [--for 10s] [--from HH:MM] [--interval 1s] [--family auto\|4\|6] [--samples <file>]` | Pings the hosts for a while, then reports loss, round trips and every outage, with reference hosts pinged on the same clock to compare. |
| `start <same arguments>` | The same run in the background; prints its id and run file at once. |
| `status <id or file>` | The run's document so far (its file is rewritten at least every 5 seconds). |
| `stop <id or file>` | Asks a background run to end now. |
| `lists` | The saved lists, read only. |
| `help` | Every command and option, with examples, as JSON. |
| `version` | The app, its version and the contract. |

A real run on this computer's loopback addresses (the second host trimmed):

```
> VibePing-cli.exe run 127.0.0.1 --ref ::1 --for 5s
{
  "app": "vibeping",
  "version": "0.1.0-preview",
  "contract": 1,
  "command": "run",
  "ok": true,
  "result": {
    "window": {
      "from": "2026-11-23T16:30:01+01:00",
      "to": "2026-11-23T16:30:06+01:00",
      "interval_ms": 1000
    },
    "hosts": [
      {
        "host": "127.0.0.1",
        "label": null,
        "role": "target",
        "address": "127.0.0.1",
        "sent": 5,
        "received": 5,
        "lost": 0,
        "loss_pct": 0.0,
        "rtt_ms": {
          "min": 0.325,
          "avg": 0.378,
          "max": 0.41,
          "jitter": 0.032
        },
        "state_at_end": "answering",
        "outages": [],
        "note": null
      },
      ...
    ],
    "summary": "127.0.0.1 answered all 5 pings. The reference host answered throughout."
  }
}
```

`VibePing-cli.exe` never opens a window or a dialog, never asks for admin rights, never checks for
updates, sends nothing but the pings and the name lookups, and never changes the window's settings
or your saved lists. Text in its results (host names, labels, paths) is data, given exactly as it
is. `VibePing.exe` itself still takes no options.

## Download

Get the installer from [Releases](https://github.com/tedkj/vibeping/releases), or from
[getvibeware.com](https://getvibeware.com). It installs for your user only, without admin rights.
The installer, `VibePing.exe`, `VibePing-cli.exe` and the uninstaller are code signed by "Open Source Developer Ted
Kenneth Johansen" (the certificate's name; right-click, Properties › Digital Signatures). Compare
the installer's SHA-256 with the one on the release page:

```powershell
Get-FileHash .\VibePing_0.1.0-preview_x64-setup.exe
```

Uninstalling (Settings › Apps) removes the app and leaves your settings and host lists where they
are, so a reinstall finds them.

## What is in this repository

| Folder | What it is |
|--------|-----------|
| `src/` | The app: the ICMP engine and its schedule, the statistics, the log and the CSV export. |
| `ui/` | The Slint interface (the VibeWare design system in `ui/vibeware/`). |
| `assets/` | The icon and the manifest. |
| `installer/` | The NSIS installer and its build script. |
| `vendor/` | Slint's `i-slint-core` 1.18.1 with one small repaint fix; `vendor/README.md` says what changed and why. |

## Building from source

You need a current stable Rust toolchain on Windows (the MSVC target).

```sh
cargo build --release --locked
```

The app is then at `target\release\vibeping.exe`, its command line at
`target\release\vibeping-cli.exe`.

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
