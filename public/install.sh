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
#   RB_CHROME       yes, no or ask: install Google Chrome (x86_64, apt, dnf or zypper) when no
#                   Chrome or Chromium is installed [default: ask, if there is a terminal]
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
# updates itself and whose sandbox AppArmor blocks on Ubuntu 23.10 and later. Google Chrome's
# package adds Google's repository (so it updates with the system), an AppArmor profile and
# a setuid sandbox helper, so offer to install it.
chrome=""
for b in google-chrome google-chrome-stable chromium chromium-browser microsoft-edge brave-browser; do
  command -v "$b" >/dev/null 2>&1 && { chrome="$b"; break; }
done
[ -z "$chrome" ] && [ -x /opt/google/chrome/chrome ] && chrome=/opt/google/chrome/chrome
deb_url=https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb
rpm_url=https://dl.google.com/linux/direct/google-chrome-stable_current_x86_64.rpm
if [ "$(id -u)" = 0 ]; then as_root() { "$@"; }
elif command -v sudo >/dev/null 2>&1; then as_root() { sudo "$@"; }
else as_root() { return 1; }
fi
install_chrome() {
  if command -v apt-get >/dev/null 2>&1; then
    fetch "$deb_url" "$tmp/google-chrome.deb" || return 1
    chmod 644 "$tmp/google-chrome.deb"
    as_root apt-get install -y -q "$tmp/google-chrome.deb" </dev/null || return 1
  elif command -v dnf >/dev/null 2>&1; then
    as_root dnf install -y "$rpm_url" </dev/null || return 1
  elif command -v zypper >/dev/null 2>&1; then
    as_root zypper --non-interactive install "$rpm_url" </dev/null || return 1
  else
    return 2
  fi
}
if [ -z "$chrome" ] && [ "$arch" = x86_64 ]; then
  want="${RB_CHROME:-ask}"
  if [ "$want" = ask ]; then
    if (: </dev/tty) 2>/dev/null; then
      say ""
      say "No Chrome is installed. Google Chrome updates with the system and its sandbox works under"
      say "AppArmor; without it, rb-host downloads Chrome for Testing, which never updates."
      printf 'Install Google Chrome now (needs sudo)? [Y/n] '
      read -r reply </dev/tty || reply=n
      case "$reply" in [nN]*) want=no ;; *) want=yes ;; esac
    else
      want=no
    fi
  fi
  if [ "$want" = yes ]; then
    say "Installing Google Chrome"
    if install_chrome; then
      chrome=google-chrome
      say "Installed $(google-chrome --version 2>/dev/null | sed "s/ *$//" || echo "Google Chrome"); it updates with the system."
    else
      say "Couldn't install Google Chrome; rb-host will download Chrome for Testing instead."
    fi
  fi
  if [ -z "$chrome" ]; then
    say ""
    say "For updates and a working sandbox, install Google Chrome: run this installer again in a"
    say "terminal (or with RB_CHROME=yes), or:"
    say "  curl -fLO $deb_url && sudo apt install ./google-chrome-stable_current_amd64.deb   # Debian, Ubuntu"
    say "  sudo dnf install $rpm_url   # Fedora"
  fi
elif [ -z "$chrome" ]; then
  say ""
  say "No Chrome or Chromium is installed, and Google makes no Linux build for ARM: install"
  say "Chromium with your package manager."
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
