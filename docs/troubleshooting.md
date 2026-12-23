# Troubleshooting

Start with `aura doctor`. It prints the homeserver, device name and every
relevant path, then checks the session file's permissions, whether it parses,
whether `status.json` parses, the phase and badge, and whether a daemon holds the
lock. It reports **all** problems at once and exits zero, so you can fix
everything in one pass.

```sh
aura doctor
aura status   # the raw status.json, pretty-printed
```

## Log locations

- `$XDG_STATE_HOME/aura/daemon.log` — written when `aura` spawns the daemon. Set
  `RUST_LOG` to raise the level (default `aura_daemon=info,aura_core=info`).
- `$XDG_STATE_HOME/aura/status.json` — the daemon's published state.

## Common problems

### "another aura-daemon is already running"

The single-instance lock (`$XDG_RUNTIME_DIR/aura.lock`) is held. Either a daemon
is running (normal) or a stale lock exists. The lock is an `flock` released by the
kernel when the holder exits, so a crash does **not** leave a stale lock — a
`test -S` on the socket path can be fooled by a leftover socket file, but the lock
cannot. If you are sure you want a fresh daemon, stop the running one first.

After replacing the daemon binary, close Aura TUI windows, find the daemon PID
with `pgrep -a -x aura-daemon`, and stop that specific process with `kill <PID>`.
The next `aura` launch starts the daemon again.

### The session was rejected / "press L to log in"

The saved token is gone (password change, device removed, server-side logout).
The daemon stays alive logged out so you can press `L` in the TUI, or run
`aura login`. If the TUI shows `session expired: …`, that is the daemon's
one-time signal that the access token was rejected; after that it backs off for
5 minutes between retries.

### The daemon looks offline but a daemon is running

`phase: "error"` in `status.json` (readable through `aura status`) carries the
reason in `warnings`. During a network outage the daemon backs off 1 s → 30 s and
keeps retrying; `connected` is `false` and the phase is `error` for the whole
outage. `last_sync` tells you the last successful sync.

### The bar widget shows stale counts or nothing

- The widget watches the file; Aura writes it in place (truncate + write), not by
  renaming, precisely so the watch survives. `status.json` is written unless
  `publish_status = false` excludes the file.
- If `status.json` is stale but the daemon is live, the daemon is not writing
  because nothing actually changed — it deliberately avoids needless rewrites.
  `last_sync` still advances at least every 30 s.

### The theme does not change

`omarchy-theme-set` replaces the theme directory with `rm -rf` + `mv`, which
races the watcher. Install the hook so the watcher always sees a write event even
when no TUI is running — see [Installation](installation.md). Also check `theme`
in `config.toml`: a slug pins a built-in and ignores the system; `auto` (the
default) follows Omarchy with a built-in fallback.

### A message shows "could not be decrypted"

**Known limitation.** A message that arrives **before** its room key is not
re-delivered once the key lands. It stays on the "could not be decrypted" line
until the room is reloaded. See [Known limitations](../README.md#known-limitations)
for the rest of what 0.1.0 does not do yet.

If many messages are undecryptable, the account's secrets may not be unlocked on
this device: run `:recovery status`, and if needed `:recovery recover <key>`.

### `:bootstrap` says the homeserver wants interactive auth

The server already holds cross-signing keys and wants proof it is you. Run
`:bootstrap <password>`; the password is used for that one request and dropped.
For a broken or phantom identity, `:identity reset <password>` makes a fresh
one — and other sessions of the account will need to be verified again.

### A join seems to hang

A join is a network call that can take seconds; with `animations = true` the row
spins so the screen is not frozen. Press `Esc` to cancel the pending join(s) —
the daemon is told not to act on the result. Note Matrix has no "un-join this
request": the room may still be joined and appear on the next sync, the reader is
simply not taken there.

### Login fails and I am back on the old account

That is deliberate. On a failed login the daemon recovers the previous session
from disk if it still works, so a bad login never orphans a working account. The
session file is only ever written on success.

### The reply quote glyphs look wrong (mojibake)

You are in a non-UTF-8 locale, so `box` is demoted to `ascii` automatically. If
you still see raw box-drawing bytes somewhere, set `reply_glyph = "ascii"` and/or
fix your locale (`LANG`, `LC_ALL`).

### Emoji or symbols shift the rest of a line

Some terminals mis-measure ambiguous-width symbols. Set `ascii_icons = true` to
normalise them to safe ASCII before drawing.

### No desktop notifications

Notifications are suppressed while a visible TUI is attached (that is what
`client_attached` in `status.json` controls), and `notify_in_active_room = true`
keeps the focused room loud anyway. The notifier uses omarchy's helper when it is
present and falls back to `notify-send`, so a toast needs a notification daemon
reachable over D-Bus even without Omarchy.
