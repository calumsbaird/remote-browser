#!/bin/sh
# Build the web client (Rust to WebAssembly) into client/web/pkg.
# Needs: rustup target add wasm32-unknown-unknown; cargo install wasm-bindgen-cli --version 0.2.130
set -eu
cd "$(dirname "$0")/.."
cargo build -p rb-client --target wasm32-unknown-unknown --profile web
wasm-bindgen --target web --no-typescript --remove-name-section --remove-producers-section --out-dir client/web/pkg target/wasm32-unknown-unknown/web/rb_client.wasm
echo "Built client/web/pkg"
