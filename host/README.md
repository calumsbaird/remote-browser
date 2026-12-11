# host

`rb-host`: runs a browser on your Linux machine and serves it to the web client.

Now:

- Starts Chrome or Chromium with its own profile, on its own Xvfb display where Xvfb is installed (headless otherwise, or with `--headless`). `--cdp` uses a browser that is already running.
- Streams the active tab as JPEG frames over the DevTools protocol, one frame in flight, so a slow link gets fewer, fresher frames.
- Applies mouse, wheel, keyboard and pasted text; back, forward, reload and the address bar. Follows new tabs.
- Serves the client and a WebSocket on `127.0.0.1:8080`, gated by a random token. One viewer at a time; a new one takes over.

The browser driver (`src/driver.rs`) takes messages from any transport. The local WebSocket (`src/server.rs`) is the first; HP2P will be the next.

Planned:

- Stream the whole window, not just the page, with hardware encoding where available.
- Mirror the page where that is faster and safe.
- Carry dialogs, permission prompts, file pickers and downloads across (dialogs are dismissed for now).
- Keep the browser on the internet only, with no access to the LAN, the host or other instances.
- Pair over HP2P.

Tests: `cargo test` runs the host end to end against a mock browser.
