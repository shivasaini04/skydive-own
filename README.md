# skydive-own

A small computer-use tool that lets an AI agent such as Claude see and control a Linux GNOME Wayland desktop over MCP.

**v0.1, experimental.** Built and tried on one Ubuntu laptop at 1920x1080. Other desktops, distributions and screen sizes are untested.

> This gives an AI agent control of your real mouse and keyboard. Use it only with an agent you supervise, and close anything private first.

## What is in it

- `hands` (`skyd`): a daemon holding one screen-cast and remote-desktop portal session. It takes frames and injects input over a local Unix socket ([API](docs/SOCKET_API.md)).
- `percept`: reads the focused window's accessibility tree (AT-SPI) as text with element positions.
- `mcp` (`skymcp`): an MCP server with `screen`, `read`, `act` and `batch_screens` tools. Actions run in batches.

## Requirements

- GNOME on Wayland with `xdg-desktop-portal`
- Rust (stable)
- `gst-launch-1.0` with the PipeWire source plugin
- `wl-copy` / `wl-paste` (package `wl-clipboard`), for typing non-ASCII text
- `xprop`, to correct window positions

## Run

```sh
cargo build --release
./target/release/skyd          # run from the repo root; approve the screen-share dialog once
```

The approval is saved in `hands/token.json`. Keep that file private.

Add the MCP server to your client, for example Claude Code:

```sh
claude mcp add skymcp -- "$PWD/target/release/skymcp"
```

## Limits

- The focused window can be guessed wrong. On GNOME Wayland, apps (Chrome especially) may report stale focus, and GNOME does not tell ordinary programs which window is in front. `read` then lists the other windows; pass `window` (part of its title) to `read` or `act`, and keep that window in front.
- In a simple form test it was slower than a browser extension. Use it for desktop apps, and a browser tool for websites.
- Text reading depends on each app's accessibility support.

MIT licensed.
