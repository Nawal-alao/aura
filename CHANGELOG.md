# Changelog

All notable changes to Aura are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project aims to
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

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

### Known gaps

- Decryption catch-up. A message that arrives before its room key stays as the
  permanent "message could not be decrypted (missing key)" line: the daemon
  cannot yet re-deliver the row once the key arrives, nor refresh a room after
  `:recovery`. Deferred until after the 0.1.0 release.
- Seven actions (`undo`, `delete-line`, `yank`, `paste`, `kill-line`,
  `delete-word`, `toggle-reaction`) are bindable but have no behaviour wired up;
  the help palette lists them dimmed with a "not yet" tag.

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

### Changed

- Built-in themes are now well-known colour schemes instead of bespoke ones:
  **Catppuccin Mocha** (default), **Tokyo Night**, **Gruvbox Dark**, **Nord**,
  **Hackerman** and **Catppuccin Latte**. Each palette spells out its full
  set of roles -- background, surface, text, muted and the six accents -- and
  the surface/muted shades resolve from it. `Theme::default()` is now Catppuccin
  Mocha, so a machine without Omarchy lands on the same theme the picker offers.

## [0.1.0] — 2026-10-11

First alpha. Linux and Omarchy only.

### Added

- Modal terminal UI: room tree, timeline with Markdown, threads, reactions,
  inline images, fuzzy search, a composer that grows while you type, and a
  command prompt.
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

[0.1.0]: https://github.com/Nawal-alao/aura
