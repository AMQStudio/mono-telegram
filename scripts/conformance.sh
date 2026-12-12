#!/usr/bin/env bash
# Waist-2 B-MUST conformance for body-telegram.
# Authority (monoharness-conformance) lives in MonoHarness; this script never fakes a pass.
# Usage: MONOHARNESS_DIR=/path/to/MonoHarness scripts/conformance.sh [path-to-body-telegram]
set -euo pipefail
BIN="${1:-./target/release/body-telegram}"
if command -v monoharness-conformance >/dev/null 2>&1; then
  CONF=(monoharness-conformance)
elif [ -n "${MONOHARNESS_DIR:-}" ]; then
  CONF=(cargo run --quiet --manifest-path "$MONOHARNESS_DIR/crates/conformance/Cargo.toml" --bin monoharness-conformance --)
else
  echo "error: monoharness-conformance not on PATH and MONOHARNESS_DIR unset (dependency gate)" >&2
  exit 2
fi
exec "${CONF[@]}" body --target "$BIN" --target-arg --offline --level must
