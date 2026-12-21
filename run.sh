#!/usr/bin/env sh
set -eu

ROOT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
sh "$ROOT_DIR/build.sh"
exec "$ROOT_DIR/backend/target/release/sqlmongo" "$@"
