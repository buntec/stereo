# Search and metadata

## Providers and YouTube matching

- **`scraper.rs`** — search backends. Beatport, SoundCloud, Volumo, Traxsource, Spotify
  (`spotify.rs`) and Apple Music (`apple_music.rs`) are queried in parallel and interleaved
  (`interleave`) into candidate `RawTrack`s with metadata (artist/label/bpm/key/release date),
  which are then matched against YouTube search results (`find_best_match`/`score_match`,
  resolved concurrently and de-duplicated by YouTube id in `stream_matched_tracks`) since
  actual playback comes from YouTube. A failing backend is reported to the client as a warning
  rather than silently yielding fewer results.

  Track matching and the video picker share `yt_search`. Across sessions, `YT_SEARCHES` starts
  lookups at least 300 ms apart. This interval is an estimate. YouTube publishes no limit. Concurrent
  lookups for the same query and limit share non-empty results. The in-memory cache holds up to
  5,000 such results for six hours.

  YouTube may refuse a network's IPv6 address (403 or 429) while its IPv4 address works, so
  refused searches are retried over IPv4, which is then preferred for an hour
  (`with_ipv4_fallback`). If the refusal persists, uncached lookups fail without contacting
  YouTube for five minutes from the last refusal, even after a network change. Lookups already
  in flight skip retries with another address or YouTube client during the pause. Only a
  successful request started after that refusal can end the pause early. **Health check** always asks
  YouTube directly via `yt_search_simple`, so running it after switching networks can resume
  searches. `MatchFailures` counts failed track lookups and reports them in one warning. After
  `YT_MAX_FAILURES` in a row the search stops, since no source's tracks can be shown without
  YouTube.

  Label and artist searches, and latest releases, fetch each source's catalog for the name
  instead of searching text: `Credit` and `pick_credit` resolve the name to the source's label
  or artist, preferring an exact name over one with a disambiguator or a label suffix such as
  "Records" (and searching again without the suffix if needed). Traxsource's `/label/…` and
  `/artist/…` pages are Cloudflare-challenge-protected, so they're loaded through
  `/scripts/builder.php`, the site's in-page navigation route, paging past pre-orders;
  Volumo's come from `/api/v1/contributors/{recordlabel,artist}` and the track list's id
  filters.

  Traxsource's Cloudflare rule answers more than about 17 requests in ten seconds with a 429,
  so every Traxsource request goes through `TX_THROTTLE`, which waits out a 429 and retries;
  fixups go on without Traxsource after `TX_FIXUP_DEADLINE` rather than queue behind other
  searches. Found labels and artists are cached for a day, names Traxsource lacks for an hour
  (`TX_CREDIT_PATHS`).

  Latest releases go through the names separately for each source (`source_new_releases`) and
  match each one's tracks as they come, so a slow source doesn't hold up the others; the
  results grid sorts them by release date, and failures are reported once at the end.

  Text, label and artist searches don't wait for every source: each source's first request is a
  pending page of its `Catalog`, and `interleave` takes candidates from whichever have answered.
  Each page fetch reports failures directly, even while YouTube matching has a full buffer.
  Reaching the result limit cancels outstanding page fetches without a warning, so a source
  still waiting for its first page may contribute nothing.

  `MatchOrder` gives a confirmed version priority over an unconfirmed match for the same video
  through the next 12 candidates. If the search waits three seconds for more candidates with no
  YouTube lookups left in the ordered buffer, it releases held results. A slow lookup can
  still have a completed confirmation queued behind it, so the hold continues in that case.

  In label and artist searches each source's catalog is a `Catalog`, fetched a page at a time
  as the search uses up candidates (many have no YouTube video or duplicate another source's),
  up to 3× the limit per source. Spotify and Apple Music can't list a label
  (`CATALOG_SOURCES`), so label searches and latest releases skip them and the search box
  marks them unavailable there.

  Shazam provides "similar songs" searches (a collection track is found on Shazam through its
  Apple Music id, which Shazam maps to its own); `fixup_track` fills in missing metadata from
  Beatport/Traxsource/Volumo.

  Beatport is scraped via its embedded `__NEXT_DATA__` JSON (no official API); SoundCloud
  requires first fetching a client_id from SoundCloud's own JS bundle. `create_client()` uses
  `wreq` (a `reqwest`-like client with Chrome TLS fingerprint impersonation) specifically to
  get past Beatport's bot detection — a plain `reqwest` client gets blocked.

  Search results stream back to the client incrementally via
  `MsgServer::SearchResult`/`SearchComplete` over an mpsc channel, not as one batch response.

## Importing one YouTube video

`lookup-youtube-video` accepts a video URL or an 11-character ID. A watch link
with a playlist still selects the video. The session checks the open collection
for that ID before spawning the lookup. YouTube oEmbed supplies the upload title
and channel directly, including for long videos excluded from search. When
oEmbed fails, for instance because a public video disables embedding, Stereo
tries `yt_find_videos` with the canonical watch URL. A search hit must have a
title. Only this fallback supplies a duration, stored in seconds when available.

`youtube_track` removes presentation tags, keeps the mix name and takes the
artist from the title when present. On a Topic channel the channel gives the
artist. Featured artists and credits joined by “x” or “vs.” are split out.
An ampersand may belong to a single name such as “Above & Beyond”, so the
draft keeps that credit together unless a catalog match resolves it.
The lookup uses the same catalog searches as **Fill missing metadata**,
with an extra check that the normalized title, artists and mix each agree.
Artist order can vary, but word order matters in the title and mix. A featured
credit in the title counts as an artist on either side of the comparison.
If no candidate qualifies or the searches fail or time out, the draft keeps
the YouTube metadata.

`YouTubeVideoImportDialog` shows the original upload alongside the editable
draft. After correcting a title or credit, **Fill missing metadata** retries
with the usual manual matching rules. Editing or closing the draft while the
request runs discards its result.

Only **Add track** sends `add-tracks`, with the original collection path
and overwriting disabled. The server checks the path again and skips duplicates
at insertion in case another session added the video during review.

## Provider integrations

- **`apple_music.rs`** — Apple Music search through Apple's public iTunes Search API (JSON, no
  key or login). No BPM, key or label, so it isn't used for fixups, nor for label searches
  (its search doesn't index labels); about 20 requests a minute per IP, so not for new
  releases either, which search many names at once.

- **`spotify.rs`** searches anonymously. It reads persisted-query hashes and the
  newest version of the TOTP secret from Spotify's web-player bundle at runtime,
  with a cached or built-in fallback for the secret. Playlist writes require the
  user's imported browser session. Spotify ID lookup also supports backfills.
- **`youtube.rs`** exports through InnerTube (`/youtubei/v1/`) with `SAPISIDHASH`
  auth. The session keeps the chosen browser profile and channel. Cookies are
  re-read on export, and a selected brand channel is sent as `X-Goog-PageId`.

- **`beatport.rs`** / **`browser_cookies.rs`** — Beatport's Cloudflare clearance and YouTube's
  login are read straight from the user's browser cookie stores via `rookie`;
  `browser_cookies.rs` picks candidate browsers from the requesting tab's User-Agent and
  enumerates every profile's store.

  rookie opens databases as immutable, which skips the write-ahead log, so
  `browser_cookies::read` hands it a copy with the WAL checkpointed in when there is one.

  On Windows rookie depends on the LGPL `libesedb` for Internet Explorer's store; `Cargo.toml`
  patches in a stub (`vendor/libesedb-stub`), the release workflow fails unless the stub is
  what resolves, and `clippy.toml` disallows the rookie functions that reach the IE reader.

## Diagnostics

- **`health.rs`** powers the manual search diagnostics in `HealthCheckButton.tsx`.
  Probes run concurrently with individual timeouts, independent of enabled sources
  or the open collection. A new `RunHealthCheck` replaces the session's previous
  task. The server sends `HealthCheckProgress` snapshots with `partial: true`
  followed by a final `HealthCheck` reply.
