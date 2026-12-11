# Deploy branch

CI writes this branch on every merge to `main` (see `.github/workflows/deploy-site.yml`): the web
client built in the build image, in `public/`, with this folder's `wrangler.jsonc` and
`package.json`. Don't edit it by hand: the next merge replaces it.

Cloudflare Workers Builds deploys it to browser.csbaird.com. Connect the repository on the
`remote-browser-site` Worker (Settings, Builds) with:

| Setting | Value |
| --- | --- |
| Git repository | `calumsbaird/remote-browser` |
| Branch | `deploy` |
| Build command | *(empty)* |
| Deploy command | `npx wrangler deploy` |
| Root directory | `/` |
| Builds for non-production branches | Off |
