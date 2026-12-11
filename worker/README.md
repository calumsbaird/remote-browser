# worker

A connection manager and relay you run on your own domain.

Planned:

- Introduce the two ends of a session over HTTPS on port 443, so every session can start straight away.
- Relay encrypted traffic when no faster path works. It never sees content or keys.
- Ship as a Cloudflare Worker with a Durable Object by default, with a self-hosted equivalent for running without Cloudflare.

Nothing in this folder should hold account IDs, tokens or secrets. Use your own `wrangler` login and `wrangler secret`.
