# Aura

A vim-like Matrix client for [Omarchy](https://omarchy.org). The daemon owns the
session — sync, end-to-end encryption, notifications — and a modal terminal UI
talks to it over a local socket. A small bar widget shows rooms and unread
counts in the Omarchy shell.

![Aura's terminal UI, showing the room list and a timeline](docs/screenshot.png)

## Status

**0.1.0 — alpha.** Linux only, and only tested on Omarchy. There is no macOS or
Windows support. The TUI, E2EE and key backup work, but the recovery flow has not
been validated against a live cross-signed account yet; treat it as experimental.

## Install

Requires Rust 1.96 or newer. Aura links against SQLite and a TLS provider, so the
build needs a C compiler and `cmake` (the same toolchain Omarchy already ships).

```sh
cargo install aura-matrix aura-matrix-tui aura-matrix-daemon
```

This installs three binaries in `~/.cargo/bin`:

- `aura` — the command line and the way into the TUI.
- `aura-tui` — the terminal UI itself.
- `aura-daemon` — the process that holds the session and the socket.

`aura` starts the daemon for you; you rarely launch the other two by hand.

### Omarchy bar widget

`omarchy/aura.matrix/` is a bar widget for the Omarchy shell. Copy it into your
Omarchy configuration and enable it the same way as any other widget.

## Use

```sh
aura                 # open the TUI, starting the daemon first
aura login           # log in from this terminal (password is never stored)
aura logout
aura doctor          # configuration, paths, whether the session is usable
aura status          # the daemon's status.json
aura open <room_id>  # ask the daemon to open a room (used by notifications)
aura preview         # browse the layout on fixture data, no account needed
```

Inside the TUI the mode indicator tells you where you are. `i` composes, `/`
searches, `:` opens the command prompt, `j`/`k` move between rooms, `?` lists the
keys, and `q` quits.

Two commands are worth knowing:

- `:theme` opens a theme picker. Aura ships two built-in themes, **burnt-orange**
  (dark) and **terracotta** (light), and can also follow the active Omarchy theme.
  `:theme burnt-orange` pins one directly.
- `:recovery` manages key backup: `:recovery status`, `:recovery enable` (shows a
  one-time recovery key), and `:recovery recover <key>`.

## Configuration

Everything has a default, so the file is optional. It lives at
`~/.config/aura/config.toml`:

```toml
# "auto" follows the Omarchy theme and falls back to a built-in one.
theme = "auto"
```

The daemon keeps its state under `~/.local/state/aura`: the encrypted store, the
session, `status.json`, and `daemon.log`. The session file is written mode `0600`.

## Security

- The Matrix access token lives only in `~/.local/state/aura/session.json`, mode
  `0600`, never in a log.
- Passwords are read without echo and are never written to disk.
- The recovery key is shown once and never stored — not in `status.json`, not in
  the logs. The daemon passes it through and forgets it.

## Building from source

```sh
git clone https://github.com/Nawal-alao/aura
cd aura
cargo build --release
```

## License

Apache-2.0. See [LICENSE](LICENSE).
