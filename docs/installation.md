# Installation

## Requirements

- **Linux only.** Aura is developed and tested on Omarchy; there is no macOS or
  Windows support.
- **Rust 1.96 or newer** (edition 2024).
- A **C compiler**, **`cmake`** and **`clang`**, because Aura links against
  SQLite and a TLS provider, both of which build C code.
- **`lld`** if you use the repository's `.cargo/config.toml`; CI installs
  `clang`, `lld` and `cmake`. A plain `cargo build` works without `lld` if you
  do not use that config.

Aura links against SQLite and a TLS provider, so the build needs a C compiler
and `cmake`; CI installs `clang`, `lld` and `cmake`. On Omarchy, `base-devel`
carries the compiler, and the rest come from the official repositories.

The `aura-matrix-*` crates on crates.io ship the three Rust binaries only. The
Omarchy bar widget and the theme hook are not published there: they live in this
repository under `omarchy/` and are installed from a clone (see below).

## Installing from crates.io

```sh
cargo install aura-matrix aura-matrix-tui aura-matrix-daemon
```

Three binaries land in `~/.cargo/bin`:

- `aura` — the command line and the front door into the TUI.
- `aura-tui` — the terminal UI itself.
- `aura-daemon` — the process that holds the session and the socket.

`aura` starts the daemon for you and replaces itself with the TUI, so you rarely
launch the other two by hand. `aura` locates `aura-tui` and `aura-daemon` next to
itself first, then on `PATH`, so a fresh build is preferred over an older one.

## Building from source

```sh
git clone https://github.com/Nawal-alao/aura
cd aura
cargo build --release
```

The release binaries are in `target/release/`. Copy or link all three
(`aura`, `aura-tui`, `aura-daemon`) into the same directory on your `PATH`; they
must sit together or `aura` will not find its siblings unless they are also on
`PATH`.

## First run

```sh
aura
```

Bare `aura` starts the daemon if none is running and opens the TUI. On a machine
with no saved session it opens on the login screen (`aura` passes `--login` when
the session file is absent), so a fresh install never lands on an empty room list.

You can also log in from the terminal:

```sh
aura login --user @you:matrix.org
```

The password is read without echo and never written to disk. See
[Security](security.md) for exactly what is stored where.

## The Omarchy bar widget

`omarchy/aura.matrix/` is a bar plugin for the Omarchy shell. It reads the
daemon's `status.json` and writes a single `open` command to the daemon's socket.
It is not part of the crates.io install: clone the repository first (see
[Building from source](#building-from-source)), then let the CLI do the whole
integration in one command:

```sh
aura omarchy install --path "$PWD"
```

That symlinks the plugin (so it follows edits in the working copy), installs the
theme hook below, rescans Omarchy's plugin registry, enables `aura.matrix`, and
puts it in the bar's right section. It is idempotent; `--force` replaces an
existing entry pointing elsewhere, and `--no-bar` stops before enabling/placing
the widget if you arrange the bar yourself. `aura omarchy status` reports what is
installed. The equivalent manual symlinks are:

```sh
ln -s "$PWD/omarchy/aura.matrix" ~/.config/omarchy/plugins/aura.matrix
```

The widget shows an always-present bar glyph, a count badge when anything is
unread (using the bar's urgent colour when a mention is involved), and a popup
room list navigable with `j`/`k`/arrows, `g`/`G` to jump and `r` to refresh.

Its `README` covers settings and the test suite: see
[`omarchy/aura.matrix/README.md`](../omarchy/aura.matrix/README.md).

### Theme hook

`aura-tui` recolours itself when the Omarchy theme changes, but
`omarchy-theme-set` replaces `current/theme` with `rm -rf` + `mv`, which races the
inotify watcher. `aura omarchy install` also installs this fallback hook so the
watcher always sees a write event, even when a theme is set while no `aura-tui`
is running. The manual equivalent is:

```sh
mkdir -p ~/.config/omarchy/hooks/theme-set.d
ln -s "$PWD/omarchy/aura.matrix/aura.hook" \
      ~/.config/omarchy/hooks/theme-set.d/aura.hook
```

The hook is idempotent: it `touch`es `current/theme.name`, the stable file the
watcher filters on, so running it against an unchanged theme does nothing.

## Where things live

Aura follows the XDG base directories, each falling back to the usual `$HOME`
location.

| Path | Contents |
| --- | --- |
| `$XDG_CONFIG_HOME/aura/config.toml` | User configuration. Optional; every field has a default. |
| `$XDG_CONFIG_HOME/aura/keymap.toml` | User key bindings, layered over the defaults. Optional. |
| `$XDG_STATE_HOME/aura/store.db` | The `matrix-sdk` SQLite store and Olm machine state (owner-only). |
| `$XDG_STATE_HOME/aura/session.json` | The login tokens, mode `0600`. |
| `$XDG_STATE_HOME/aura/status.json` | The published status the bar widget polls. |
| `$XDG_STATE_HOME/aura/daemon.log` | The daemon's log, written when `aura` spawns it. |
| `$XDG_RUNTIME_DIR/aura.sock` | The Unix socket clients connect to, mode `0600`. |
| `$XDG_RUNTIME_DIR/aura.lock` | The single-instance lock, held by the daemon, mode `0600`. |
| `$XDG_CACHE_HOME/aura/media/` | Downloaded (and decrypted) attachments, for inline images and the configured `media_opener`. Created mode `0700`. |

Without `$XDG_RUNTIME_DIR` the socket and lock fall back to a private `run/`
directory beside the state (`$XDG_STATE_HOME/aura/run/`), created mode `0700`,
rather than a predictable name in `/tmp`. The state directory itself is created
mode `0700`.

`XDG_STATE_HOME` is already the state directory; Aura appends only `aura`, never
`.local/state` again. On a machine without `XDG_STATE_HOME` it uses
`~/.local/state/aura`.
