# AGENTS.md

Stereo is a music curation app for browsers and desktop. A collection is a SQLite file
of track metadata. The Rust backend serves the React UI, coordinates search across metadata
providers and matches tracks to YouTube. The frontend plays audio from `/audio/{yt_id}`,
downloaded and cached by the backend with yt-dlp.

## Commands

Run commands from the repository root. Development requires Rust, Bun, just and Git.

```sh
bun install              # install frontend dependencies (also via just init)
just dev                 # Vite on localhost:5174, debug backend on 8055
just build               # frontend and release backend
just test                # cargo test
just lint                # cargo clippy
just format              # both Rust crates and frontend/src
bun run build            # TypeScript and Vite production build
bun run lint             # ESLint
bun run test:ui          # Playwright
just desktop-check       # clippy and tests for the desktop launcher
```

Restart the backend after Rust changes. See [development](docs/development.md)
for data directories, Playwright setup, external-service tests and build options.

## Architecture

Read the relevant guide before changing a subsystem. For UI work, follow
[frontend conventions](frontend/AGENTS.md), including the Astryx CLI workflow.

| Task | Guide |
| --- | --- |
| Routing, WebSocket sessions, SQLite, file transfers, settings, Tailscale, updates | [Backend](docs/backend.md) |
| Providers, metadata fixups, YouTube matching, cookies, diagnostics | [Search](docs/search.md) |
| Audio cache, playback, progress, waveforms, tempo | [Playback](docs/playback.md) |
| Git locks, merges, reconnects, dynamic playlists and exports | [Sync](docs/sync.md) |
| React state, grids, navigation, theme, visual effects | [Frontend](docs/frontend.md) |
| Tauri launcher, browser integration and packaging | [Desktop](desktop/README.md) |
| Release binaries and Home Manager | [Nix](docs/development.md#nix) |

## Protocol sync

Keep both sides of the WebSocket protocol in sync by hand.

- Update `MsgClient` and `MsgServer` in `src/message.rs` and the corresponding
  `handle_msg` branches in `src/server.rs`.
- Mirror the shapes in `ClientMsg` and `ServerMsg` in `frontend/src/Types.tsx`.
  Update the sender and the reducer or other handler. Serde uses kebab-case
  string tags in the `type` field.
- Keep session handlers responsive. Spawn slow work and send an `InternalEvent`
  back to the session for state changes. Return the same React state object
  for ignored messages to avoid restarting work across the UI.

## Commits

Keep commit messages ultra concise. Omit `Co-authored-by` trailers.

## Maintaining this guide

Keep this file concise. Put implementation details in the relevant guide.
Add root instructions only for project-wide rules or recurring mistakes.
