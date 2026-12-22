# Usage

## The `aura` command line

```sh
aura                      # open the TUI, starting the daemon first
aura login [options]      # log in from the terminal
aura logout               # forget the session
aura open <room_id>       # ask the daemon to open a room
aura doctor               # report config, paths and health
aura status               # print status.json, pretty-printed
aura preview [--no-follow]# browse the layout on fixture data
aura --help | --version
```

### `aura`

Starts `aura-daemon` if none is running (the lock, not the socket file, decides),
then `exec`s `aura-tui` in the same terminal. If no session is saved it passes
`--login`, so a fresh machine opens on the login screen.

### `aura login`

```
aura login [--user <mxid>] [--password-stdin] [--homeserver <url>]
```

- `--user` / `-u` — the Matrix ID, e.g. `@you:matrix.org` (required if stdin is
  not a terminal; otherwise prompted, prefilled with the configured `username` so
  a bare Enter accepts it).
- `--password-stdin` — read the password from stdin instead of prompting. This is
  what makes login scriptable without putting the password in `argv`, where every
  process on the machine could read it out of `/proc`.
- `--homeserver` — log in against a different homeserver than the configured one.
  Only an explicit flag pins the URL; otherwise the server a previous session
  adopted is kept.

If a daemon is running, the credentials are handed to it over the socket; if not,
`aura login` takes the same lock a daemon would and logs in locally, then starts
the daemon. The password is read without echo and never stored.

### `aura logout`

If a daemon is running, asks it to forget the session (and stop syncing). If no
daemon is running, removes the session file directly. Logout forgets the local
tokens; it does **not** revoke the device on the homeserver — that is a different
promise.

### `aura open <room_id>`

Tells a running daemon to open a room. This is the command a desktop notification
click or the bar widget runs. The id must look like `!room:server`.

### `aura doctor`

Prints the homeserver, device name, and every relevant path, then checks:

- the session file's permissions (it warns if the token is group/world-readable
  and prints the `chmod 600` fix),
- whether the session file parses,
- whether `status.json` parses, the phase, room count and badge,
- whether a daemon holds the lock.

It prints all problems at once and exits zero regardless, so you fix everything in
one pass.

### `aura status`

Reads `status.json` and re-serialises it as pretty JSON. It round-trips through
the current `Status` type, so a file written by an older build is normalised
rather than echoed.

### `aura preview`

Opens `aura-tui --preview`: the whole layout on fixture data, no account needed.
By default a running daemon replaces the fixture as soon as it sends a snapshot,
so a preview is never mistaken for real data. `--no-follow` keeps the fixture for
the whole session.

## The TUI

Aura draws in one of two layouts:

**Framed** (borders around each panel) — the classic look, with the room list,
timeline and room info each inside their own bordered box.

**Frameless** (the default since 0.1.0+; `frameless = true`) — the body panels
lose their borders and sit on a recessed surface, like a Neovim window layout.
Three parts replace the old chrome:

- **Bufferline** (top): one tab per room you have actually opened. `j`/`k` in
  the room list does not open a tab — you open one only when you enter a room
  (`Enter`). Tabs scroll sideways and never cover each other.
- **Lualine** (bottom): the mode block (coloured, e.g. yellow in Command mode),
  then the open room, the unread count (`🔔` + number), the connection state,
  and `x/y` position. The right side shows the logged-in user.
- **Neo-tree style room list**: spaces show a folder icon (`󰀠` closed / `󰀴`
  open) and a chevron (`▶` collapsed / `▼` expanded); direct messages and group
  rooms keep distinct glyphs; unread counts line up on the right edge; nested
  rooms indent with `│` rails and `└╴` elbows. `:set frameless off` restores
  borders.

The mode indicator in the status bar tells you where you are. There are four
modes:

- **NORMAL** — navigation and the message verbs. This is where the vim bindings
  live.
- **INSERT** — a text field has the keys: the composer, or the `/` search prompt.
  `Esc` returns to NORMAL.
- **LOGIN** — the login fields.
- **COMMAND** — the `:` prompt.

The composer is a *focus target*, not a mode: `i`/`a`/`o`, a reply or an edit move
the focus to it for text entry. `h`/`l` (or the arrows) switch the focused pane
between the room list and the timeline.

### Normal mode

Navigation:

| Key | Action |
| --- | --- |
| `j` / `k` | scroll the timeline down / up |
| `Ctrl-d` / `Ctrl-u` | page down / up |
| `gg` / `G` | jump to the oldest / newest row |
| `h` / `←` | focus the room list |
| `l` / `→` | focus the timeline |
| `Tab` / `Shift-Tab` | next / previous room |
| `Enter` | open the highlighted room |

Composition and message verbs:

| Key | Action |
| --- | --- |
| `i` / `a` / `o` | compose / compose on a new line / newline |
| `e` | edit the message under the cursor |
| `d` | delete (redact) the message |
| `r` | react to the message |
| `R` | reply to the message |
| `t` | reply in a thread |
| `O` | open the attachment on the row |
| `c` | mark the room read |
| `D` | clear the line |
| `y` / `p` | copy the message / paste the clipboard |
| `Ctrl-r` | undo the last edit |

Panels, links and spaces:

| Key | Action |
| --- | --- |
| `?` | open the command palette / help |
| `A` | toggle the room info pane |
| `/` , `n`, `N` | search, next match, previous match |
| `Space` | fold the space under the cursor |
| `S` | browse the rooms of a space |
| `J` | join the room the browser is previewing |
| `gx` / `gy` | open / copy the link under the cursor |
| `-` / `+` (=) | narrow / widen the focused pane |

Session and process:

