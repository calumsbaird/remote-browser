#!/bin/sh
# Run a command in the build image (Dockerfile at the repository root), with Podman or Docker.
#   scripts/container.sh ./scripts/build-client.sh
#   CLOUDFLARE_API_TOKEN=... scripts/container.sh wrangler deploy -c site/wrangler.jsonc
# The repository is mounted at /src. Build output goes to target/container, separate from a
# build on the host, and files come out owned by you.
set -eu
cd "$(dirname "$0")/.."

if [ -n "${CONTAINER:-}" ]; then engine="$CONTAINER"
elif command -v podman >/dev/null 2>&1; then engine=podman
elif command -v docker >/dev/null 2>&1; then engine=docker
else echo "Needs podman or docker (or set CONTAINER)." >&2; exit 1
fi

# The tag follows the Dockerfile, so a changed Dockerfile builds a new image.
tag="rb-build:$(sha256sum Dockerfile | cut -c1-12)"
if ! "$engine" image inspect "$tag" >/dev/null 2>&1; then
  "$engine" build -t "$tag" -f Dockerfile .
fi

mkdir -p target/container-home
if [ "$engine" = podman ]; then user="--userns=keep-id"; else user="--user=$(id -u):$(id -g)"; fi
tty=""; [ -t 0 ] && [ -t 1 ] && tty="-t"

exec "$engine" run --rm -i $tty $user \
  -v "$PWD:/src" -w /src \
  -e HOME=/src/target/container-home \
  -e CARGO_TARGET_DIR=/src/target/container \
  -e CLOUDFLARE_API_TOKEN -e CLOUDFLARE_ACCOUNT_ID \
  "$tag" "$@"
