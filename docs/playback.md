# Playback

## Audio downloads, cache and analysis

- **`audio.rs`** — `GET`/`HEAD /audio/{yt_id}?key=…` downloads the track's audio with yt-dlp
  on first request and serves it from a size-limited cache with Range support; concurrent
  requests share one download, failures that may go away (403s from YouTube, network errors)
  are retried twice, and failures are remembered for a few minutes (30 s for those).

  If YouTube refuses the audio data with HTTP 403, the next attempt uses
  `--force-ipv4` without the usual delay. The same applies when yt-dlp warns that
  the player API returned 403 and ends with “Requested format is not available”
  or “Failed to extract any player response”. Either error alone is permanent.
  If no player response was available because the API connection failed, the
  backend handles the connection error reported in the warning.
  Switching to IPv4 goes through the scheduler and counts toward the limit of
  three attempts in five minutes.
  A further retry on IPv4 uses the usual backoff.

  When switching works, the backend starts downloads on IPv4 for one hour.
  Successes using that preference don't extend it. A forced IPv4 attempt has
  45 seconds to report its first download progress. After that, only the shared
  five-minute deadline applies. If IPv4 can't connect or either timeout expires,
  the backend clears the preference and lets yt-dlp choose the address family
  again on the next attempt. If an IPv4 fallback times out with no attempts left,
  the player still reports the original 403.

  Failed attempts log the original stderr. If YouTube keeps refusing downloads
  on the preferred IPv4 address, the backend clears the preference when the job
  runs out of attempts or time. The queue watcher retries after the cooldown.

  Each WebSocket session can send `set-audio-queue` with `yt_ids` in playback order.
  A list of up to three entries replaces that session's queue. Invalid ids are skipped.
  Sessions share a watcher and download for each wanted video. After the two short retries
  fail transiently, the watcher retries after each 30-second cooldown while the video is
  wanted. Permanent failures stop automatic retries. If a later manual download or
  playback request fails transiently, the watcher resumes retries. It also checks every
  five seconds for a file removed by another process and downloads it again.

  Three downloads can run at once. Each free slot goes to the waiting video with the
  best position in any session's latest queue. Current tracks come first, then next
  tracks, then third tracks. Manual downloads and open HTTP requests follow, then
  work started by HTTP requests that have since closed. Ties go to the oldest waiter.
  New queue entries check the disk concurrently. Lower priorities wait until higher
  priorities have a job, a cache hit or a remembered failure.
  Retry delays hold no slot. Each retry joins the waiting list again.

  Eviction skips every wanted video, even if the cache temporarily exceeds its limit.
  Disconnecting releases the session's queue. Removing the last reference stops the
  watcher and drops waiting work started solely for the queue. A running prefetch can
  finish unless a wanted video needs its slot. An open GET or HEAD or a manual
  download protects even a prefetch it joined. A request arriving during cancellation
  waits for cleanup and tries again. Cancellation clears progress via `AudioEvicted`
  and leaves no remembered failure.

  On Unix each transfer runs in a separate process group so cancellation and timeouts
  can stop a wrapper and its workers together. The backend stops downloads on shutdown,
  including SIGTERM, terminal hangup and the desktop launcher's stdin closing.
  On Windows each transfer runs in a job object (`job_object.rs`). However the transfer ends,
  the backend then ends every process left in the job, including children whose parent has
  already exited. If the backend is killed its downloads end too. `TMP` and `TEMP` point yt-dlp
  at the download directory. The standalone yt-dlp extracts itself there (30 MB) and can't clean
  up when killed. Deleting the directory is retried because Windows can keep a killed process's
  files open for a moment. If the backend is killed, the next start deletes it.

  Download progress (parsed from yt-dlp's `--progress-template` output) is broadcast to every
  WebSocket session as `MsgServer::AudioDownload`, with a snapshot of unfinished downloads on
  connect; while the playing track downloads, the footer's waveform shows it (filling up, or
  pulsing until the size is known).

  Without a runnable yt-dlp there's no audio key, and the client explains that playback needs
  it. The key is random per process and only sent to authenticated WebSocket clients in
  `BackendInfo`, since `<audio>` can't send the WS token; it also keeps other sites from
  triggering downloads.

  The cache lives in the OS cache dir (`Settings::audio_cache_dir`), not the data dir, which
  holds the synced git repos.

  Sessions also get the cached ids on connect (`AudioCached`), evictions (`AudioEvicted`) and
  how full the cache is after each download (`AudioCacheUsage`, the nav bar's
  `AudioCacheMeter.tsx`); `DownloadAudio` forces a download (retrying a remembered failure).

  `GetWaveform` returns a track's loudness overview, its beats (`beats.rs`: bass and high-band
  onsets, tempo by autocorrelation, beats by dynamic programming) and their tempo
  (`beats::tempo`, fitted over the whole track to a fraction of a BPM; computed from the
  cached beats on each request), decoded with Symphonia (`waveform.rs`, AAC/MP4 only; it skips
  the MP4 edit list's priming samples itself, which Symphonia doesn't) on first request and
  cached in the cache dir's `waveforms/`.

## Playback engine

- **Playback.** `AudioPlayback.ts` implements `PlaybackEngine` (`Playback.ts`) with
  one reused `<audio>` element. Its `ended` handler advances playback, so
  `PlaybackEvents.nextId` must agree with the reducer's `play-next-track` logic.
  Playback stops after three consecutive failures. While playing or buffering, `App.tsx`
  uses `nextIndex` to send the current and next two tracks whenever their ids or order
  change. Pausing keeps the last list, which is sent again on reconnect. Merely cueing
  the first track on page load sends nothing.
  `VolumeControl` squares the stored slider level for a perceptual scale. On iOS
  the browser manages volume, so Stereo offers mute. `useCanSetVolume` reads the
  probe after WebKit has had time to revert it. Register Media Session handlers
  again on `playing` and when the page becomes visible, clearing `seekbackward`
  and `seekforward` each time so iOS shows previous and next. Keep playback on
  the audio element so a YouTube iframe cannot override these handlers in WebKit.

## Progress and waveforms

- **Playback UI.** `AudioCache.ts` is an external store, fed by `audio-*` messages
  in `App.tsx`'s `wsOnMessage`. Each `AudioCacheButton` subscribes to its own
  track. `PlaybackProgress.tsx` owns the footer's once-a-second position updates
  and wraps `Waveform.tsx` with data from `useWaveform.ts`. `rowProgress.ts` applies
  position inline to the playing row's elements, and `getRowStyle` to rows rendered
  in between, at zero for a track other than the one last sampled. Keeping these updates out of the reducer, off the document root and
  out of stylesheets (WebKit restyles the whole page on any rule change, some 90 ms)
  prevents beat animation and disco ball stalls. `App.css` sets `min-height: 0` on
  Astryx's layout to avoid relaying out the grid on every change.

## Tempo

- **Tempo.** `BpmCheck.tsx` offers to save the measured BPM when the stored value
  is missing or differs by more than 0.5 BPM, allowing for half or double time
  (`tempo.ts`). `get-collection-track` and `update-bpm` both name the open
  collection. Recheck after switching collections and dismiss the old toast.
  Dismissals persist in localStorage. `TapTempo.tsx` (also Shift+T) compares taps,
  measured tempo and metadata. The taps live in `tapTempo.ts`, an external store.
  It fits the taps by least squares and resets on a new track or a two-second pause.

See [visual effects](frontend.md#visual-effects) for beat-driven animation.
