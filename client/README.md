# client

The web client: a plain web page, nothing to install. It is Rust compiled to WebAssembly; `web/index.html` only loads it.

Build with `../scripts/build-client.sh`; the host serves `web/`.

Now:

- Draws the host's frames on a canvas and acks each one once drawn.
- Sends mouse, wheel, keyboard and paste. Command on a Mac acts as Ctrl on the host.
- On touch screens, tap to click and drag to scroll; the keyboard button opens the phone's keyboard.
- Address bar, back, forward and reload. Reconnects on its own.

The connection sits behind a small `Transport` trait (`src/transport.rs`): a local WebSocket now, HP2P next.

Planned:

- Show the streamed window and the mirrored page together.
- Pair with a host by short code, one-time link or QR code, then pin the host's key.
- Adapt quality to the network, and send no video while the tab is hidden.
