#!/usr/bin/env bash
# Uses the window with real key events in a hidden Knead, away from the live
# desktop, and writes a picture of each page. Needs a built Knead checkout.
#
#   KNEAD_REPO=PATH dev/walkthrough.sh OUT_DIR
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
: "${KNEAD_REPO:?is the Knead checkout}"
out=$(realpath -m "${1:?usage: walkthrough.sh OUT_DIR}")
cargo build -q --manifest-path "$here/Cargo.toml"
target=$(cargo metadata --manifest-path "$here/Cargo.toml" --format-version 1 --no-deps | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')
export KNEAD_REPO BREADBUG=${BREADBUG:-$target/debug/breadbug-gui}
unset KNEAD_SHELL
export KNEAD_LOCKER=/bin/true
exec "$KNEAD_REPO/scripts/hidden.sh" "$here/dev/window.py" "$out"
