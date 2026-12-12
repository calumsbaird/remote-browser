#!/bin/sh
# Run in a clean container: install the system's downloader and rb-host's two libraries, run
# install.sh from the release files at $1, and check the installed binary starts.
set -eu
base="$1"
if command -v apt-get >/dev/null; then
  apt-get update -qq && apt-get install -y -qq curl ca-certificates libxkbcommon0 libpixman-1-0 libgbm1 >/dev/null
elif command -v dnf >/dev/null; then
  dnf install -y -q curl libxkbcommon pixman mesa-libgbm >/dev/null
elif command -v pacman >/dev/null; then
  pacman -Sy --noconfirm --needed curl libxkbcommon pixman mesa >/dev/null
fi
grep PRETTY_NAME /etc/os-release
curl -fsSL "$base/install.sh" | RB_BASE_URL="$base" sh
"$HOME/.local/bin/rb-host" --version
"$HOME/.local/bin/rb-host" --help | head -3
