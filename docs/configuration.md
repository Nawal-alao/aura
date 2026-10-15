# Configuration

Two optional TOML files under `$XDG_CONFIG_HOME/aura/` (usually
`~/.config/aura/`):

- `config.toml` — settings.
- `keymap.toml` — key bindings, layered over the built-in defaults.

Both are optional. Every `config.toml` field has a default, so an empty or absent
file still runs. A **missing** file is the normal case; a **malformed** one is
reported, not ignored.

Unknown keys are rejected (`deny_unknown_fields`). A typo like `device_nme`
fails loudly instead of silently doing nothing — arguably the worst outcome for a
config key.

## `config.toml`

```toml
homeserver = "https://matrix.org"
username = "@you:matrix.org"
device_name = "aura"

notify_in_active_room = false
notify_timeout_ms = 5000
publish_status = true

link_domain_hint = true
link_opener = "xdg-open"
media_opener = "xdg-open"

theme = "auto"
reply_glyph = "box"
reply_glyph_colour = "sender"

animations = true
sync_banner = true
sync_timeout_s = 60
ascii_icons = false
frameless = false
```

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `homeserver` | string | `https://matrix.org` | The homeserver to log in to. Any Matrix homeserver works; `aura login --homeserver <url>` overrides it for one login without editing this file. |
| `username` | string? | unset | Matrix user id (e.g. `@alice:example.org`). `aura login` prompts for it when `--user` is absent, prefilled with this value so a bare Enter accepts it; the TUI login screen prefills from the daemon's last account. |
| `device_name` | string | `aura` | The device name other clients see in the session list. |
| `notify_in_active_room` | bool | `false` | If true, keep sending notifications for the room currently focused by a TUI; otherwise that room is quiet while the TUI is attached. |
| `notify_timeout_ms` | int | `5000` | How long desktop notifications stay on screen, in ms (0 means never expires). Passed to the helper with a fallback to `notify-send`. |
| `publish_status` | bool | `true` | If true, write `status.json` for the bar widget. The socket snapshot always reflects live state; notifications read the in-memory status regardless of this flag. |
| `link_domain_hint` | bool | `true` | Show a link's destination host next to its label, so `docs.rs` over an unfamiliar host is visible before you follow it. |
| `link_opener` | string | `$BROWSER` or `xdg-open` | The program that opens a link. The address is passed as an argument, never through a shell, so this is a program name, not a command line. |
| `media_opener` | string | `$BROWSER` or `xdg-open` | The program that opens an attachment. Separate from `link_opener` so links can go to a browser while a file goes to a viewer. HTML, SVG, executables and `.desktop` shortcuts are never opened without confirmation first. |
| `shell` | string | — | Removed. `shell` is no longer recognised (any existing `config.toml` containing it will fail to load). |
| `theme` | string | `auto` | `auto` follows the Omarchy theme (with a built-in fallback); a slug pins a built-in; `omarchy` is an explicit "follow the system". |
| `reply_glyph` | string | `box` | Opener for a quoted message: `box` (`╭─`), `ascii` (`>`), or `nerd` (a nerd-font icon). |
| `reply_glyph_colour` | string | `sender` | Colours the quote glyphs: `sender` uses the quoted author's colour, `muted` uses the theme's grey. |
| `animations` | bool | `true` | Animate actions in flight (the join spinner). |
| `sync_banner` | bool | `true` | Show the ASCII welcome banner with sync steps on a fresh login. |
| `sync_timeout_s` | int | `60` | How long the first sync may take before the welcome screen shows an error and a retry key. `0` = no timeout. |
| `ascii_icons` | bool | `false` | Replace ambiguous-width symbols (emoji, ZWJ, variation selectors) with ASCII. Useful on terminals that mis-measure them. |
| `frameless` | bool | `false` | Draw the body panels without borders, separating them by surface colour instead. Overlays keep their borders. |



### Sanitising

`Config` repairs a few values on load so a bad file cannot misbehave at runtime:

- `notify_timeout_ms` is clamped to `>= 0`.
- A blank `device_name`, `homeserver`, or `theme` is replaced with its default.
- A `reply_glyph` or `reply_glyph_colour` that is not one of the known spellings
  falls back to the default, so a typo is not silently indistinguishable from
  "unset".

### Themes

`theme = "auto"` (the default) follows the active Omarchy theme and falls back to
Catppuccin Mocha on a machine without Omarchy. The built-in slugs are:

- `catppuccin-mocha` (the built-in default)
- `tokyo-night`
- `gruvbox-dark`
- `nord`
- `hackerman`
- `catppuccin-latte`

