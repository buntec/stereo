# Stereo desktop

A [Tauri](https://tauri.app) app around Stereo's web UI: a window showing the UI that a `stereo`
backend serves on loopback, like a browser tab would.

`just desktop-dev` builds the frontend and a debug backend, then opens the app. `just desktop-build`
packages it with a release backend under `desktop/src-tauri/target/release/bundle/`
(`macos/Stereo.app` on macOS). For a macOS disk image as well, run
`cd desktop && bun run build -- --bundles dmg` after `just desktop-build`. `just desktop-check`
lints and tests the launcher.

## Launcher

The `stereo-desktop` crate in `src-tauri/src/lib.rs` identifies Stereo through `/info`
and falls back to the page title for older backends.

**Which backend.** Two backends on the same data directory would race each other's database
writes and git syncs, so a `stereo` locks its data directory (`stereo.lock` in it) before it
touches a collection, and once it listens writes its port to `stereo.port` there; another `stereo`
on that directory exits with an error. On launch, the app opens the Stereo that has locked its data
directory (`STEREO_HOME`, else on macOS the launchd service's, else `~/.local/share/stereo`,
which on Windows is `%USERPROFILE%\.local\share\stereo`), waiting for one that is still starting
up. Otherwise it looks for a Stereo running on port 8005, the CLI's default, or on the port of the
launchd service, and opens it. The service's port and data directory come from its plist
(`~/Library/LaunchAgents/com.stereo.plist`): the `--port` and `--home` that `stereo install`
passes, or the `STEREO_PORT` and `STEREO_HOME` in its environment that the Home Manager module
(`nix/home-manager.nix`) sets. Otherwise it starts its bundled `stereo` (a Tauri sidecar) on port
8005, or on a free port if something else holds 8005, with that data directory, so it shows the
same collections as the CLI. Its backend stops when the app quits, or crashes (it's started with `--exit-with-stdin`, and
then ends its yt-dlp downloads too), and changes not yet synced with git are synced on its next
start, as after Ctrl-C. While the app runs, its Stereo is also at `http://localhost:8005` in a
browser. `STEREO_PORT` picks another port (and is then the only one looked at), and `STEREO_HOME`
another data directory, e.g. to try the bundled backend in development while another Stereo runs;
the backend also takes the other `STEREO_*` variables (apps opened from the Finder or Dock don't
see them).

A port that stays the same keeps the page's origin, and with it what the UI keeps in
localStorage (grid state, settings), across launches.

**One instance.** Launching the app again, e.g. a development build while a packaged one runs,
focuses the window of the one already running: the backend it started stops when it quits.

**Quitting on Unix** sends the backend `SIGTERM`, as Ctrl-C would, and waits up to 20 s for it to exit
before killing what is left of its process group. The backend stops its separate yt-dlp
process groups and, with `--tailscale`, removes its `tailscale serve` route before exiting.

**Quitting on Windows** ends the backend and everything it started at once, through the shell
plugin's job object. Unfinished downloads' temporary directories stay until the next start
deletes them, and a `tailscale serve` route isn't removed. If the app crashes, the backend sees
its stdin close, stops its downloads and deletes their directories itself.

Give the backend's child processes null stdin. On Windows a child that inherits the
launcher pipe can prevent shutdown while the backend reads stdin.

**WebSocket token.** A backend with `--ws-token` (`STEREO_WS_TOKEN`) wants it from the UI too, and
the webview's storage doesn't share the token a browser kept. The app checks, with a WebSocket
handshake, whether the backend wants one, and if so passes the UI the first it accepts of: the
app's own `STEREO_WS_TOKEN` (which its bundled backend inherits), the token last entered in the
app, and on macOS the launchd service's (from its plist). Failing those, the start page asks for
it; the app checks it and keeps it in its config directory.

The launcher intercepts the start-page form in `on_navigation` and passes the
accepted token to the UI in the `#stereo-token=` URL fragment.

**PATH.** Apps opened from the Finder or Dock get a minimal `PATH`, without e.g. Homebrew's
yt-dlp, so on macOS the backend gets the `PATH` of the user's login shell.

**Links.** `on_navigation` and `on_new_window` open external links in the default
browser. The Beatport dialog uses `openInBrowser`.

**Beatport** is connected from Stereo in a browser: it reads the browser's cookies, found by its
User-Agent, which the app's webview doesn't share, and Cloudflare's clearance only works with the
User-Agent of the browser that earned it. In the app, its dialog opens Stereo in the browser
instead (with the app's WebSocket token, if any), and the app picks up the connection when its
window gets focus again. **YouTube** connects from the app: with no browser to go by, the backend
looks for a login in every browser, and offers the ones it finds to pick from. Spotify connects
from the app as from a browser.

**Title bar.** On macOS, `TitleBarStyle::Overlay` lets the page draw under a transparent
title bar. The `.stereo-app` layout reserves the strip for window controls. The background
artwork fills the whole window on the start page and in the UI when `/info` lists the
`title-bar-overlay` feature (the app sets `data-title-bar`
on the page's root element: `overlay`, or `hidden` in full screen). An older Stereo's UI, which
doesn't, gets the native title bar. The strip moves the window, and a double-click on it does what
System Settings says (Desktop & Dock: zoom, minimize or nothing), from a script the app runs in
each page (`src-tauri/src/title_bar.rs`). That takes the only IPC the pages may use: moving,
zooming and minimizing the window (`capabilities/default.json`).

The app sets `window.__STEREO_DESKTOP__`; the UI checks it with `inDesktopApp` (`Utils.tsx`).

## Packaging

The justfile and release workflow copy the sidecar into `src-tauri/binaries/`.
`just bump` versions both crates.

Each target architecture needs its own bundled `stereo` binary. The release workflow
(`.github/workflows/release.yml`) builds the app on each platform it builds `stereo` for, and
adds the bundles to the release: a `.dmg` per Mac architecture, Windows `.msi` and setup `.exe`,
Linux `.deb`, `.rpm` and `.AppImage`.

On macOS the workflow signs the `stereo` binary, the app and its `.dmg` with a Developer ID and
notarizes them, using the secrets of the repository's `release` environment, which the workflow
lists: the Developer ID Application certificate as a `.p12` file and an App Store Connect API key
(App Store Connect › Users and Access › Integrations › Team Keys, Developer access). Both belong to
the team, not the app, so another app's can be reused. Without `MACOS_CERTIFICATE_P12` it ad-hoc
signs them and warns, and macOS refuses to open a downloaded app until it's allowed in System
Settings › Privacy & Security. A notarized app's ticket is stapled to it and the `.dmg`; the bare
`stereo` binary can't hold one, so Gatekeeper looks it up online. Locally, `just desktop-build`
signs with a Developer ID only when `APPLE_SIGNING_IDENTITY` names one.

`app-icon.svg` is the icon's source, Stereo's logo on a tile. After editing it, run
`cd desktop && bunx tauri icon app-icon.svg -o src-tauri/icons` and delete the generated
`android` and `ios` folders.
