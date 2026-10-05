#!/usr/bin/env bash
# Runs the plugin's test suites.
#
#   ./run.sh          both
#   ./run.sh model    Model.js under node
#   ./run.sh runtime  the QML under quickshell
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
what="${1:-all}"
status=0

run_model() {
  if ! command -v node >/dev/null; then
    echo "SKIP | model | node is not installed"
    return 0
  fi
  echo "--- Model.js ---"
  node "$here/model.test.mjs" || status=1
}

run_runtime() {
  echo "--- QML runtime ---"
  "$here/run-runtime-probe.sh" || status=1
}

case "$what" in
  model) run_model ;;
  runtime) run_runtime ;;
  all) run_model; run_runtime ;;
  *)
    echo "usage: $0 [model|runtime|all]" >&2
    exit 2
    ;;
esac

exit "$status"