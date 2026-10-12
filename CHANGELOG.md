# Changelog

All notable changes to Aura are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project aims to
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
- Two built-in themes, **burnt-orange** and **terracotta**, plus a `:theme`
  picker. Aura no longer needs Omarchy for a palette: it follows the active
  Omarchy theme when there is one and falls back to its own otherwise.
- Key backup and recovery: `:recovery status`, `:recovery enable`, and
  `:recovery recover <key>`. The recovery key is shown once and never written to
  disk.
- An Omarchy bar widget (`omarchy/aura.matrix/`) with rooms and unread counts.

[0.1.0]: https://github.com/Nawal-alao/aura
