# Development

Prerequisites: [Rust](https://rustup.rs), [Bun](https://bun.sh), [just](https://github.com/casey/just).
For playback you also need [yt-dlp](https://github.com/yt-dlp/yt-dlp).

```sh
bun install        # install frontend dependencies
just dev           # run the backend and Vite with frontend hot reload
```

`just dev` serves the UI at `http://localhost:5174` and keeps its data in `~/.local/share/stereo-dev`
(or `$STEREO_HOME`), so it doesn't touch your real collections or clash with a running Stereo.
Vite proxies `/ws`, `/audio` and `/collection-download` to the backend on port 8055
via the recipe's `STEREO_PORT` override. Restart the backend after Rust changes.
With `just dev-tailscale`, open `http://localhost:8055` and use the Tailscale button's pairing QR code.

Run `just` to list all recipes.

```sh
just build             # frontend + release binary
just install           # build and cargo install
just dev-tailscale     # serve a dev build on your tailnet, e.g. to test on a phone
just desktop-dev       # run the desktop app with a debug backend (see desktop/README.md)
just desktop-build     # package the desktop app
just desktop-check     # clippy and tests for the desktop launcher
just clean             # remove build artifacts and keep node_modules
just bump [part]       # bump the version, commit and tag it
```

Release builds embed `dist/` with `rust-embed` and `axum-embed`. `build.rs` builds
the frontend with Bun if `dist/index.html` is missing. In `--dev` mode Vite serves
the frontend separately.

## Checks

```sh
just test              # cargo test
just lint              # cargo clippy
just format            # cargo fmt + prettier
bun run build          # type-check and build the frontend
bun run lint           # eslint
```

Run a single Rust test with `cargo test <test_name>`.
`tests/scraper.rs` talks to the real services (Beatport, YouTube, …) and is ignored by default;
run it with `cargo test --test scraper -- --ignored`.

Browser tests use Playwright. They start Vite and mock the WebSocket and YouTube APIs, so they
don't read or modify real collections:

```sh
bunx playwright install chromium webkit   # once, skip chromium if an executable is configured
bun run test:ui
```

Set `PLAYWRIGHT_CHROMIUM_EXECUTABLE` to use an existing Chromium instead of Playwright's download.

Downloads come from `frontend/tests/fixture-server.ts` behind Vite's proxy because
Chromium bypasses Playwright routing for downloads. Tag tests with `@webkit` to
cover behavior that differs in WebKit, the desktop app's engine.

## Nix

`nix/package.nix` and `nix/desktop-package.nix` fetch the release's binaries and desktop
bundles (`.dmg`, `.deb`) rather than building from source. The release workflow's `nix` job
runs `scripts/update-nix-package.sh` to point them at a new tag and pushes that to `main`.
`nix/home-manager.nix` (`programs.stereo`, alias `services.stereo`) runs the backend as a
launchd agent labelled `com.stereo` like `stereo install`, or a systemd user service. Keep its
options in step with `settings.rs`. Home Manager wraps the agent's `ProgramArguments` in a
script, so the module passes the port and data directory as `STEREO_PORT` and `STEREO_HOME`,
where the desktop app reads them from the plist. On Linux it wraps the desktop app with them.
Unit fields use systemd's quoting (`systemdQuote`), not the shell's.

See the [architecture index](../AGENTS.md#architecture) for implementation guides.
