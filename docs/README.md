# Aura documentation

Aura is a vim-like Matrix client for [Omarchy](https://omarchy.org). A background
daemon owns the Matrix session — sync, end-to-end encryption, notifications — and
one or more modal terminal UIs talk to it over a local Unix socket. A bar widget
shows rooms and unread counts in the Omarchy shell.

This folder is the full manual. Start with the page that matches what you are
trying to do.

| Page | What it covers |
| --- | --- |
| [Installation](installation.md) | Prerequisites, building, installing, the Omarchy widget and theme hook. |
| [Usage](usage.md) | The `aura` CLI, the TUI modes, every key binding, every `:` command. |
| [Configuration](configuration.md) | `config.toml` and `keymap.toml`, field by field. |
| [Architecture](architecture.md) | The crates, the processes, and the JSON-over-socket protocol. |
| [How it works](how-it-works.md) | Daemon lifecycle, the sync loop, status publishing, notifications, crypto. |
| [Security](security.md) | Tokens, passwords, the recovery key, cross-signing, what is and is not trusted. |
| [Security policy](../SECURITY.md) | How to report a vulnerability, and what is in scope. |
| [Development](development.md) | Repo layout, tests, CI, code conventions. |
| [Troubleshooting](troubleshooting.md) | `aura doctor`, common failure modes, log locations. |

## The one-paragraph mental model

`matrix-sdk` keeps the session, the SQLite store and the Olm machine in process
memory, and none of them tolerate a second writer. So exactly one process — the
**daemon** — owns the session, and it must outlive any terminal. `aura-tui` is a
thin client: it holds no token and cannot talk to Matrix itself. Everything the
two agree on lives in the `aura-core` crate as plain serialisable types, so adding
`matrix-sdk` to the daemon or `ratatui` to the TUI never forces a rebuild of the
shared contract.
