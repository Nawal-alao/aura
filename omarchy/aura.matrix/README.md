# Aura — Omarchy bar plugin

An unread badge and room list for [`aura-daemon`](../../crates/aura-daemon).
The daemon is the only thing that talks to Matrix; this plugin reads
`status.json` and writes one command to a Unix socket.

## What it shows

- A bar glyph that is always present, so the panel is always clickable, with a
  count badge when anything is unread.
- A popup listing rooms sorted the way the daemon sorted them, keyboard
  navigable with `j`/`k`/arrows, `g`/`G` to jump, `r` to refresh.
- Clicking a room tells the daemon to open and mark it read. Any attached
  `aura-tui` switches to it, so the bar is a way to drive more than one terminal.

The badge uses the bar's urgent colour when the unread count includes a mention,
so a mention cannot be mistaken for ordinary background noise.

## Requirements

- `aura-daemon` running and logged in. Without it the widget shows a quiet glyph
  and the panel explains why; that is the normal logged-out state, not an error.
- Omarchy's shell, for `qs.Commons` and `qs.Ui`.

## Install

Symlink rather than copy, so the plugin follows edits in this repository:

```sh
ln -s "$PWD" ~/.config/omarchy/plugins/aura.matrix
```

Then reload the shell. To try it without touching your config at all, run the
plugin's checks from here instead:

```sh
./tests/run.sh
```

## Settings

Set in `~/.config/omarchy/shell.json` under the widget's entry:

```json
{
  "aura.matrix": {
    "glyph": ""
  }
}
```

`glyph` overrides the bar icon. Leave it empty to use the built-in glyph, which
switches between an online and a disconnected shape.

## IPC

One command, written as a single newline-terminated object:

```json
{"cmd":"open","room_id":"!room:matrix.org"}
```

The daemon answers by broadcasting, so the writer gets no reply and does not need
one. The socket path follows the same rule as the Rust side: `$XDG_RUNTIME_DIR`,
falling back to `/tmp`.

## Tests

```sh
./tests/run.sh          # both suites
./tests/run.sh model    # Model.js only, needs node
./tests/run.sh runtime  # the QML only, needs quickshell
```

- `tests/model.test.mjs` covers `Model.js`: parsing `status.json`, a truncated
  file, and every field being absent.
- `tests/runtime-probe.qml` loads the real `BarWidget.qml` and `Panel.qml` under
  `quickshell -p` and asserts on live objects.

The runtime probe is the one that matters. `qmllint` does not instantiate
anything, so it misses the failure modes that actually render an empty panel: a
delegate whose type cannot resolve, a `modelData: modelData` self-binding that
delivers `undefined`, and an import that is unused in one file but breaks the
whole file when unresolvable. All three of those were real bugs here.

Run `qmllint` too, and compare the warning count with the first-party plugins
rather than expecting zero:

```sh
/usr/lib/qt6/bin/qmllint -I /usr/share/omarchy/shell ./*.qml
```

The remaining warnings are the same `Style.font.*` and dynamically-typed `bar`
lookups that the shell's own plugins produce. They come from `Style` being a
plain `QObject` singleton.