#!/usr/bin/env bash
# Runs tests/runtime-probe.qml under a real Quickshell.
#
# The plugin's QML imports `qs.Commons` and `qs.Ui`, which the Omarchy shell maps
# to its own source tree when it loads a plugin. Run standalone there is no such
# mapping, so this script borrows the shell's via symlinks in a scratch copy.
# Symlinks rather than an import path override because Quickshell resolves `qs.*`
# relative to the config file's directory, not from a command line flag.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
plugin="$(dirname "$here")"
shell_src="${OMARCHY_SHELL_SRC:-/usr/share/omarchy/shell}"

if ! command -v quickshell >/dev/null; then
  echo "skip: quickshell is not installed" >&2
  exit 0
fi
if [[ ! -d "$shell_src/Commons" ]]; then
  echo "skip: no Omarchy shell sources at $shell_src" >&2
  exit 0
fi

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

# The probe config must sit in the same directory as the QML it loads so that
# `qs.*` resolves and so the plugin's own relative imports work.
cp -r "$plugin/." "$scratch/plugin"
mkdir -p "$scratch/probe"
ln -sfn "$shell_src/Commons" "$scratch/probe/Commons"
ln -sfn "$shell_src/Ui" "$scratch/probe/Ui"
ln -sfn "$scratch/plugin" "$scratch/probe/plugin"
cp "$here/runtime-probe.qml" "$scratch/probe/shell.qml"

# A fixed HOME/XDG_STATE_HOME would hide a real status.json; point them somewhere
# empty instead so the probe sees "no daemon" deterministically.
export XDG_STATE_HOME="$scratch/state"
mkdir -p "$XDG_STATE_HOME"

output="$(timeout 60 quickshell -p "$scratch/probe/shell.qml" 2>&1 || true)"
printf '%s\n' "$output" | grep -E '(PASS|FAIL|OK \||FAILED \|)' || true

if printf '%s\n' "$output" | grep -q '^FAILED |'; then
  echo "runtime probe failed" >&2
  exit 1
fi