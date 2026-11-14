#!/usr/bin/env bash
# Build the pure-Nexa HTTP server with no custom C glue.
# Compiles server.ts with nexa, then links the resulting object against the
# standard Nexa runtime (embedded Rust staticlib) -- the same runtime every nexa program uses.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
NEXA=${NEXA:-$ROOT/target/release/nexa}

# nexa writes temporary objects and links its embedded runtime automatically.
(cd "$ROOT" && "$NEXA" "$HERE/server.ts" -o "$HERE/http_server")
echo "built $HERE/http_server (pure TS, libc only, no custom glue)"
