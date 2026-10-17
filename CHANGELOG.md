# Changelog

All notable changes to Aura are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project aims to
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] — 2026-10-17

First alpha. Linux and Omarchy only.

### Added

- Modal terminal UI: room tree, timeline with Markdown, threads, reactions,
  inline images, fuzzy search, a composer that grows while you type, and a
  command prompt.
- Fenced code blocks are drawn as a boxed panel of their own: the fence's
  language is set into the top edge and the code is coloured to it — keywords,
  strings, comments, numbers and the rest — for Rust, shell, JSON, Python,
  JavaScript and TypeScript, Go, C/C++, Java, YAML, TOML, SQL and Lua. A
  language Aura does not know is left exactly as it was written rather than
  guessed at, and a block wider than the timeline wraps inside its box instead
  of running off the edge.
- `aura-daemon`: owns the Matrix session, `/sync`, end-to-end encryption
  (Olm/Megolm) and desktop notifications, and serves clients over a Unix socket.
- Terminal login: `aura login`, `aura logout`, `aura doctor`, `aura status`,
  `aura open`, and `aura preview` for browsing the layout on fixture data.
- Device verification over SAS (emoji) inside the TUI.
- Six built-in palettes — **Catppuccin Mocha** (the default), **Tokyo Night**,
  **Gruvbox Dark**, **Nord**, **Hackerman** and **Catppuccin Latte** — plus a
  `:theme` picker. Aura no longer needs Omarchy for a palette: it follows the
  active Omarchy theme when there is one and falls back to its own otherwise.
- Key backup and recovery: `:recovery status`, `:recovery enable`, and
  `:recovery recover <key>`. The recovery key is shown once and never written to
  disk.
- An Omarchy bar widget (`omarchy/aura.matrix/`) with rooms and unread counts.
- Joins no longer block the UI: a join shows its own row with a spinner until it
  lands, and can be cancelled while it is in flight.
- Space browser (`S`): walk a space's room hierarchy, with each room's join rule.
- Room preview before joining (`Enter` in the space browser), with a
  join-from-preview action (`J`), so a room can be looked at before it is entered.
- Timeline loading indicator: a room whose first history is still on the way
  draws a skeleton after a short delay instead of an empty pane; a failed fetch
  shows the reason with `Enter` to retry, and a genuinely empty room says so.
- The room info pane (`A`) now reports the topic (wrapped under its label), the
  member count, whether the room is encrypted, and who may join. Long room ids
  are elided in the middle so both the head and the server stay readable.
- The help popup (`?`) is now a command palette: `/` filters the actions with a
  fuzzy match over their key and description, `j`/`k` walk the list, and Enter
  (or `Ctrl-x`) runs the highlighted action. Contextual actions such as join
  from a room preview appear only when they apply.
- Older messages are loaded on demand: moving `k` past the oldest row (or `g` to
  the top) pages the room backwards, so a conversation can be read past the batch
  the room switch first fetched. The reader's place is kept as each page lands.
- The current version is labelled in the bottom-right corner of the hint bar.
- The composer's editing keys now work: `Ctrl-u` clears to the start of the line,
  `Ctrl-w` deletes the previous word, `D` empties the whole line, `Ctrl-r` takes
  back the last edit and `p` pastes the clipboard. Each is one step per edit
  rather than per character, a newline always stops a kill from reaching into
  the line above, and sending a message empties the undo stack — undo takes back
  typing, never a message already on its way.
- `y` copies the message under the cursor, and `Backtab` while typing toggles
  your reaction on the row — the same toggle as `r`, reachable without leaving
  the composer.
- While typing, the clipboard and the vim verbs no longer need a trip through
  Normal mode: `Ctrl-p` pastes, and `Alt-y`/`Alt-d`/`Alt-/` copy the message,
  clear the caret's line and search. The help palette now lists the Normal and
  the composer (Insert) keys together, each tagged with the mode it works in,
  and keeps a fixed height however long the list gets: `j`/`k` scroll it instead
  of the popup growing to fill the screen.
- `Shift-Enter` in the composer breaks the line instead of sending, so a
  paragraph is typed rather than only pasted. The key is told apart from `Enter`
  by asking the terminal for its enhanced keyboard protocol, and degrades to a
  plain `Enter` where the terminal does not answer.
- Bracketed paste is enabled, so a multi-line block pastes into the composer as
  a single edit with its line breaks intact instead of being sent one line at a
  time; the one-line prompts flatten the breaks instead.
