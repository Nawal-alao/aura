# How it works

This page follows the daemon from start to shutdown: what it does, in order, and
why each step is shaped the way it is.

## Startup

`aura-daemon` starts with `#![recursion_limit = "256"]` because the per-command
async handlers nest several SDK futures deep enough to overflow rustc's default
layout-query depth. All the logic lives in the `aura-daemon` library; the binary
only wires pieces together and owns process lifetime.

The order of the first few lines is load-bearing:

1. **Logging** is initialised (`aura_daemon=info,aura_core=info` by default,
   overridable through `RUST_LOG`).
2. **The lock is taken** (`instance::acquire`). This is the daemon's first act,
   before it opens anything. A second daemon is refused here while the cost of
   losing the race is a few milliseconds. `aura login` on a daemonless machine
   takes the same lock, so the sqlite store can never belong to two processes at
   once. The lock is an `flock`, released by the kernel when the FD closes: a
   crash leaves nothing to clean up.
3. **The session file is read.** If the saved session names a different
   homeserver than the config, the client is built for that server before the
   token is restored — the client must match the server that issued the token.
4. **Shared state and the event channel** are created early, so the session
   build can report fine-grained steps to any attached TUI.
5. **A disconnected status is published** before touching the network, so the
   bar has something valid to read while the session is restored.
6. **The session is restored** (`session::restore`). No session is not an error:
   a fresh machine lives here, and the TUI's login screen brings the first
   session. A session that exists and is rejected degrades to "logged out"
   rather than killing the supervisor, because the login screen depends on it.

If there is no client, the daemon publishes the sessionless status: memory and
file together, so the bar and `aura status` see a logged-out account rather than
a healthy one that happens to have no rooms.

The supervisor's runtime model:

- A single `SessionSlot` (`Arc<RwLock<Option<Client>>>`) is shared with the
  socket server. Commands hold the read guard while they run; a session change
  takes the write guard, which waits for in-flight commands and drops the old
  client before the store is opened again.
- The socket server runs as a task. It owns the only sender of a
  `SessionChange` channel.
- The sync loop runs as an optional task (`Option<JoinHandle>`), started as soon
  as a session exists and stopped on a logout or login.

## The supervisor loop

```
loop {
    if no sync task && a session exists: spawn sync::run
    select! {
        change = changes.recv()   => Wake::Change(change)
        stopped = wait_for_sync() => Wake::Sync(stopped)
    }
    match wake {
        Change(None)        => break  // socket server gone
        Change(Some(change))=> apply_change(...)
        Sync(finished)      => break finished   // only the supervisor stops a loop
    }
}
```

A finished sync loop is **fatal** — only the supervisor ever stops a loop, and
that is a different path. Losing the socket server means nothing can drive a
session change any more, so it also ends the process.

On the way out, the socket task is aborted, the sync loop stopped, and a
disconnected status is published **before** reporting the error: the bar reads
the file, not the exit code, so a failure that left `connected: true` behind
would look healthy until the user noticed stale counts.

`stop_sync` aborts the task and then **awaits** the handle. Dropping a
`JoinHandle` does not stop the task; awaiting it is what waits for the task's
clone of the client to drop, so the store is closed before a login reopens it.

### Session changes

- **Login** — take the slot's write guard, stop the sync loop, drop the previous
  client, then build the new one. On success the supervisor's homeserver follows
  the login, `shared.reset_for_session()` wipes the old account's facts and
  ordering, and the reset status is written to file. On failure the previous
  session is recovered from disk if it still works, so a failed login never
  orphans a working account.
- **Logout** — stop the sync, drop the client, remove the session file, publish
  the logged-out status. Forgetting the local tokens is the whole of it; the
  homeserver keeps the device.
- **BootstrapCrossSigning / ResetIdentity** — `matrix-sdk` deadlocks these
  against a running `/sync` loop, so the loop is stopped for the duration and the
  supervisor simply leaves `syncing` at `None`, restarting it on its next turn.

## The sync loop

`sync::run` drives `/sync` forever and never exits on a request failure: the
point of a background client is outlasting a flaky network. The SDK already
retries transient errors internally and only surfaces what it could not absorb;
when the call fails, the loop waits and starts again.

