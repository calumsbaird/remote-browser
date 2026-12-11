#!/bin/sh
# Build the web client (Rust to WebAssembly) into client/web/pkg.
# Needs: rustup target add wasm32-unknown-unknown; cargo install wasm-bindgen-cli --version 0.2.130;
# clang; and wasm-opt from binaryen for a smaller file. Or run it in the build image, which has
# all of them:  ./scripts/build-client.sh --container
set -eu
cd "$(dirname "$0")/.."
if [ "${1:-}" = "--container" ]; then
  exec scripts/container.sh ./scripts/build-client.sh
fi
target="${CARGO_TARGET_DIR:-target}"
mkdir -p "${HOME:-/tmp}"
cargo build -p rb-client --target wasm32-unknown-unknown --profile web
wasm-bindgen --target web --no-typescript --remove-name-section --remove-producers-section --out-dir client/web/pkg "$target/wasm32-unknown-unknown/web/rb_client.wasm"
wasm=client/web/pkg/rb_client_bg.wasm
if command -v wasm-opt >/dev/null 2>&1; then
  before=$(wc -c < "$wasm")
  wasm-opt -Oz "$wasm" -o "$wasm.opt"   # features come from the module's target_features section
  mv "$wasm.opt" "$wasm"
  echo "wasm-opt: $before -> $(wc -c < "$wasm") bytes"
else
  echo "wasm-opt not found: the client is not size-optimized (use --container, or install binaryen)." >&2
fi
echo "Built client/web/pkg"