`:theme <slug>` in the TUI writes `theme = "<slug>"` back into this file. It edits
the TOML as a table, so keys this build does not know about are preserved.
Comments are not preserved — TOML parsing is lossy.

### The reply glyph and the locale

`box` draws `╭─` before the quoted author and `│` as the rail on a second row.
There is one subtlety: a box-drawing character in a non-UTF-8 locale (`POSIX`,
`C`, `ANSI_X3.4-1968`) is mojibake. Aura checks `LC_ALL` → `LC_CTYPE` → `LANG`
and, if none of them names a UTF-8 encoding, demotes `box` and `nerd` to `ascii`
automatically. The rule is about the locale, not the terminal, because `LANG` is
what the reader can see and change.

## `keymap.toml`

`keymap.toml` is a set of per-mode tables: `mode -> key -> action`. A key absent
from the file keeps its default. `action = false` **unbinds** a default.

```toml
[normal]
"j" = "down"
"k" = "up"
"G" = "bottom"
"gg" = "top"
"ctrl-s" = "search"
"x" = false          # unbind a default key

[insert]
"ctrl-j" = "send"

[command]
"ctrl-g" = "resync"
```

The three tables are `normal`, `insert` and `command`. (The login screen is a
separate mode with its own hard-coded keys — `Tab` moves between the fields,
`Enter` submits, `Esc` cancels — so it does not read these tables.)

### Key spellings

- A single character keeps its case: `G` and `g` are different keys. `"j"`,
  `"/"`, `" "` (space) all work.
- Named keys use the crossterm names: `esc`, `enter`, `tab`, `backtab`, `left`,
  `right`, `up`, `down`, and multi-character sequences like `gg`, `gx`, `gy`.
- Modified keys are `modifier-key`, matched case-insensitively on the prefix:
  `ctrl-d`, `ctrl-u`, `ctrl-r`, `ctrl-x`, `ctrl-l`, `alt-x`. A hyphen in the
  name is what separates `ctrl-u` from a literal named key, so a modifier prefix
  always wins over the single-char fallback.
- An unparseable key name logs a warning and is ignored rather than aborting the
  whole file.

A malformed `keymap.toml` is an error: silently falling back to the defaults
would hide a typo until the reader wondered why a key did nothing.

### Actions

Every action has a stable name. The names the defaults use, grouped the way the
help pane groups them:

**Navigation** — `down` (`j`), `up` (`k`), `page-down` (`Ctrl-d`), `page-up`
(`Ctrl-u`), `top` (`gg`), `bottom` (`G`), `focus-left` (`h`/`←`), `focus-right`
(`l`/`→`), `next-room` (`Tab`), `prev-room` (`Backtab`), `open-room` (`Enter`).

**Composition** — `insert` (`i`), `append` (`a`), `new-line` (`o`), `send`
(`Enter` in insert), `kill-line` (`Ctrl-u`), `delete-word` (`Ctrl-w`), `esc`.

**Messages** — `edit-message` (`e`), `delete-message` (`d`), `delete-line` (`D`),
`react-to-message` (`r`), `reply-to-message` (`R`), `reply-in-thread` (`t`),
`open-attachment` (`O`), `toggle-reaction` (`Backtab`), `yank` (`y`), `paste`
(`p`), `undo` (`Ctrl-r`).
**Panels and search** — `toggle-help` (`?`), `toggle-room-info` (`A`), `search`
(`/`), `search-next` (`n`), `search-prev` (`N`), `enter-command` (`:`),
`shrink-pane` (`-`), `grow-pane` (`+`/`=`), `toggle-space` (`Space`),
`browse-space` (`S`), `join-from-preview` (`J`), `open-link` (`gx`),
`copy-link` (`gy`).

**Misc** — `mark-read` (`c`), `open-login` (`L`), `logout` (`Ctrl-x`), `quit`
(`q`), `force-quit` (`Q`), `redraw` (`Ctrl-l`), `resync`, `relogin`.

`resync` and `relogin` have **no default binding** — bind them if you want them
on a key:

```toml
[normal]
"ctrl-g" = "resync"
```

A handful of the actions above are declared and bindable but have no behaviour
wired up yet: `undo`, `delete-line`, `yank`, `paste`, `kill-line`,
`delete-word` and `toggle-reaction`. They can still be bound, and the help
palette lists them dimmed with a "not yet" tag; they currently do nothing.

The TUI deliberately does not put a modifier on `Esc`, `Ctrl-c`, or bare `q`:
`Ctrl-c` is handled outside the keymap as an unconditional escape hatch, and `q`
must always be able to leave Normal mode.