- The **first** sync asks for `full_state` (there is no token yet, so it is the
  one time it helps) and `ignore_timeout_on_first_sync` so the daemon reports
  "connected" as soon as something comes back instead of sitting on a 30 s
  long-poll. Reconnects reuse the stored token and drop `full_state`.
- **Backoff**: 1 s doubling to a 30 s cap, so a long outage reads as one warning
  a minute rather than a hot loop.
- **Dead token**: an `UnknownToken` rejection is not an outage to retry at the
  outage cadence. The loop tells TUIs **once** (`session expired: press L…`),
  then backs off for 5 minutes (the SDK refreshes tokens on its own; only an
  unrefreshable token gets here). A valid response clears the flag.

### `absorb`: one sync response

Each response is folded into shared state by `absorb`:

- Every room the response names is marked *dirty* so the publisher re-reads only
  those rooms. A room's latest event, notification counts and state all live
  here.
- Timeline events are rendered (`messages::render_event`) and broadcast to
  attached TUIs as `Message`, `Edit` or `Reaction`. Read receipts and
  notification counts count as a change on their own.
- **State events count too**: a rename, mute, avatar or topic change arrives as
  state, not timeline. Ignoring them would leave the bar showing a stale name
  and badge forever, because the *next* response would legitimately carry no
  events. A state change also invalidates the cached space edges, since a
  membership or child change can move a room between spaces.
- A response is proof of connection: `connected` flips true and the phase goes
  `Live`.
- The first response advances the step to `Done`.
- The room the user is reading is kept read via a read receipt (see below).

### Why publication is a separate task

`/sync` returns every few seconds even when nothing changed, and a busy account
can return every few hundred milliseconds. Rebuilding the status on every
response would make the QML bar re-read and re-render constantly, and rebuilding
is genuinely expensive — every room needs its members and heroes read out of the
store. So the sync loop only **signals** that something moved (`Shared::mark_dirty`)
and a separate publisher task does the rebuild, waking on `Notify` or on a 30 s
tick (so `last_sync` stays honest on a quiet account).

The publisher is wrapped in a `Publisher` handle whose `Drop` aborts it. A
supervisor that aborts the sync loop would otherwise leave the old publisher
behind, holding a clone of the client and still writing the old account's status.

### Incremental room facts

Rebuilding every room on every response once burned a core. Instead:

- `Shared` caches per-room `RoomFacts`; only dirty rooms are re-read.
- `m.space.child` edges are cached and only recomputed when state changed or the
  cache is empty.
- A **login** or **resync** forces a full rebuild (`force_full_refresh`), because
  neither can trust the incremental cache.
- A publish that takes longer than 1.5 s logs a warning with counts — that is the
  signature of the daemon-heating bug rather than ordinary work.

### Not writing the file for no reason

Before writing, the publisher compares the new status to the previous one,
ignoring `revision` and `last_sync`. An unchanged account does not rewrite
`status.json`, because the QML widget watches it and a needless write restarts a
render. `last_sync` is allowed to move on its own once the file is 30 s stale.
Every actual write bumps `revision`, so a reader that saw N cannot accept a
lower number as newer.

### Focus and read receipts

`Shared::focus` records which room a visible client has on screen. Only a
**visible** client reads — a preview window reports itself invisible so it cannot
mark a room read.

- The publisher zeroes the focused room's unread counters, so the bar badge drops
  the instant the user looks at a room, not a sync later.
- The sync loop sends a read receipt so the server and the user's other clients
  agree. `claim_read_receipt` returns true exactly once per `(room, event)`,
  because the SDK keeps reporting the room unread until the receipt it just sent
  is echoed back — without the claim the loop would re-send it on every response.

## Notifications

When no visible TUI is attached, the publisher turns moved **mention** counts
into desktop toasts via omarchy's notification helper. The bar badge uses the
same mention count, so the two can never disagree about what deserves attention.
`client_attached` in `status.json` tells the widget whether to suppress or push.
`notify_in_active_room` keeps the focused room loud while a TUI is attached, and
`notify_timeout_ms` sets how long a toast stays on screen.

Clicking a notification runs `aura open <room_id>`, and the daemon broadcasts
`open-room` so every attached TUI lands on the same room. The room id is elided
in toasts so a notification does not spill a full id onto the lock screen.

