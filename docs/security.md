# Security

Aura is a local client for one Matrix account. This page states exactly what is
trusted, what is stored, and what is deliberately not.

## Threat model in one line

The **session file is a bearer credential**. Anyone who can read
`$XDG_STATE_HOME/aura/session.json` is logged in as you. Everything else here
follows from treating that file as the crown jewel and keeping every other secret
out of persistent storage.

## The access token

- Stored once in `session.json`, written with mode **`0600`** (owner read/write
  only). The file is created with that mode via `OpenOptions::mode`, so a fresh
  token is never briefly world-readable, and the mode is re-applied after the
  write for the case where an existing file carried looser permissions from an
  older build.
- The parent directory is `0700`, so even the brief lifetime of a newly created
  file is inside a directory no other user can traverse.
- `matrix-sdk` persists sync state and device keys in the sqlite store but **not**
  the access or refresh token — those belong to the application. Without Aura's
  own file, every daemon restart would be a fresh login and a brand-new device,
  which contacts see as an unverified session. That is exactly why the file
  exists, and why it is the one thing guarded so carefully.
- `aura doctor` checks the mode and warns, printing the `chmod 600` fix, if the
  file is group- or world-readable.
- The directory that holds it, `$XDG_STATE_HOME/aura/`, is created mode **`0700`**,
  so the sqlite store beside it (device keys, per-room Olm sessions, message
  history) is not reachable by another local user even though `matrix-sdk`
  creates it with the process umask. Aura narrows the store to owner-only too, as
  defense in depth.

The token is never logged. `tracing` output goes to `daemon.log` when `aura`
spawns the daemon, and no command or event carries the token.

## Passwords

A password is used for exactly one action and then dropped. It is **never
written to the store, the session file, or the log.**

- **`aura login`** reads the password with terminal echo off. The CLI has its own
  `EchoGuard` built on `libc::termios`; the guard restores echo when dropped,
  including on a panic or an early return, so a failed login cannot leave your
  shell with echo off.
- **`--password-stdin`** reads the password from stdin instead of a prompt. This
  is what makes login scriptable without putting the password in `argv`, where
  every process on the machine could read it out of `/proc`.
- **`aura login`** on a daemonless machine does not keep the password either: it
  uses it to log in, writes only the resulting session, and exits.
- **The TUI login screen** passes the password to the daemon as
  `Command::Login`, which uses it once.
- **`:bootstrap <password>`** and **`:identity reset <password>`** use the
  password for the one interactive-auth (UIA) request and drop it.

## Cross-signing and verification

Cross-signing establishes which of your devices you trust, so that other people
can trust your identity.

- `:bootstrap` tries to finish cross-signing setup without a password first. A
  homeserver that already holds keys answers with an interactive-auth challenge;
  the password given on the retry completes that one exchange and is dropped.
- `:identity reset <password>` makes a **fresh** identity: it deletes the
  server-side key backup, uploads new cross-signing keys (answering UIA with the
  password) and stores them under the existing recovery key. The deliberate
  consequence is that **other sessions of your account must be verified again** —
  a reset is not a silent repair.
- Verification (`:verify`, `:accept`, `:confirm`, `:cancel`) is a SAS emoji
  comparison. Both sides compare the emoji and confirm the match; the emoji
  travel over the socket only to draw them, and no secret is shown to the user.

Both cross-signing operations deadlock `matrix-sdk` against a live `/sync` loop,
so the daemon stops the loop for them — a reliability choice, not a security one.

## The recovery key

- `:recovery enable` creates a recovery key and, if there is none, a server-side
  key backup. The key is shown **once** in an overlay, and neither side writes it
  to disk or the log. The TUI holds it in memory just long enough to put it on
  screen, and drops it the moment the overlay is dismissed.
- The key is the **only** way back into the account's history on a new device.
  That is why it is shown once and why no copy exists anywhere Aura controls. Keep
  it somewhere you trust.
- An optional passphrase lets the same secrets unlock with something easier to
  remember. Without it, the key is the only way back.
- `:recovery recover <key>` uses the key for that one call and drops it, so a
  stolen store is not a stolen recovery key.

## Links

Links are opened through the configured `link_opener` (default `$BROWSER`, then
`xdg-open`). The address is passed **as an argument, never through a shell**, so
`link_opener` is a program name and not a command line. There is no shell
injection surface from a message body.

`link_domain_hint` shows the destination host beside a link's label, so a label
that says `docs.rs` over an unfamiliar host is visible before you follow it.

## Media

The daemon owns the access token, so it is the only place media can be fetched.
Downloads are decrypted on the way out and written as plain files under
`$XDG_CACHE_HOME/aura/media/`, which is created mode **`0700`**. The cache path
is separate from the SDK store, so a cache wipe never touches the session
database.

The filename comes from the sender, so it is reduced to its final path component
before the write — a `/`, an absolute path or a `..` cannot escape the cache
directory — and a short hash of the content address is appended so two
attachments that share a name do not overwrite each other.

`O` (and the attachment's open action) hands the cached path to **`media_opener`**
(default `$BROWSER`, then `xdg-open`), a key separate from `link_opener`. Aura
never runs the file itself and never sets its executable bit, but the opener
resolves the path through the desktop's MIME database, so a file whose type the
desktop associates with execution — a `.desktop` entry, a script — can be run by
the desktop. That association is the desktop's, not something Aura chooses.

## The local socket

- The socket is `$XDG_RUNTIME_DIR/aura.sock`, a Unix socket, so it is reachable
  only by your user (the runtime directory is `0700` under a normal systemd
  session). It is created mode **`0600`**, and its sibling lock is too. If
  `XDG_RUNTIME_DIR` is unset the socket and lock fall back to a private `run/`
  directory beside the state, created mode `0700` — never a predictable name in
  the world-writable `/tmp`.
- The protocol is plain newline-JSON; there is no transport encryption because
  both ends are the same user on the same machine.
- The daemon never executes anything a client sends: commands are a closed enum,
  and a client cannot name a program to run.

## What is not promised

- **Logout does not revoke the device** on the homeserver. It forgets the local
  tokens. Revoking server-side is a different promise and a different feature.
- **The homeserver sees everything that is not end-to-end encrypted.** E2EE
  protects message content in encrypted rooms; room metadata (membership, names,
  message timing) is still visible to the server, as in any Matrix client.
- **Messages that arrive before their room key** are not re-delivered when the
  key later arrives. They stay "could not be decrypted" until a reload. This is a
  known gap; see [Troubleshooting](troubleshooting.md).
- **A stolen `0600` session file is a stolen session.** Aura cannot protect
  against an attacker who already runs as your user; it can only keep the token
  out of every other file and every log.
