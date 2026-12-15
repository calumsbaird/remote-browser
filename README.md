# remote-browser

Your own browser, running on your own machine, that you can open from any device and that feels local.

> **Status: early.** The host streams a Chrome tab to a web page and takes mouse, keyboard, touch and paste, over a local port or from anywhere through HP2P pairing. Window streaming comes next.

## What it is

remote-browser runs a normal browser on a Linux machine you control. You use it from a plain web page on any device: phone, laptop or someone else's computer. Sites run on your machine, not on the device in your hand, so you log in once and your credentials stay in one place.

- **Runs on your Linux box.** The browser gets a display of its own (a private Wayland compositor built into the host, or Xvfb), so it works the same under X, Wayland or on a headless server, and stays off your desktop.
- **Used from a web page.** Nothing to install on the device you browse from.
- **Pixels and the page, mixed.** The whole window is streamed as the baseline, and the page itself is mirrored where that is faster and safe, so text stays sharp and canvas and video still work.
- **Peer to peer.** A session starts straight away through a connection manager on your own domain, then moves to the fastest path the network allows (same LAN, direct, hole punched, or relayed) without a pause. Every byte is encrypted end to end, so relays see only ciphertext.
- **Pair with a short code or a link.** A new device pairs once with a short code, a one-time link or a QR code, then the two ends pin each other's keys. No accounts.
- **Or just carry a security key.** Enroll the host with your YubiKey once (`rb-host key enroll`). After that, open the client on any device, choose **Use my security key** and touch the key: no code. This uses HP2P's security keys, so the connection manager can't connect in your place ([how it works](https://github.com/calumsbaird/hp2p#security-keys)).
- **Or be in your device group.** Pair the host once with a device in your [hp2p device group](https://github.com/calumsbaird/hp2p#device-groups) (`hp2p pair` with the host's code), and the host joins the group. The client joins too when it pairs with the host; once a root of the group signs it in (**Sign in with my security key**), it reaches every host in the group under **My group's hosts**, with no code. A device the group revokes is cut off on every host. `rb-host group` shows the group, `rb-host group leave` leaves it and `rb-host group off` keeps the host out of groups. Hosts join groups but never make one or hold a root.
- **Open source and self-hostable.** It works on your own domain with no shared service carrying your sessions.

Networking comes from [HP2P (Happy 2P Eyeballs)](https://github.com/calumsbaird/hp2p), a separate library that other projects can use on their own.

## Install

On the Linux machine the browser should run on (x86_64 or aarch64, glibc 2.31 or later, so Debian 11, Ubuntu 20.04, Fedora, Arch and newer):

```sh
curl -fsSL https://browser.csbaird.com/install.sh | sh
```

It downloads the `rb-host` binary for this machine from the latest [release](https://github.com/calumsbaird/remote-browser/releases), checks its SHA-256 and puts it in `~/.local/bin` (`RB_INSTALL_DIR` changes that, `RB_VERSION=v0.1.0` picks a release). If no Chromium browser is installed it offers to install Google Chrome or Brave, so the browser updates with the system and its sandbox works under AppArmor. The same script is on each release, at `https://github.com/calumsbaird/remote-browser/releases/latest/download/install.sh`. No Rust or build tools are needed. Besides Chrome, the binary uses three libraries that every desktop Linux and anything that runs Chrome already has: libxkbcommon, pixman and libgbm; the installer says how to add any that are missing.

```sh
rb-host                    # start it: shows a QR code and a code to pair a device
rb-host service install    # or run it in the background, started at login (systemd user service)
rb-host pair               # a code for another device, any time
rb-host status             # running? paired devices, and how each one is connected now
rb-host devices            # paired devices; rb-host unpair NAME forgets one
rb-host key enroll         # with a YubiKey: touch it here once, then on any device to connect
rb-host group              # the device group this host is in (it joins one when it pairs with a member)
                           # (needs fido2-tools; the key is set up once on the HP2P page)
rb-host doctor             # checks Chrome, its sandbox and libraries, the display, the network
rb-host run --save --listen 0.0.0.0:8080   # change a start option and keep it (rb-host config shows them)
```

The web client is built into the binary, so the local address works with no other files.

## Build from source

Building needs Rust, a C compiler, pkg-config, and the xkbcommon, pixman and GBM headers (`libxkbcommon-dev libpixman-1-dev libgbm-dev` on Debian and Ubuntu); VA-API, EGL and NVENC need no headers, as they are loaded when the host runs. Running needs nothing else: the host has its own Wayland compositor and H.264 encoder built in, so the browser gets a display of its own.

| `--display` | What it uses |
| --- | --- |
| `auto` (default) | The first that works of: `wayland`, `xvfb`, `headless`. |
| `wayland` | The host's built-in headless Wayland compositor ([Smithay](https://github.com/Smithay/smithay)). The browser window fills its one output, and the output is resized to match your screen. |
| `xvfb` | A private Xvfb display, if Xvfb is installed. |
| `headless` | Chrome's own headless mode. Some sites treat it differently. |

On the Wayland display the page is streamed as H.264 video and decoded in the viewer with WebCodecs. On Xvfb, or where the viewer cannot decode it (WebCodecs needs https or localhost), the page is sent as JPEG frames.

The host uses the machine's GPU where it can, and falls back to software where it cannot, so a machine with no GPU still works:

| | On the GPU | Fallback |
| --- | --- | --- |
| Drawing the display | OpenGL ES on a render node (`/dev/dri/renderD*`), with linux-dmabuf so the browser draws on the GPU too | pixman, in software; the browser draws in software |
| Encoding the video | VA-API on Intel and AMD; NVENC on Nvidia | [OpenH264](https://github.com/cisco/openh264), in software |

On a 2019 laptop (Intel UHD 630) playing 60 fps video, the GPU path shows 54 frames a second in the viewer for 57% of one CPU core, against 39 frames a second for 167% in software.

For the GPU path the user running the host needs access to `/dev/dri/renderD*` (the `render` group, or a desktop login), and the GPU's drivers: Mesa for drawing on Intel and AMD, with `intel-media-va-driver` (Intel, Broadwell and later) or Mesa's VA-API driver (`mesa-va-drivers`, AMD) for encoding; on Nvidia, the proprietary driver 470 or later, whose `libnvidia-encode` and `libcuda` NVENC loads. VA-API and NVENC are loaded when the host starts encoding, so a host built on one machine runs on another without them. `RB_GPU=/dev/dri/renderD129` picks the GPU to draw on (`none` draws in software), and `RB_ENCODER=vaapi`, `nvenc` or `software` picks the encoder; the log says which are in use.

The browser is the one installed on the machine: Google Chrome first, then Chromium, Microsoft Edge, Brave and Vivaldi. `--browser` picks another by name (`chrome`, `chromium`, `edge`, `brave`, `vivaldi`) or by path, and `--save` keeps it, so `rb-host run --browser brave --save` switches to Brave for good; `rb-host doctor` lists the others installed. Where there is none, the host downloads Chrome for Testing into `~/.cache/remote-browser` on first run, as Puppeteer and Playwright do (`--no-download` turns that off).

A browser from its package is the better choice: Google's and Brave's packages add their repository, so the browser updates with the rest of the system, and come with an AppArmor profile (and Chrome a setuid sandbox helper), so the sandbox runs on Ubuntu 23.10 and later, where AppArmor blocks the sandbox of a downloaded copy. Chrome for Testing never updates itself. When no browser is installed, the installer offers Google Chrome (x86_64; apt, dnf or zypper, with sudo) or Brave (through [Brave's own installer](https://brave.com/linux/), x86_64 and ARM). `RB_BROWSER=chrome` or `RB_BROWSER=brave` installs one without asking, also where another browser is installed, and `RB_BROWSER=no` skips it. By hand:

```sh
curl -fLO https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb
sudo apt install ./google-chrome-stable_current_amd64.deb          # Chrome on Debian, Ubuntu
sudo dnf install https://dl.google.com/linux/direct/google-chrome-stable_current_x86_64.rpm   # Chrome on Fedora
curl -fsS https://dl.brave.com/install.sh | sh                     # Brave, most distributions
```

A running browser keeps its version until it restarts, so restart rb-host (`systemctl --user restart rb-host` for the service) after the browser updates. The profile carries over between Chromium browsers of the same or a newer version. Google ships no Linux build of Chrome for ARM: there, use Brave or Chromium.

It runs as a normal headful browser with its own persistent profile (`--profile`), so logins stay between runs. It can't share your desktop Chrome's profile: Chrome no longer allows DevTools control of its default profile. The host drives it over a pipe, so no DevTools port is open, and stops it and its display when it exits.

```sh
./scripts/build-client.sh --container   # web client: Rust compiled to WebAssembly, in the build image (Podman or Docker)
cargo run --release -p rb-host     # prints a QR code, a pairing code and http://127.0.0.1:8080/#t=<token>
./scripts/package-host.sh          # a release archive in dist/, as CI makes them
```

From another device, scan the QR code, or open [browser.csbaird.com](https://browser.csbaird.com) and enter the pairing code (like `42-maple-otter`). The two ends then pin each other's keys, and that device reconnects by itself from then on. The panel shows the route in use (relay, direct, LAN or TURN) and its round trip. Pairing goes through the HP2P connection manager at `hp2p.csbaird.com` (`--worker` changes it); `--no-pair` keeps the saved pairings without offering a new code, `--no-hp2p` turns HP2P off, and `rb-host unpair all` forgets every paired device.

The build image (`Dockerfile`) pins Rust, wasm-bindgen-cli, clang, wasm-opt and wrangler, and CI builds in the same image. To build without it you need `rustup target add wasm32-unknown-unknown`, `cargo install wasm-bindgen-cli --version 0.2.130`, clang, and binaryen's `wasm-opt` for a smaller file. `scripts/container.sh` runs any command in the image, for example `scripts/container.sh wrangler deploy -c site/wrangler.jsonc` with `CLOUDFLARE_API_TOKEN` set. On every merge to main, CI writes the built site to the `deploy` branch, and Cloudflare Workers Builds deploys that branch to browser.csbaird.com ([site/deploy](site/deploy/README.md) has the settings).

On the host machine itself you can also open the printed local address (`rb-host status` shows it again). It serves on 127.0.0.1 only; the token in the address is needed to connect. `rb-host help` lists the commands and options.

Releases: pushing a `v*` tag makes CI build `rb-host` for x86_64 and aarch64 in Ubuntu 20.04 (so it runs on glibc 2.31 and later), check which libraries it links, install it with `install.sh` in clean Debian, Ubuntu, Fedora and Arch containers, and publish the archives, their checksums and `install.sh` as a GitHub release (`.github/workflows/release.yml`).

The page is full screen. The round button, which you can drag anywhere, opens a panel with the address bar, connection status, settings and docs.

Your browser's own tabs are the remote browser's tabs. Each native tab shows one remote tab, and its address shows the page: `https://browser.csbaird.com/#/https://example.com` opens example.com in a new remote tab, so bookmarks, history, the back and forward buttons and the tab title all work as usual. A reload or a dropped connection comes back to the same remote tab, and a duplicated native tab duplicates the remote page. When a page opens a new tab, a native tab opens for it (or, if the browser blocks that, a link to open it). The native tab on screen gets the pictures, and the remote window switches to its tab when you switch native tabs. The others carry on like background tabs in any browser and cost nothing to stream. All the native tabs of one browser share its one connection to the host. Opening the page with no address gives you the remote tab you used last. A remote tab that no native tab has shown for 30 minutes is closed, except the last one.

A new native tab opens on a start page rather than a blank one. It lists the tabs open on the host, to pick one up, and your profiles, to open a tab in one. A profile is a browser's own folder of logins, history and settings, with the browser it runs in: **New profile** makes one in any browser installed on the host (Chrome, Brave, Chromium, Edge, Vivaldi), and **Open Brave** (for each browser no profile uses yet) makes one in that browser and opens it. The host runs a browser for each profile that is open, each on a display and with an encoder of its own, so tabs in different profiles are drawn and streamed at the same time: two native tabs side by side, or two devices, each get live pictures. Within one profile, the native tab on screen gets the pictures, as before. The panel's **Profile** section moves the tab on screen to another profile (the same page, with that profile's logins) and makes a profile the default one, which new tabs and addresses with no profile open in; **Start page** and **New tab** are next to the keyboard button. A profile's browser starts the first time a tab is opened in it and runs until you quit it on the start page or the host stops. An address in a profile other than the default one carries it (`#p=Work&/https://example.com`), so bookmarks open in the right one. The profile called Default keeps the folder `--profile` names, and the others are folders under `~/.local/share/remote-browser/profiles/`, listed in `profiles.json` there.

`site/` deploys the same client as a static site on Cloudflare, which is what the pairing link opens. A page built locally can use another connection manager with `?worker=https://…`.

## Intent

See [INTENT.md](INTENT.md).

## Layout

| Folder | What goes there |
| --- | --- |
| [`proto/`](proto/) | The messages between host and client, shared Rust code used by both. |
| [`host/`](host/) | The binary that runs on your machine: starts the browser, captures and encodes the window, mirrors the page, and accepts input. |
| [`client/`](client/) | The web client, in Rust compiled to WebAssembly with a one-line JavaScript loader: shows the stream, sends input, and handles pairing. |
| [`worker/`](worker/) | A self-hostable connection manager and relay you deploy on your own domain (Cloudflare Worker by default). |

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
