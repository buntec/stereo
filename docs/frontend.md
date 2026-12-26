# Frontend

The UI lives in `frontend/src/` and uses React 19, TypeScript and Vite. See the
[frontend conventions](../frontend/AGENTS.md) before changing components.

## State and WebSocket

- **`App.tsx`** owns the main reducer, WebSocket connection and playback engine.
  The `Action` type in `Types.tsx` covers server messages and local actions. Return the
  same state object for ignored messages, such as heartbeat replies, to avoid
  restarting work across the UI.

- **`WebSocket.tsx`** reconnects, sends a heartbeat every 10 seconds and exposes
  fire-and-forget `sendMsg` and `requestReply`. Requests get an incrementing `id`.
  A matching reply with `partial: true` delivers progress and keeps the callback
  registered for the final reply.

## Grids and search results

- **`Grid.tsx`** wraps ag-Grid. `TracksGrid` uses the infinite row model and
  requests pages with `get-rows`. `App.tsx` looks up the playing row using
  `get-row-index`. `SearchResultsGrid` uses client-side rows and checks membership
  in the open collection with a batched `collection-contains-ids` request.
  `find-similar-tracks` (`similar.rs`) finds collection tracks that look like the same
  recording under another video, which `SearchResultWarning.tsx` lists beside Add.
  The same icon warns of a result whose `version_unconfirmed` video may be another
  version: `find_best_match` settles for one that names no version or another cut
  of the same mix (`VersionMatch::OtherCut`) when none names the expected one, and
  `MatchOrder` holds such results back briefly so a confirmed result can claim the video.
  `ChangeVideoDialog.tsx` searches YouTube via `search-youtube-videos` or looks up
  a pasted link. The `set-search-result-video` action replaces the match in
  client state and in a queue playing from the results. Multiple results can
  share a video. Keep row identity tied to `result_id` and the queue's position
  tied to its index (`current_index`, `queueIndex`). `GridScrollButtons.tsx`
  shows controls for the playing track and top of the grid, also bound to
  `c` and `t`. `useGridScrollState.ts` governs when the controls appear.

- The collection toolbar summarizes active column filters and non-default sorting
  beside the track count. Focus or hover for the full text. It stays hidden in
  search results, on narrow windows and when less than 8rem remains in the toolbar.
  `describeView` in `playlists.ts` also describes saved
  playlists, including their sort and limit, using the grid labels in `trackColumns.ts`.

## Navigation and theme

- **Navigation.** `NavBarControls` groups account connections, Tailscale pairing,
  health checks, theme and settings. `CollectionSelector` handles collections and
  repository remotes. It shows routine Git sync state as a status dot and groups
  actionable states with the menu through `GitSyncStatus.tsx` and `gitSync.ts`.
  Sync can start immediately, retry, or open the conflict dialog according to the
  report. The dialog tracks the conflict and repo it was opened for and closes when
  that conflict clears or changes. `ImportMenu` handles collection and YouTube
  imports. `Keyboard` defines shortcuts.

- **Theme** — `theme.ts`: Astryx's Neutral theme (`@astryxdesign/theme-neutral`) plus a few component overrides. Neutral names the Figtree font without loading it; it's self-hosted with Fontsource (`@fontsource-variable/figtree`), which registers it as `"Figtree Variable"`, so the theme's font stacks name that first.

See [sync](sync.md#dynamic-playlists) for saved views and playlist exports.

## Visual effects

- **Background and motion.** `.background-player` in `App.css` shows the current
  YouTube thumbnail. `App.tsx` applies the appearance settings as CSS variables,
  and `useBeatPulse.ts` updates `--beat` from the playback clock outside React.
  `DiscoBall.tsx` draws the hanging ball, hidden by default, in the theme's text
  color, filling one canvas `Path2D` for all tiles. It draws once when still, the
  default, and schedules redraws up to 60 Hz when rotating, including on
  high-refresh-rate displays. It fits the ball and cord below the title bar without
  changing the stored settings, and redraws when the device pixel ratio changes. CSS
  dims it behind grid rows and centered empty states. `SettingsMenu.tsx` exposes the
  artwork's visibility (also `b`), saturation, opacity, blur and pulse first, then the
  ball's visibility, rotation, size and cord length. Its Reset visual effects clears
  these and the speaker air, which are stored only as overrides of their defaults.
  Reduced motion disables rotation, pulsing and speaker air controls.

- **Speaker stacks.** `SpeakerStack.tsx` and `speakerStack.ts` fade in cabinets
  around the header's mirrored logos as volume increases. At zero they match the logo
  path for path. The optional beat-driven pressure waves use `useBeatPulse.ts`'s
  interpolated `playbackClock`. The canvas draws them outside React, using sine noise
  for turbulence to avoid repainting the SVG and running WebKit's software filter.
  `SettingsMenu.tsx` adjusts the effect, which defaults to off. The stacks overflow
  their fixed header boxes behind the UI. Preserve the stacking order (stacks at
  `z-index: -1`, artwork at `-2`) and `--speaker-stack-clearance` on wide screens.
  Header and toolbar controls use frosted glass over the stacks.

See [playback](playback.md) for the audio engine, progress updates and tempo.
