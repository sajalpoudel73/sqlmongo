#!/usr/bin/env sh
# Builds the React UI into backend/static, then the Rust binary (UI is embedded in it).
set -eu

ROOT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

(cd "$ROOT_DIR/frontend" && npm ci && npm run build)
(cd "$ROOT_DIR/backend" && cargo build --release --locked)
echo "Done: $ROOT_DIR/backend/target/release/sqlmongo"
