# Architecture

## The crates

The workspace has five crates. The package names on crates.io all carry an
`aura-matrix` prefix; the library/binary names drop it.

| Crate | Package | Kind | Role |
| --- | --- | --- | --- |
| `aura-core` | `aura-matrix-core` | lib | The shared contract: types, config, IPC framing. No Matrix, no TUI. |
| `aura-daemon` | `aura-matrix-daemon` | lib + bin | Owns the session, the store, sync, crypto, notifications, the socket. |
| `aura-tui` | `aura-matrix-tui` | bin | The `ratatui` client. Holds no token. |
| `aura-theme` | `aura-matrix-theme` | lib | Themes and the Omarchy theme watcher. |
| `aura-cli` | `aura-matrix` | bin (`aura`) | Front door: start the daemon, log in, doctor, the bar's `open`. |

The split is deliberate. `aura-core` depends on neither `matrix-sdk` nor
`ratatui`, so the wire protocol is not rebuilt on every UI or SDK change. Adding
a command is one enum variant in `aura-core`, one match arm in the daemon, and
one Effect in the TUI — three small, independent edits.

## The process model

```
          ┌──────────────┐        status.json (poll)      ┌─────────────────┐
          │  bar widget  │◄────────────────────────────── │                 │
          │  (QML)       │──── open <room> ──────────────►│                 │
          └──────────────┘        (socket)                │                 │
                                                          │  aura-daemon    │
          ┌──────────────┐     Command ─► / Event ◄─      │  (one process)  │
          │  aura-tui    │◄───────────────────────────────│                 │
          │  (any number)│        Unix socket             │  matrix-sdk     │
          └──────────────┘                                │  sqlite store   │
                 ▲                                        │  Olm machine    │
                 │ exec                                   └────────┬────────┘
          ┌──────┴───────┐  spawn (if no lock)                     │
          │  aura (cli)  │─────────────────────────────────────────┘
          └──────────────┘
```

- **One daemon per machine**, enforced by an `flock` on `aura.lock` beside the
  socket. The lock is released by the kernel when the holder's file descriptor
  closes, so a crashed daemon leaves nothing to clean up and the next start just
  takes the lock.
- **Any number of TUIs**, each a thin client over the Unix socket. They can come
  and go without touching the session.
- **The bar widget** does not speak the socket protocol at all: it polls
  `status.json` (a plain JSON file the daemon rewrites in place) and writes a
  single `open <room>` command when a room is clicked.

`matrix-sdk` keeps the session, store and Olm machine in memory and does not
tolerate a second writer. That is the whole reason the daemon exists and outlives
any terminal.

### Why `aura` execs the TUI

`aura` is short-lived. It starts the daemon if needed, then `exec`s `aura-tui`,
replacing itself. The daemon is detached and keeps its own lifetime. `aura` finds
`aura-tui` and `aura-daemon` next to itself first, then on `PATH`.

## The IPC protocol

Newline-delimited JSON over `$XDG_RUNTIME_DIR/aura.sock` (or a private `run/`
directory beside the state when `XDG_RUNTIME_DIR` is unset).

- One JSON value per line, UTF-8, `\n`-terminated. Not length-prefixed: the
  volume is tiny, `split('\n')` is trivially correct, and a `cat`-able socket is
  easier to debug.
- `MAX_LINE` is **8 MiB** (8 × 1024 × 1024). Both sides size their buffers
  against the same constant; a limit only the writer knew would be no limit at
  all.
- Every write is flushed immediately — the daemon writes events as they happen
  and the TUI is blocked on a read, so an unflushed message would appear late.
- The framing lives in `aura-core::ipc` and is generic over `BufRead`/`Write`, so
  it is tested against an in-memory buffer.

### Commands

`Command` is a tagged enum: `{"cmd": "<kebab-case-name>", ...fields}`.