## Backfill and history

History is loaded on room switch, not at startup: the daemon cannot know which
room will be read first, and backfilling a hundred-room account on attach is
traffic nobody asked for.

- `Command::History { room_id, older }` — the first request loads the newest
  page; `older` pages further back from where the last answer stopped. The daemon
  keeps the pagination token per room.
- Answers are **batches**, not runs of `Message`: `History` replaces a skeleton,
  `HistoryPage` prepends older messages and leaves the reader's place untouched,
  with `more` saying whether another request would find anything.
- A failed fetch is answered (`HistoryFailed`) rather than closing the session,
  so the timeline can show a retry instead of a skeleton that never stops.

## Attachments and inline images

The daemon owns the access token, so it is the only place media can be fetched.

- `fetch-media` downloads (decrypting when the media is encrypted) to
  `$XDG_CACHE_HOME/aura/media/` and answers with a **path**, not bytes: a photo
  can far exceed the IPC line limit, and both processes share one machine.
- `open-media` is the same download plus a launch: the daemon hands the cached
  path to `media_opener` (a setting of its own, default `$BROWSER` then
  `xdg-open`, kept separate from `link_opener` so links and files can go to
  different programs).
- Risky types — HTML, SVG, executables and `.desktop` shortcuts — are **not**
  opened blind. The first request comes back as `MediaNeedsConfirmation`, the TUI
  asks on the status line, and only a `:yes` repeats the command with `force` set.
- The TUI decodes the path and paints inline images; a failed fetch is reported
  as `MediaFailed` so the TUI stops showing a spinner for something that will
  never arrive.
- Only PNG, JPEG, GIF and WebP are decoded inline. An attachment in another
  format keeps its `[image]` caption and is still openable with `O`: the daemon
  hands the cached file to the desktop, which may well know the format even when
  the TUI does not.

## Verification (SAS)

Verification is a Short Authentication String flow: both sides compare emoji and
confirm the match. The SDK drives the cryptography; the daemon owns the four
decisions (start, accept, confirm, cancel) and turns the states the SDK reports
back into events (`verification-started`, `verification-emoji`,
`verification-done`, `verification-cancelled`).

`start` and `accept` only send a message on the reader's behalf — the flow runs
once both sides agree — so both wait for the SAS to exist before reporting it,
polling every 500 ms for up to 600 polls (five minutes). A request nobody picks up
does not hold a task open forever. `verification::announce` surfaces incoming
requests from the `/sync` response, which is the only way the acceptor learns
there is something to accept.

## Recovery and cross-signing

Recovery is not a conversation: the reader asks, the daemon answers once, and the
only thing worth keeping is the recovery key. It is held in memory just long
enough to put on screen and never written anywhere.

- `recovery enable [passphrase]` creates a recovery key and a server-side key
  backup. The key goes back as `RecoveryKey`, shown once in an overlay. Without a
  passphrase the key is the only way back; with one, the same secrets unlock with
  something easier to remember.
- `recovery recover <key>` unlocks the account's secrets on a new device; the key
  is used for that one call and dropped.
- `bootstrap-cross-signing` tries without a password first; a homeserver that
  already holds keys answers with interactive auth (UIA), and the password given
  on the retry completes that one exchange and is dropped.
- `reset-identity` is the heavier tool for a broken or phantom identity: it
  deletes the server-side key backup, uploads new cross-signing keys (answering
  UIA with the password) and stores them under the existing recovery key. Other
  sessions of the account must then be verified again.

Both cross-signing operations deadlock `matrix-sdk` against a running `/sync`
loop, which is why the supervisor stops the loop for them.

## Themes

`aura-theme` ships six built-in palettes and an inotify watcher over Omarchy's
`current/theme.name` (with a polling watcher as a fallback for filesystems where
inotify is unreliable). `theme = "auto"` follows the active Omarchy theme and
falls back to a built-in; `omarchy` is an explicit "follow the system"; a slug
pins one.
Because `omarchy-theme-set` replaces the theme directory with `rm -rf` + `mv`,
the watcher filters on the stable `theme.name` file, and the optional hook
`touch`es it so a theme set while no TUI is running still produces an event. See
[Installation](installation.md) for the hook and [Configuration](configuration.md)
for the slugs.