- Rooms and spaces are made from the TUI. `C` (or `:create`) opens a form to name
  a room, give it a topic and visibility, file it under one of your spaces and
  invite people; `Ctrl-n` (or `:createspace`) makes a space. A room filed under a
  space is linked both ways — `m.space.child` on the parent, `m.space.parent` on
  the child — so the nesting shows up for anyone browsing the space. `Tab` walks
  the fields, `Enter` on the visible toggle flips it, `Enter` on the space field
  opens a picker over your own spaces, and `Esc` backs out one step at a time.
- `:forget` leaves a room *and* erases it, the permanent half of `:leave` behind
  the same `:yes` confirmation. `:invite @user:server` invites someone to the
  room you are reading.
- The room info pane (`A`) now names the space a room sits under, so a room found
  through a space still says where it came from.
- Popups share one fixed surface, and dim what is behind them while they are up,
  so the open dialog is always the one surface at full strength.

### Changed

- Built-in themes are now well-known colour schemes instead of bespoke ones:
  **Catppuccin Mocha** (default), **Tokyo Night**, **Gruvbox Dark**, **Nord**,
  **Hackerman** and **Catppuccin Latte**. Each palette spells out its full
  set of roles -- background, surface, text, muted and the six accents -- and
  the surface/muted shades resolve from it. `Theme::default()` is now Catppuccin
  Mocha, so a machine without Omarchy lands on the same theme the picker offers.

### Fixed

- The daemon no longer re-downloads the whole account on every `/sync`. It
  passed `full_state(true)` to the SDK's looping `sync_with_callback`, which
  never clears that flag: so every poll asked the server to resend all state for
  every room and (per the spec) to skip the long-poll timeout, then re-processed
  it — a hot loop that pinned a core and made each sync take 20–180 s. The
  full-state sync is now a single `sync_once`, only for a session with no cached
  room list, and the loop that follows is incremental.
- Device verification: the SAS emoji prompt no longer arrives after it can be
  answered. The previous sync hot loop delayed every callback by 20–40 s, so the
  prompt showed up as the request was already timing out.
- Verification notices (request, in progress, SAS) stay on screen until they are
  answered or cancelled instead of vanishing after a few seconds.
- A message the reader sends no longer shows twice. The daemon draws it the
  moment it goes out, and the same event came back in the next `/sync`; the TUI
  appended both. Incoming rows are now dropped when their event id is already on
  screen, which also covers a sync overlapping a backfill.
- Copying a message (`y`, `Alt-y`) names what it took in the status line — the
  sender and the start of the body — instead of the bare "copied to the
  clipboard". The row under the cursor is the target, but from the composer it
  cannot be moved, so the message itself is the only way to tell which one went
  to the clipboard.
- The TUI no longer opens on an empty timeline. A snapshot carries the room list
  and not the conversation, and the daemon clears its focus when the last client
  disconnects, so after a restart `active_room` was gone and the app landed on
  the first row — often a space heading — with nothing under it. The room the app
  opens on is now fetched once: the restored `active_room` when there is one, and
  otherwise the first real room with a message to read.
- A message that arrived before its room key is upgraded in place once the key
  lands, instead of keeping its "message could not be decrypted (missing key)"
  placeholder for the life of the window. The daemon watches the SDK's
  redecryption reports (fired when a room key arrives by to-device message, from
  a key backup, or through `:recovery`) and re-renders the resolved events, and
  the TUI replaces the row it already had — keeping its reactions — rather than
  dropping the readable copy as a duplicate. Rows fetched from `/messages`
  backfill are not re-fetched, so an old placeholder on screen still clears only
  when the room is reopened.

### Security

- The state directory (`~/.local/state/aura`) is created `0700`, `session.json`
  `0600`, and the instance lock and media cache owner-only, so the access token
  and cached media are never readable by another local user.
- The Unix socket now falls back to a private `run/` directory beside the state
  instead of a world-writable `/tmp`, and the socket itself is `0600`.
- Notifications: `notify_in_active_room` and `notify_timeout_ms` wired; `notify-send` fallback added.
- Attachments: routed via a configurable `media_opener`, no hardcoded `xdg-open`.
- Config: removed `shell`; `username` and `publish_status` wired (status.json only written when enabled).
- Downloaded media is named with the mxc hash always included, so two
  attachments that share a file name can no longer overwrite each other.

### Known gaps

- Decryption catch-up for backfilled history. A row that is already on screen
  and could not be decrypted is upgraded in place once its key arrives, but only
  for events the daemon kept from `/sync`. Older rows read from `/messages` are
  not re-fetched, so a placeholder in scrolled-back history clears only when the
  room is reopened. Deferred to a later release.

[0.1.0]: https://github.com/Nawal-alao/aura
