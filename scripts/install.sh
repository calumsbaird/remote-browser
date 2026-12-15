#!/bin/sh
# Installs rb-host, the remote-browser host, from the latest GitHub release. The web
# client serves this file at /install.sh, so the usual way is:
#   curl -fsSL https://<the web client's address>/install.sh | sh
# and it is also on each release:
#   curl -fsSL https://github.com/calumsbaird/remote-browser/releases/latest/download/install.sh | sh
# Settings (environment variables):
#   RB_VERSION      a release tag such as v0.1.0 [default: the latest release]
#   RB_INSTALL_DIR  where to put rb-host [default: ~/.local/bin]
#   RB_BASE_URL     where the release files are [default: the GitHub release]
set -eu

repo=calumsbaird/remote-browser
dir="${RB_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = Linux ] || die "rb-host runs on Linux only (this is $(uname -s))."
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) die "no rb-host build for $(uname -m) yet; build it from source (see the README)." ;;
esac

if [ -n "${RB_BASE_URL:-}" ]; then base="$RB_BASE_URL"
elif [ -n "${RB_VERSION:-}" ]; then base="https://github.com/$repo/releases/download/$RB_VERSION"
else base="https://github.com/$repo/releases/latest/download"
fi

if command -v curl >/dev/null 2>&1; then fetch() { curl -fsSL --proto '=https,http' -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then fetch() { wget -q -O "$2" "$1"; }
else die "needs curl or wget."
fi
if command -v sha256sum >/dev/null 2>&1; then sum() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then sum() { shasum -a 256 "$1" | cut -d' ' -f1; }
else die "needs sha256sum or shasum to check the download."
fi

name="rb-host-$arch-linux"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM
say "Downloading $name from $base"
fetch "$base/$name.tar.gz" "$tmp/$name.tar.gz" || die "download failed: $base/$name.tar.gz"
fetch "$base/$name.tar.gz.sha256" "$tmp/sum" || die "download failed: $base/$name.tar.gz.sha256"
want="$(cut -d' ' -f1 < "$tmp/sum")"
[ "$(sum "$tmp/$name.tar.gz")" = "$want" ] || die "the download does not match its checksum."
tar -xzf "$tmp/$name.tar.gz" -C "$tmp"

mkdir -p "$dir"
# Replace by rename, so a running rb-host keeps its old file.
cp "$tmp/$name/rb-host" "$dir/.rb-host.new"
chmod 755 "$dir/.rb-host.new"
mv -f "$dir/.rb-host.new" "$dir/rb-host"
say "Installed $("$dir/rb-host" --version 2>/dev/null || echo rb-host) to $dir/rb-host"

# rb-host needs three libraries that every desktop Linux, and anything that runs Chrome, has.
missing=""
if command -v ldd >/dev/null 2>&1; then
  missing="$(ldd "$dir/rb-host" 2>/dev/null | awk '/not found/ {printf " %s", $1}')"
fi
if [ -n "$missing" ]; then
  say ""
  say "rb-host also needs:$missing. Install them with one of:"
  say "  sudo apt install libxkbcommon0 libpixman-1-0 libgbm1        # Debian, Ubuntu"
  say "  sudo dnf install libxkbcommon pixman mesa-libgbm            # Fedora, RHEL"
  say "  sudo pacman -S libxkbcommon pixman mesa                     # Arch"
fi

# The host runs the Chrome installed here, else downloads Chrome for Testing, which never
# updates itself and whose sandbox AppArmor blocks on Ubuntu 23.10 and later. Google Chrome
# brings its package repository (so it updates with the system) and an AppArmor profile.
chrome=""
for b in google-chrome google-chrome-stable chromium chromium-browser microsoft-edge brave-browser; do
  command -v "$b" >/dev/null 2>&1 && { chrome="$b"; break; }
done
if [ -z "$chrome" ] && [ "$arch" = x86_64 ]; then
  say ""
  say "No Chrome is installed, so rb-host will download Chrome for Testing, which never updates."
  say "For updates and a working sandbox, install Google Chrome first:"
  say "  curl -fLO https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb && sudo apt install ./google-chrome-stable_current_amd64.deb   # Debian, Ubuntu"
  say "  sudo dnf install https://dl.google.com/linux/direct/google-chrome-stable_current_x86_64.rpm                                                  # Fedora"
elif [ -z "$chrome" ]; then
  say ""
  say "No Chrome or Chromium is installed. Install Chromium with your package manager first."
fi

case ":$PATH:" in
  *":$dir:"*) run=rb-host ;;
  *) run="$dir/rb-host"; say ""; say "$dir isn't on your PATH: add it, or type the full path as below." ;;
esac
say ""
say "Next:"
say "  $run                   start it; it shows a QR code and a code to pair your phone or laptop"
say "  $run service install   or keep it running in the background, also after a restart"
say "  $run doctor            check that Chrome, the display and the network are ready"
