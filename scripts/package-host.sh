#!/bin/sh
# Build a release tarball of rb-host for this machine's architecture, as the release workflow
# does: dist/rb-host-<arch>-linux.tar.gz and its .sha256. Build the web client first
# (scripts/build-client.sh) so the binary carries it. CI runs this in an old Debian
# (rust:*-bullseye) so the binary runs on any Linux with glibc 2.31 or later.
set -eu
cd "$(dirname "$0")/.."
[ -f client/web/pkg/rb_client_bg.wasm ] || { echo "Build the web client first: scripts/build-client.sh" >&2; exit 1; }
arch="$(uname -m)"
target="${CARGO_TARGET_DIR:-target}"
cargo build --release --locked -p rb-host
name="rb-host-$arch-linux"
rm -rf "dist/$name" && mkdir -p "dist/$name"
cp "$target/release/rb-host" LICENSE-MIT LICENSE-APACHE README.md "dist/$name/"
tar -C dist -czf "dist/$name.tar.gz" "$name"
(cd dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "dist/$name.tar.gz"
