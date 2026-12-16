# host

`rb-host`: runs a browser on your Linux machine and serves it to the web client.

Now:

- Runs a browser for each profile that is open (`src/hub.rs`, `src/profiles.rs`): each on a display of its own and with a driver of its own, so tabs in different profiles stream at the same time. A viewer names its profile with `ToHost::Open`; the hub hands it to that profile's driver, starting the browser if needed, and replays what that driver has not seen (its size, whether it is on screen, the mirror).
- Starts Chrome or Chromium with its own profile, on its own Xvfb display where Xvfb is installed (headless otherwise, or with `--headless`). `--cdp` uses a browser that is already running.
- Streams the active tab as JPEG frames over the DevTools protocol, one frame in flight, so a slow link gets fewer, fresher frames.
- Applies mouse, wheel, keyboard and pasted text; back, forward, reload and the address bar. Follows new tabs.
- Mirrors the page as live DOM when the viewer turns it on (off by default; see below).
- Serves the client and a WebSocket on `127.0.0.1:8080`, gated by a random token. One viewer at a time; a new one takes over.

The browser driver (`src/driver.rs`) takes messages from any transport. The local WebSocket (`src/server.rs`) is the first; HP2P will be the next.

Planned:

- Stream the whole window, not just the page, with hardware encoding where available.
- Carry dialogs, permission prompts, file pickers and downloads across (dialogs are dismissed for now).
- Keep the browser on the internet only, with no access to the LAN, the host or other instances.
- Pair over HP2P.

## Page mirroring (experimental)

With "Mirror the page" on in the client's settings, the host sends the page's DOM instead of images, and the client rebuilds it locally.

- **Capture** (`src/capture.js`, driven by `src/mirror.rs`): the host creates an isolated world in the page (`Page.createIsolatedWorld`) and runs the capture script there, so the page's own scripts can't see it. It never calls `Runtime.enable` or `Runtime.addBinding`, which sites use to spot automation. The script sends a snapshot, then batched mutations, which the host collects with a long-polling `Runtime.evaluate`. It runs again after each top-level navigation and tab switch. The same file is shaped to work as a Manifest V3 content script, for the extension route with an existing Chromium browser.
- **What crosses**: elements, text, attributes, styles (including CSSOM edits, adopted sheets and open shadow roots), form values (passwords masked), scroll positions, and the boxes of things it can't mirror. Images, fonts and stylesheets are read from what the page already loaded (`Page.getResourceContent`); the client never fetches from the site.
- **Safety in the client**: the page is rebuilt in an iframe sandboxed without scripts, under a policy that allows only `blob:` and `data:` images and fonts. Every tag and attribute goes through `rb_proto::mirror`'s sanitizer: no scripts, event handlers, frames' sources, forms' actions or links' targets.
- **Input**: a click goes back as "this node, at this offset". The host finds the node's box and sends a real mouse event there. Scrolling happens locally and the host follows. Keys go through the usual path.
- **Fallback**: canvas, video, audio, embedded frames and plugins are sent as blank boxes. While one of at least 64×64 is on screen, or capture stops, the client switches back to images.

Not yet tried against real Chrome (the tests use a mock browser and jsdom). To check on a real machine: turn mirroring on, and see that pages render, clicks and typing land, images and fonts show, and that nothing in the page notices (for example on a bot-detection test page).

Tests: `cargo test` runs the host end to end against a mock browser, mirroring included. `node --test host/tests/capture.test.mjs` tests the capture script in jsdom (needs `npm install jsdom`, with `NODE_PATH` pointing at it).
