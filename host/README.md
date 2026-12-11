# host

The binary that runs on your Linux machine.

Planned:

- Start isolated browser instances, each with its own display (X, Wayland or headless) and no shared state.
- Capture and encode the browser window, using hardware encoding where available and a good CPU path where not.
- Mirror the page where that is faster and safe, alongside the stream.
- Carry dialogs, permission prompts, file pickers and downloads across to the client.
- Accept input from paired clients only.
- Keep the browser on the internet only, with no access to the LAN, the host or other instances.

Connections use HP2P, the networking library.
