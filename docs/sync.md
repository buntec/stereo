# Repository and playlist sync

## Git and reconnects

- **`git.rs`** manages repositories under `~/.local/share/stereo/gitrepos` by default.
  A repo may track a Git remote. `schedule_git_sync` in `server.rs` coalesces edits
  into a sync five minutes after the first change. Startup sync picks up uncommitted
  changes. Selecting a repo (`SetRepo`) checks for and applies upstream changes before
  its collections are listed. A page reconnecting to the repo it had (`resume`, e.g.
  after a phone's screen was locked) skips that if a sync found the repo in step with
  its remote within an hour (`git::in_step_since`), and reopens its collection at once.
  A sync under way clears that record, so the selection takes the repo lock and asks
  again before listing. Scheduled syncs report to every session with the repo
  (`RepoStatus`), and an update sync's result goes only to a session still on its repo
  (`repo_sync_task` names it). The client drops messages sent while a lost connection is
  down (`WebSocket.tsx`), as the new session has yet to select a repo, and says so for
  changes (`UNSENT_CHANGES`). On a page's return it checks a connection that still looks
  open with a heartbeat. The repo lock guards DB writes, commits and merges. A separate
  network lock serializes fetch and push, so background sync can drop the repo lock
  before waiting on the network. Both locks are process-local. Diverged collections are
  merged per track and field. Play counts add up both sides' plays since the merge base, so Stereo
  commits as `Stereo on <hostname>` with a per-clone id (`stereo.authorId` in the clone's
  config): otherwise two clones' identical commits would be one. `data_dir.rs` locks
  `stereo.lock` before any repo is opened and records the listening port in
  `stereo.port` for the desktop app.

## Dynamic playlists

- **`playlists.rs`** and **`playlist_sync.rs`** manage dynamic playlists. A saved view
  stores a collection filename, grid filters and sort order, and an optional limit
  in the repo's `playlists.json`. Git force-stages that file because older repositories
  only allow `*.db`, and merges diverged edits per playlist. Exports replace the linked
  Spotify or YouTube playlist's contents in place. The data directory's
  `playlist_sync.json` records content hashes, times and errors per machine.
  An open tab requests automatic sync every few minutes. The backend skips unchanged
  views and throttles automatic checks to once an hour. The in-flight guard keeps
  two tabs from syncing the same playlist to the same service concurrently.

- **Dynamic playlists** — `PlaylistMenu` (collection toolbar) opens/saves views and shows when
  the grid differs from the active one ("modified"). "No playlist" and "Reset filters and
  sorting" leave the active playlist for the default view. Switching collections also
  resets the view of an active playlist, discarding unsaved changes. Without
  an active playlist, filters and sorting carry over. Column layout always stays the same.
  Opening another playlist switches to its collection and applies its filters and sorting
  to the grid and to the saved grid state used when the grid mounts.
  `PlaylistsDialog` edits a playlist and its Spotify/YouTube exports.
