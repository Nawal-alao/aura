# Development

## Repository layout

```
crates/
  aura-core/       shared types, config, IPC framing (no Matrix, no TUI)
  aura-daemon/     session, store, sync, crypto, notifications, socket
  aura-tui/        the ratatui client
  aura-theme/      built-in palettes and the Omarchy theme watcher
  aura-cli/        the `aura` binary
omarchy/
  aura.matrix/     the bar plugin (QML) and its theme-set hook
docs/              this manual
scripts/
  render-preview.py  preview renderer used while iterating on the UI
```

Within the daemon the modules are split by concern: `main.rs` (supervisor),
`session.rs`, `instance.rs` (the lock), `sync.rs`, `rooms.rs`, `messages.rs`,
`notify.rs`, `verification.rs`, and `server/` (the socket server plus one module
per command family: `cross_signing.rs`, `verify.rs`, `recovery.rs`, `media.rs`,
`room_ops.rs`, `history.rs`, `messaging.rs`).

## Building

```sh
cargo build           # debug, opt-level 1 for our crates, 2 for deps
cargo build --release # thin LTO, one codegen unit, stripped
```

`.cargo/config.toml` points the final binary link at `clang` with `mold`, which
links in tens of milliseconds — the difference between "fix one type and wait"
and a tight edit-clippy-fix loop. It is not required; a plain `cargo build` works
without `mold` if you do not use that config.

Profile settings worth knowing:

- `dev` uses `opt-level = 1` with `debug = "line-tables-only"`; dependencies
  build at `opt-level = 2`. `matrix-sdk` and `ratatui` pull deep trees, so a
  light debug profile keeps the edit/run loop usable.
- `release` uses `lto = "thin"`, `codegen-units = 1`, `strip = true`.

## Testing

The project's tests are the workspace's own unit tests. There is also a small,
optional harness for the Omarchy widget under `omarchy/aura.matrix/tests/`
(Node for the model logic, Quickshell for a runtime probe); it is not run by CI.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```

Both run in CI on `ubuntu-latest` with `clang`, `mold` and `cmake` installed (the
C deps that `matrix-sdk`'s bundled SQLite and the TLS provider need).

### What the tests pin

- The **wire protocol**: `aura-core/src/state.rs` writes out the exact JSON of
  the load-bearing events (`mark-read`, the join's three states, the space
  hierarchy, the room preview, snapshot, undecryptable messages). A rename that
  would silently strand a spinner or drop a tree fails the build.
- **Framing**: `ipc.rs` round-trips values and asserts one value per line.
- **Config**: missing/empty files yield defaults, unknown keys are rejected,
  negative timeouts are clamped, typos in the reply keys fall back, and theme
  saving leaves other keys alone.
- **Keymap**: the vim keys people expect, the `-`/`+` resize pair, the
  `l`-vs-`L` regression, modified/named key parsing, and that a broken file is
  reported rather than silently ignored.
- **Sync**: focus/read-receipt semantics, dirty-room tracking, backoff-relevant
  state, and that a slow client loses old messages rather than new ones.

UI code is written so the draw functions are pure and the effects are data
(`Effect`), which is what makes the model testable without a terminal.

### Previewing the UI

```sh
aura preview              # layout on fixture data; a running daemon takes over
aura preview --no-follow  # keep the fixture for the whole session
```

`aura-tui --preview` renders the whole layout with no account. `scripts/render-preview.py`
is the renderer used to iterate on the UI without a live session.

## CI

`.github/workflows/ci.yml` runs on every push to `main` and every pull request:

1. install `clang`, `mold`, `cmake`
2. `cargo clippy --workspace --all-targets`
3. `cargo test --workspace`

Clippy is a gate, not a suggestion.

## Conventions

- **No comments unless they earn their place.** The codebase uses comments to
  explain *why* a choice was made (a race, a deadlock, a wire-format trap), not
  *what* the line does. When you add one, make it a reason.
- **The contract lives in `aura-core`.** New command: one `Command` variant, one
  match arm in the daemon, one `Effect` in the TUI. Do not let `matrix-sdk` leak
  into the TUI or `ratatui` into the daemon.
- **Every added `Status`/`Snapshot`/`RoomSummary` field carries
  `#[serde(default)]`**, so an older file or socket still parses. There are tests
  for a room written before spaces existed for exactly this reason.
- **Wire spellings are pinned by tests.** If you rename a command or event,
  update the exact-JSON tests in `state.rs`.
- **Sanitise on load.** A config value that would misbehave goes through
  `Config::sanitised`; do not validate at each call site.
- **Draw code has no side effects.** Side effects are returned as `Effect` and
  performed by the outer loop, so the model stays testable.
- **The supervisor is the only writer of the session slot.** Session changes go
  through `SessionChange`, never through a connection task.

## Adding a new `:` command

1. Add the `Command` variant in `aura-core/src/state.rs` (with a doc comment
   explaining the choice).
2. Handle it in the daemon's dispatch (`server/mod.rs`) and, if it needs one, add
   a module under `server/`.
3. Add the `Effect` and the `:` verb in the TUI (`ui/model.rs`'s command match and
   `autocomplete.rs`'s `COMMANDS` table).
4. Add a wire-format test in `state.rs`.
5. Run `cargo clippy --workspace --all-targets` and `cargo test --workspace`.
