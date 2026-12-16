# Backend

The `stereo-backend` crate in `src/` builds the `stereo` binary.

`main.rs` wires the axum router. Each client uses one WebSocket at `/ws` for app
operations. HTTP serves the frontend, `/audio/{yt_id}`, `/collection-download/{token}`
and `/info`. The desktop app reads the name, version and feature flags from `/info`.
The CLI provides `version` and macOS launchd commands `install`, `uninstall` and
`restart`.

## WebSocket sessions

- **`message.rs`** defines the protocol. See [Protocol sync](../AGENTS.md#protocol-sync) when changing it.
- **`server.rs`** owns per-connection `SessionState` in `handle_socket`, including the
  DB pool, active collection and repo, and in-flight tasks. `handle_msg` processes one
  message at a time. Spawn slow work and send an `InternalEvent` back to the session
  when it needs to update state. Handler errors produce a notification and, for requests
  with a `MsgClient::request_id`, an `ErrorReply`. `send_loop` drains up to 100
  available messages into a JSON array per frame.

  The receive loop queues `Disconnected` after the last client message. Cleanup releases
  the audio queue and drops the session's SQLite handle. Background writes keep their
  own handles. A URL import uses the collection selected when the request arrived and
  schedules its sync even if the socket closes before the download finishes. Only the
  collection refresh needs a live session.

## Collections and file transfers

- **`db.rs`** handles SQLite access via `sqlx`. Collections are single-table
  SQLite files. `get_rows`, `count_rows` and `get_row_index` implement pagination,
  sorting and filtering for ag-Grid's infinite row model. Protocol types
  `FilterModel` and `SortModelItem` mirror the grid's filter and sort shapes.

- **`collection_download.rs`** lets the collection menu download the open collection's
  file. `PrepareCollectionDownload` snapshots it with `VACUUM INTO` into a temp file and
  replies with a random token, single use and valid for two minutes, which stands in for
  the WebSocket token in a plain link. `GET` streams and deletes the file, `HEAD` leaves
  the token. The desktop app offers the link in `CollectionDownloadDialog.tsx`, since its
  webview has no downloads and WebKitGTK blocks a window opened outside a click.
  The reverse, `ImportCollectionDialog.tsx`, sends a picked file base64-encoded in
  `ImportCollection`, naming the repo it was opened for, and keeps the file until the
  reply. `db::import_collection` refuses WAL-mode files (their `-wal` isn't uploaded),
  validates the file in a temp dir, copies it with `VACUUM INTO` to a temp file in the
  repo and moves that into place without overwriting. WebSocket frames may be as large
  as messages (64 MiB) to leave room for it.
- **`tracks_file.rs`** is the JSON format for sharing tracks between users: the Export
  menu's "JSON file" sends the selection or view in `PrepareTracksDownload`, served like
  a collection download by `collection_download::prepare_file`. `ImportJsonDialog.tsx`
  parses the file and sends it in `ImportTracks` (as a value, not a string, which escaping
  would enlarge past the message limit) for the open collection, which skips tracks it
  already has. Ratings and play history are optional on both sides.

See [sync](sync.md) for repository locks, merges and playlists.

## Settings and remote access

- **`settings.rs`** — CLI args via `clap`, also settable via env vars (`STEREO_HOME`,
  `STEREO_HOST`, `STEREO_PORT`, `STEREO_ALLOWED_ORIGINS`, `STEREO_WS_TOKEN`,
  `STEREO_CACHE_DIR`, `STEREO_AUDIO_CACHE_LIMIT_GB`, `STEREO_YT_DLP`, `STEREO_DEV`,
  `STEREO_TAILSCALE`). Binding to a non-loopback host or allowing a remote origin requires a
  WebSocket token.

- **`tailscale.rs`** — `--tailscale`: `main.rs` opens a second listener on an ephemeral
  loopback port and `tailscale serve --bg --https=<port>` proxies the tailnet's HTTPS name to
  it (TLS by Tailscale). Requests on that listener carry the `server::Tailnet` extension: its
  WebSockets must come from the tailnet origin and present the tailnet token (`--ws-token`,
  else one generated into the data dir's `tailnet-token`) or a pairing code, whatever the main
  listener allows — the listener, not a forwarded header, tells tailnet traffic apart, since
  `tailscale serve` connects from loopback.

  Pairing: `CreatePairingCode` issues a random code (single use, 2 min, at most 16 pending);
  the nav bar's `TailscaleButton` shows it as a QR code of `<tailnet
  url>/#stereo-pair=<code>`, the page connects with a `stereo.pair.<code>` subprotocol and is
  sent the token (`AuthToken`), which it keeps in localStorage.

  Codes are ten characters of Crockford base32, short enough to type: a Home Screen web app on
  iOS has its own storage, without Safari's token, and the camera opens a scanned link in
  Safari, so a tailnet connection with neither token nor code is closed with 4402
  (`SIGN_IN_REQUIRED`) and the page asks for the code (`PairingSignIn.tsx`), which the
  Tailscale button shows under the QR code. The page offers the code on every reconnect until
  the token arrives; a rejected code is told apart from an unreachable backend by an upgrade
  closed with code 4401 (`PAIRING_REJECTED`), since browsers can't see a failed handshake's
  status. The main listener still answers a missing token with a 401, which the desktop
  launcher checks for.

  The Serve config is machine-wide: stereo refuses a port whose root route serves anything
  else and removes only the root handler it created (`--set-path=/ off`, leaving other
  subpaths on the port alone).

  Each tailnet port has a lease, `tailscale-routes/<port>` in the data dir, locked while its
  stereo runs and recording the route it created: a crashed run's route (on an old ephemeral
  loopback port, or another tailnet port) is taken over, a running one's never, and a second
  stereo on the same port with the same data dir is refused. It rechecks every 30 s, and
  SIGINT/SIGTERM remove the route. Status (`TailscaleStatus`: starting/serving/error) goes to
  every session as `MsgServer::Tailscale`. Adapted from btmux's `tailscale.rs`.

## Update checks

- **`update_check.rs`** asks GitHub's latest-release API once a day (hourly retries
  after a failure) whether a newer release is out. The result is saved in the data
  dir's `update_check.json`, so restarts don't check again within the day, and goes
  to every session as `MsgServer::UpdateCheck`, with any failure since as
  `refresh_error` (`is_stale` once the result is two days old, which turns the icon
  into a warning). Versions it can't compare and URLs other than the repo's release
  pages are refused, from the API and the file alike. Waits are measured by the wall
  clock in steps of at most five minutes, since Tokio's timers stop while the system
  sleeps. The card's "Check now" sends `CheckForUpdates`, which wakes the loop (at most
  one fetch a minute, for GitHub's rate limit) and is answered with the status after it.
  `UpdateIndicator.tsx` shows it as an icon beside the version number. Its
  card opens on hover, focus, a tap or a press of the button (`useHoverCard`'s
  `show()`; a controlled HoverCard's `false` would block hover).
