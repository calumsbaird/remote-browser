# remote-browser

Your own browser, running on your own machine, that you can open from any device and that feels local.

> **Status: early.** Nothing here runs yet. This repo is the layout for the work to come.

## What it is

remote-browser runs a normal browser on a Linux machine you control. You use it from a plain web page on any device: phone, laptop or someone else's computer. Sites run on your machine, not on the device in your hand, so you log in once and your credentials stay in one place.

- **Runs on your Linux box.** Each instance gets its own display, so it works on X, Wayland or a headless server.
- **Used from a web page.** Nothing to install on the device you browse from.
- **Pixels and the page, mixed.** The whole window is streamed as the baseline, and the page itself is mirrored where that is faster and safe, so text stays sharp and canvas and video still work.
- **Peer to peer.** A session starts straight away through a connection manager on your own domain, then moves to the fastest path the network allows (same LAN, direct, hole punched, or relayed) without a pause. Every byte is encrypted end to end, so relays see only ciphertext.
- **Pair with a short code or a link.** A new device pairs once with a short code, a one-time link or a QR code, then the two ends pin each other's keys. No accounts.
- **Open source and self-hostable.** It works on your own domain with no shared service carrying your sessions.

Networking comes from [HP2P (Happy 2P Eyeballs)](https://github.com/calumsbaird/h2p), a separate library that other projects can use on their own.

## Intent

See [INTENT.md](INTENT.md).

## Layout

| Folder | What goes there |
| --- | --- |
| [`host/`](host/) | The binary that runs on your machine: starts the browser, captures and encodes the window, mirrors the page, and accepts input. |
| [`client/`](client/) | The web client: shows the stream and mirrored page, sends input, and handles pairing. |
| [`worker/`](worker/) | A self-hostable connection manager and relay you deploy on your own domain (Cloudflare Worker by default). |

## Licence

Not chosen yet. See [LICENSE](LICENSE).
