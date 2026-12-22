# Aura

<p align="center">
  <img src="https://raw.githubusercontent.com/Nawal-alao/aura/main/assets/aura.png" alt="Aura emblem" width="220">
</p>

A vim-like Matrix client for [Omarchy](https://omarchy.org). The daemon owns the
session — sync, end-to-end encryption, notifications — and a modal terminal UI
talks to it over a local socket. It works against any Matrix homeserver; a small
bar widget shows rooms and unread counts in the Omarchy shell.

![Aura's main view: room list, a timeline with an inline image, and the room info pane](https://raw.githubusercontent.com/Nawal-alao/aura/main/docs/timeline.png)
![Aura's startup splash while the first sync fetches rooms](https://raw.githubusercontent.com/Nawal-alao/aura/main/docs/screenshot.png)

The timeline screenshot shows xkcd #3310, *Rejected Space Mission Profiles*, by
Randall Munroe — [xkcd.com/3310](https://xkcd.com/3310), used under
[CC BY-NC 2.5](https://creativecommons.org/licenses/by-nc/2.5/).

**Full manual:** [docs/](docs/README.md) — installation, usage, configuration,
architecture, how it works, security, development and troubleshooting.

## Quick start

```sh
cargo install aura-matrix aura-matrix-tui aura-matrix-daemon
aura login
aura
```

## Status

**0.1.0 — alpha.** Linux only, and only tested on Omarchy. There is no macOS or
Windows support. The TUI, E2EE, key backup and cross-signing work, and device
verification uses SAS (emoji). See [Known limitations](#known-limitations) for
what does not.

## Known limitations

- A message that arrives before its room key is not re-delivered once the key
  lands, so it stays on the "message could not be decrypted" line until the room
  is reloaded.

## Install

Requires Rust 1.96 or newer. Aura links against SQLite and a TLS provider, so the
build needs a C compiler and `cmake`.

```sh
cargo install aura-matrix aura-matrix-tui aura-matrix-daemon
```

This installs three binaries in `~/.cargo/bin`:

- `aura` — the command line and the way into the TUI.
- `aura-tui` — the terminal UI itself.
- `aura-daemon` — the process that holds the session and the socket.

`aura` starts the daemon for you; you rarely launch the other two by hand.

### Omarchy bar widget

`omarchy/aura.matrix/` is a bar widget for the Omarchy shell. It lives in this
repository (a `cargo install` does not place it); clone the repo and run
`aura omarchy install --path "$PWD"`. It links the widget and theme hook, enables
the widget and puts it on the bar. See
[Installation](docs/installation.md#the-omarchy-bar-widget).

### Desktop launcher

Aura also shows up in the Omarchy app launcher (`Super+Space`) as a normal app,
like any other TUI: `aura omarchy install` creates the launcher with the emblem
in `assets/aura.png` as its icon. Clicking it opens Aura in a terminal window.
To install just the launcher by hand:

```sh
omarchy tui install Aura aura float "$PWD/assets/aura.png"
```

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
searches, `:` opens the command prompt, `j`/`k` move between rooms, `?` opens the
command palette, and `q` quits. `S` browses a space's rooms (there `Enter`
previews a room and `J` joins the one on screen), `A` toggles the room info pane,
`space` folds a space, and `gx` opens the link under the cursor (`gy` copies it).

A few commands are worth knowing:

- `:theme` opens a theme picker. Aura ships six built-in palettes — **Catppuccin
  Mocha** (the default), **Tokyo Night**, **Gruvbox Dark**, **Nord**,
  **Hackerman** and **Catppuccin Latte** — and can also follow the active
  Omarchy theme. `:theme nord` pins one directly.
- `:recovery` manages key backup: `:recovery status`, `:recovery enable` (shows a
  one-time recovery key), and `:recovery recover <key>`.
- `:bootstrap` finishes the cross-signing setup. The daemon asks for your
  password when the homeserver wants one, passes it through and forgets it.
- `:identity reset` regenerates the cross-signing identity (requires your
  password), and `:verify`, `:accept`, `:confirm` and `:cancel` drive device
  verification.

## Configuration

Everything has a default, so the file is optional. It lives at
`~/.config/aura/config.toml`:

```toml
# "auto" follows the Omarchy theme and falls back to a built-in one.
theme = "auto"

# Draw the body panels (room list, timeline, room info) without borders.
frameless = false

# Show a link's destination domain beside its label, and pick the opener.
link_domain_hint = true
link_opener = "xdg-open"

# Animate the join spinner; turn off on a slow link or a low-power machine.
animations = true

# Show the ASCII welcome banner on a fresh login's first sync.
sync_banner = true
```

The daemon keeps its state under `~/.local/state/aura`: the encrypted store, the
session, `status.json`, and `daemon.log`. The directory is created mode `0700`,
and the `session.json` holding the access token is mode `0600`.

## Security

- The Matrix access token lives only in `~/.local/state/aura/session.json`, mode
  `0600`, never in a log.
- The state directory and the media cache are mode `0700`, the sqlite store
  (device keys and message history) and the local socket are mode `0600`, so no
  other local user can read the session or connect to the daemon.
- Passwords are read without echo and are never written to disk. The
  cross-signing bootstrap passes your password to the homeserver for the one
  request that needs it, then drops it.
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
