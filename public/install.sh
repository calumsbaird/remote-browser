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
#   RB_BROWSER      chrome, brave, no or ask: install Google Chrome (x86_64; apt, dnf or zypper)
#                   or Brave (Brave's own installer) for rb-host to run [default: ask, when there
#                   is a terminal and no Chromium browser is installed]. RB_CHROME=yes is chrome.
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

# The host runs the browser installed here (Google Chrome first, then Chromium, Edge, Brave,
# Vivaldi), else downloads Chrome for Testing, which never updates itself and whose sandbox
# AppArmor blocks on Ubuntu 23.10 and later. Google Chrome's and Brave's packages add their
# repository (so the browser updates with the system) and an AppArmor profile, so offer one.
installed_browser() {
  for b in google-chrome google-chrome-stable /opt/google/chrome/chrome chromium chromium-browser \
    microsoft-edge microsoft-edge-stable brave-browser brave /opt/brave.com/brave/brave vivaldi vivaldi-stable; do
    if command -v "$b" >/dev/null 2>&1; then echo "$b"; return 0; fi
  done
  return 1
}
has_brave() { command -v brave-browser >/dev/null 2>&1 || [ -x /opt/brave.com/brave/brave ]; }
has_chrome() { command -v google-chrome >/dev/null 2>&1 || [ -x /opt/google/chrome/chrome ]; }
deb_url=https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb
rpm_url=https://dl.google.com/linux/direct/google-chrome-stable_current_x86_64.rpm
if [ "$(id -u)" = 0 ]; then as_root() { "$@"; }
elif command -v sudo >/dev/null 2>&1; then as_root() { sudo "$@"; }
else as_root() { return 1; }
fi
install_chrome() {
  [ "$arch" = x86_64 ] || { say "Google makes no Linux build of Chrome for ARM."; return 1; }
  if command -v apt-get >/dev/null 2>&1; then
    fetch "$deb_url" "$tmp/google-chrome.deb" || return 1
    chmod 644 "$tmp/google-chrome.deb"
    as_root apt-get install -y -q "$tmp/google-chrome.deb" </dev/null || return 1
  elif command -v dnf >/dev/null 2>&1; then
    as_root dnf install -y "$rpm_url" </dev/null || return 1
  elif command -v zypper >/dev/null 2>&1; then
    as_root zypper --non-interactive install "$rpm_url" </dev/null || return 1
  else
    say "No apt, dnf or zypper here to install Google Chrome with."
    return 1
  fi
}
# Brave's own installer adds its repository on apt, dnf, zypper, pacman and more, x86_64 and ARM.
install_brave() {
  fetch https://dl.brave.com/install.sh "$tmp/brave-install.sh" || return 1
  sh "$tmp/brave-install.sh" </dev/null || return 1
}

# RB_BROWSER: chrome or brave installs that browser; no skips; ask (the default) asks when no
# browser is installed. RB_CHROME=yes|no is its older name.
want="${RB_BROWSER:-}"
case "${RB_CHROME:-}" in yes) [ -n "$want" ] || want=chrome ;; no) [ -n "$want" ] || want=no ;; esac
want="${want:-ask}"
case "$want" in chrome | brave | no | ask) ;; *) die "RB_BROWSER takes chrome, brave, no or ask (not $want)." ;; esac
current="$(installed_browser || true)"
if [ "$want" = ask ] && [ -z "$current" ]; then
  if [ "$arch" = x86_64 ]; then default=1; else default=2; fi
  if (: </dev/tty) 2>/dev/null; then
    say ""
    say "rb-host needs a Chromium browser and none is installed. Installed from its package, it updates"
    say "with the system and its sandbox works under AppArmor; otherwise rb-host downloads Chrome for"
    say "Testing, which never updates. Install one now (needs sudo)?"
    [ "$arch" = x86_64 ] && say "  1) Google Chrome"
    say "  2) Brave"
    say "  3) Neither"
    printf 'Choose [%s]: ' "$default"
    read -r reply </dev/tty || reply=3
    case "${reply:-$default}" in 1) want=chrome ;; 2) want=brave ;; *) want=no ;; esac
  else
    want=no
  fi
fi
case "$want" in
  chrome) label="Google Chrome"; has=has_chrome; ins=install_chrome ;;
  brave) label="Brave"; has=has_brave; ins=install_brave ;;
  *) label="" ;;
esac
if [ -n "$label" ]; then
  if $has; then
    say "$label is already installed."
  else
    say "Installing $label"
    if $ins; then
      say "Installed $label; it updates with the system."
    else
      say "Couldn't install $label."
    fi
  fi
fi
now="$(installed_browser || true)"
if [ -z "$now" ]; then
  say ""
  say "No browser is installed, so rb-host will download Chrome for Testing, which never updates. To"
  say "install one, run this installer again in a terminal, or with RB_BROWSER=chrome or RB_BROWSER=brave."
elif [ "$want" = brave ] && has_brave && ! printf '%s' "$now" | grep -q brave; then
  say ""
  say "rb-host picks $now ahead of Brave. To use Brave: rb-host run --browser brave --save"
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
