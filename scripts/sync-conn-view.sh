#!/bin/sh
# Copy HP2P's connection views (worker/public/conn-view.js, conn-view.css, netcheck.js) into
# client/web/conn, from the HP2P commit Cargo.toml pins. Run it after bumping that commit.
set -eu
cd "$(dirname "$0")/.."
rev=$(sed -n 's/^hp2p = .*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml)
base="https://raw.githubusercontent.com/calumsbaird/hp2p/$rev/worker/public"
# Each file opens with where it came from. That also means a copy never shares its bytes
# with an earlier upload that was stored under the wrong content type.
for f in conn-view.js conn-view.css netcheck.js; do
  { printf '/* From calumsbaird/hp2p@%s worker/public/%s (scripts/sync-conn-view.sh). */\n' "$rev" "$f"
    curl -fsSL "$base/$f"; } > "client/web/conn/$f"
done
echo "client/web/conn now from calumsbaird/hp2p@$rev"
