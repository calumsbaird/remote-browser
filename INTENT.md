# Intent

Your own browser, running on your own machine, that you can open from any device and that feels local.

## Goals

1. **One browser, everywhere.** Log in once; open the same session from any device's web browser.
2. **Feels local.** No lag or blur you notice, even on a weak network.
3. **Safe by design.** Sites reach the internet only; only paired devices get in; site code stays off the client unless chosen.
4. **Anyone can run it.** Simple install on your own Linux machine and domain.

## Constraints

- Pages run on the host. The client is a plain web page.
- Open source and always self-hostable.
- The browser gets the vendor's normal security updates.
- Networking is peer to peer, through HP2P.

## Key decisions

- Stream the whole window as the baseline; mirror the page where that is faster and safe.
- Each instance gets its own display, so X, Wayland or headless doesn't matter.
- Must work well without a GPU.

## Open questions

- Will a normal browser on the host's own network avoid bot checks?
- How much of dialogs, file pickers and downloads can come across?
- Do security keys work from the client?