| Tag | Fields | Purpose |
| --- | --- | --- |
| `snapshot` | — | Ask for the full `Snapshot`. |
| `focus` | `room_id?`, `visible` | Report which room a TUI is showing; suppresses toasts. |
| `open` | `room_id` | Open a room (bar click, notification click). Broadcast. |
| `mark-read` | `room_id` | Mark a room read. |
| `send` | `room_id`, `body` | Send a plain-text message. |
| `leave` | `room_id` | Leave / hide a room. |
| `join` | `room_or_alias`, `via[]` | Join by alias or id. |
| `cancel-join` | `room_or_alias` | Stop acting on an in-flight join. |
| `relogin` | — | Start a login / re-auth flow. |
| `logout` | — | Forget the session and stop syncing. |
| `login` | `user`, `password`, `homeserver?` | Log in with credentials. |
| `resync` | — | Restart the sync loop. |
| `history` | `room_id`, `older?` | Load recent history (or page older). |
| `space-hierarchy` | `room_id` | Load a space's rooms. |
| `room-preview` | `room_id` | Describe a room not joined. |
| `react` | `room_id`, `target_event_id`, `key` | Annotate a message. |
| `redact` | `room_id`, `event_id` | Remove an event. |
| `edit` | `room_id`, `event_id`, `new_body` | Rewrite one of your messages. |
| `reply` | `room_id`, `target_event_id`, `body`, `thread?` | Reply (optionally in a thread). |
| `open-media` | `mxc_uri`, `file_name?`, `force` | Download and hand to `media_opener`; `force` skips the risky-type confirmation. |
| `fetch-media` | `mxc_uri`, `file_name?` | Download for inline display; answer is a path. |
| `start-verification` | `user_id` | Start device verification. |
| `accept-verification` | `user_id`, `transaction_id` | Accept an incoming request. |
| `cancel-verification` | `user_id`, `transaction_id` | Cancel a flow. |
| `confirm-verification` | `user_id`, `transaction_id` | Confirm the SAS match. |
| `recovery-status` | — | Report key backup / recovery state. |
| `recovery-enable` | `passphrase?` | Create a recovery key (and backup). |
| `recovery-recover` | `key` | Unlock secrets with a recovery key. |
| `bootstrap-cross-signing` | `password?` | Finish cross-signing setup. |
| `reset-identity` | `password` | Regenerate the cross-signing identity. |

### Events

`Event` is a tagged enum: `{"event": "<kebab-case-name>", ...fields}`.

| Tag | Purpose |
| --- | --- |
| `message` | A new timeline row. |
| `edit` | Rewrite of an existing row (replaces, does not append). |
| `status` | Counters changed (boxed `Status`). |
| `open-room` | Broadcast: land every client on a room. |
| `joining` / `joined` / `join-failed` | The three states of a join. |
| `snapshot` | Full state, sent on attach and in reply to `snapshot`. |
| `sync-error` | The sync loop stopped, and why. |
| `key-request` | A room key needs a user decision. |
| `verification-needed` | The server asks for cross-signing. |
| `heartbeat` | Keepalive; client should ask for a snapshot. |
| `reaction` | An annotation folded into the row it targets. |
| `verification-started` / `-emoji` / `-done` / `-cancelled` | SAS flow progress. |
| `history` / `history-failed` | A room's recent messages / a failure. |
| `history-page` / `history-page-failed` | Older messages and whether more exist / a retryable page-fetch failure. |
| `space-hierarchy` / `space-hierarchy-failed` | A space's rooms / a failure. |
| `room-preview` / `room-preview-failed` | A room description / a failure. |
| `media-ready` / `media-failed` | An attachment's path / a failure. |
| `media-needs-confirmation` | A risky attachment needs a `:yes` (redo with `force`). |
| `recovery-status` / `recovery-key` / `recovery-done` / `recovery-failed` | Recovery replies. |
| `cross-signing-done` / `cross-signing-failed` | Cross-signing replies. |

Every enum is `#[serde(rename_all = "kebab-case")]`, and the tests in
`state.rs` pin the exact wire spelling of the load-bearing events, so a rename
that would silently strand a spinner or drop a tree fails the build.

## The `Snapshot` and `Status`

`Snapshot` is what the TUI renders: a `Status`, the last-open `active_room`, and
a monotonic `revision` so a client can drop out-of-order updates.

`Status` is what the daemon publishes and what the bar polls:

- `revision` (bumped per write), `connected`, `user_id`
- `phase` (`connecting` / `syncing` / `live` / `error`) and `step` (the
  fine-grained first-sync step)
- `cached` (whether the store already had rooms at start)
- `client_attached`, `last_sync`, `totals`, `rooms[]`, `warnings[]`

`badge_count()` returns `max(mentions, unread)` — a mention is what should not be
missed, so it wins the badge. `recompute_totals()` sums the rooms so the badge can
never disagree with the list.

Every field that was added after the first release carries `#[serde(default)]`,
so a status file or socket from an older daemon still parses (an old room reads as
a flat, non-space row) instead of breaking the bar.

## `status.json`, and why it is written in place

The daemon writes `status.json` with a truncate + write, **not** a temp-file
rename. Omarchy's QML `FileView` watches the path; a rename breaks the watch the
same way Omarchy's own theme swap does. `aura status` and the widget both read it.

## The theme watcher

`aura-theme` ships the six built-in palettes and an inotify watcher (with a
polling fallback for filesystems where inotify is unreliable) over Omarchy's
`current/theme.name`. Because `omarchy-theme-set` replaces that directory with
`rm -rf` + `mv`, the watcher filters on the stable `theme.name` file, and the
optional hook in [Installation](installation.md) `touch`es it so a theme set while
no `aura-tui` is running still produces a write event.

## Where the contract stops

`aura-core` owns *shared* types only. The daemon owns the session, the store, the
token, and any decision that needs Matrix; the TUI owns markdown rendering,
inline images, the composer, search, and its own layout. The daemon never asks
the TUI to format a message, and the TUI never asks the daemon to decide what a
keystroke means. That line is what keeps either side replaceable.