| Key | Action |
| --- | --- |
| `:` | open the command line |
| `Esc` | cancel a pending join |
| `L` | open the login screen |
| `Ctrl-x` | log out |
| `q` / `Q` | quit / quit immediately (skips the unsent-composer prompt) |
| `Ctrl-l` | force a redraw |
| `Ctrl-c` | unconditional escape hatch (handled outside the keymap) |

### Insert mode

| Key | Action |
| --- | --- |
| `Enter` | send |
| `Shift-Enter` | newline |
| `Esc` | back to normal mode |
| `Ctrl-u` | clear to the line start |
| `Ctrl-w` | delete the previous word |
| `Ctrl-r` | undo the last edit |
| `Ctrl-p` | paste the clipboard |
| `Alt-y` | copy the message under the cursor |
| `Alt-d` | clear the caret's line |
| `Alt-/` | search the timeline |
| `Backtab` | toggle your reaction on the row |

Character keys and `Backspace` are handled before the keymap, so typing a literal
character always inserts text rather than triggering that character's binding.
`Esc`, `Enter` and the modifier combinations still reach the keymap: the vim
letters that would otherwise be text (`y`, `D`, `/`) keep their action behind
`Alt`, and paste takes `Ctrl-p` rather than vim's bare `p`.

`Shift-Enter` breaks the line rather than sending. It is only told apart from a
bare `Enter` when the terminal reports the modifier, which Aura asks for through
the keyboard-enhancement protocol (kitty and other modern terminals); where the
terminal does not speak it, `Shift-Enter` sends like `Enter`.

> A paste arrives whole: bracketed paste is enabled, so a multi-line block
> lands in the composer as one edit with its line breaks intact instead of
> being sent one line at a time. Every paste, kill and undo is one step back,
> and sending a message empties the undo stack — undo takes back typing, never
> a message that is already on its way.
>
> Copying (`y`, `gy`) writes the clipboard through OSC 52 and then through
> `xclip` or `wl-copy`, so it works with or without a helper. Copying a message
> (`y`, `Alt-y`) names its sender and the start of its body on the status line.
> Pasting (`p`, or `Ctrl-p` while typing) reads back through `wl-paste` or
> `xclip`: reading has no terminal equivalent, so one of the two must be
> installed for the paste to have anything to read. Without either the key says
> so on the status line instead of doing nothing.

### Command mode

| Key | Action |
| --- | --- |
| `Enter` | run the line |
| `Esc` | cancel |
| `Tab` | accept the highlighted completion |
| `↑` / `↓` | walk the completion list |

The `:` prompt autocompletes commands; the `/` prompt autocompletes previous
searches (matched on the whole query). In both, `Tab` completes and the arrows
walk the list.

### Mouse

Drag a pane divider to resize it. The scroll wheel scrolls the pane under the
pointer: over the room list it moves the selection, over the timeline it walks the
messages.

## The `:` commands

| Command | What it does |
| --- | --- |
| `:q`, `:quit` | quit Aura |
| `:logout` | forget the session and stop syncing (same as `Ctrl-x`) |
| `:help` | toggle the help pane / command palette |
| `:join <alias-or-id>` | join a room by alias or id and follow you into it |
| `:leave` | leave the open room; confirm with `:yes` |
| `:markread` | mark the open room read |
| `:noh` | clear the search highlights |
| `:set frameless [on\|off]` | toggle the borderless layout |
| `:theme [slug]` | open the theme picker, or switch to a theme directly |
| `:recovery status` | report key backup and recovery state |
| `:recovery enable [passphrase]` | create a recovery key (and server-side backup) |
| `:recovery recover <key>` | unlock the account's secrets with a recovery key |
| `:bootstrap [password]` | finish cross-signing setup |
| `:identity reset <password>` | regenerate the cross-signing identity |
| `:verify <user>` | start device verification with a user |
| `:accept` | accept a waiting verification request |
| `:confirm` | confirm the SAS emoji match |
| `:cancel` | cancel the verification |
| `:yes` / `:no` | confirm / cancel a pending `:leave` |

`:join` with no argument and the verification verbs outside a flow answer with a
short usage line; `:leave` with no room says so explicitly rather than doing
nothing.

### Verification (SAS)

`:verify @bob:example.com` starts a flow. Both sides compare a set of emoji; when
they match, `:confirm` completes it. `:accept` answers an incoming
`:VerificationNeeded` request, and `:cancel` aborts a flow in progress. The
daemon drives the `matrix-sdk` SAS cryptography and turns its states back into
events.

### Recovery

- `:recovery status` — is secret storage set up, and does the server hold a backup?
- `:recovery enable` — creates a recovery key and a server-side key backup. The
  key is shown **once**, in an overlay, and never written to disk. Add a
  passphrase (`:recovery enable my passphrase`) to unlock the same secrets with
  something easier to remember.
- `:recovery recover <key>` — unlocks the account's secrets on a new device.

### Cross-signing

`:bootstrap` finishes the cross-signing identity. The daemon tries without a
password first; a homeserver that already holds keys answers with an interactive
auth challenge, at which point run `:bootstrap <password>`. The password is used
for that one request and dropped. `:identity reset <password>` goes further: it
makes a *fresh* identity, deleting the server-side key backup and uploading new
cross-signing keys under the existing recovery key. Other sessions of the account
must then be verified again.

## Themes

`:theme` opens a picker; `:theme <slug>` pins one directly. The built-in themes
are **Catppuccin Mocha** (the default), **Tokyo Night**, **Gruvbox Dark**,
**Nord**, **Hackerman** and **Catppuccin Latte**. `theme = "auto"` follows the
active Omarchy theme and falls back to a built-in one; `theme = "omarchy"` is an
explicit "follow the system". See [Configuration](configuration.md).
