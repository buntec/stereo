use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::Ipv4Addr,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context;
use chrono::NaiveDate;
use futures::{future::join_all, stream, FutureExt, Stream, StreamExt};
use scraper::{Html, Selector};
use tokio::sync::{mpsc, RwLock};
use wreq::Client;
use wreq_util::Emulation;

use crate::{
    apple_music::{self, AMTrack},
    message::MsgServer,
    models::{
        BPArtist, BPLabel, BPTrack, SCTrack, SCUser, ShazamTrack, TXTrack, Track, TrackSource,
        VLTrack, YTVideo,
    },
    spotify::{self, SpTrack},
    utils::is_original_mix,
};

pub fn create_client() -> anyhow::Result<Client> {
    Ok(Client::builder()
        .emulation(Emulation::Chrome124)
        .redirect(wreq::redirect::Policy::limited(10))
        // Without these a stalled upstream hangs a search, fixup or export indefinitely.
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}

// ── Beatport ─────────────────────────────────────────────────────────────────

fn parse_release_date(s: &str) -> Option<NaiveDate> {
    // Beatport sometimes returns full datetime strings; take just the date portion.
    let date_part = s.get(..10).filter(|p| p.len() == 10).unwrap_or(s);
    NaiveDate::parse_from_str(date_part, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
        .or_else(|_| NaiveDate::parse_from_str(&format!("{s}-01"), "%Y-%m-%d"))
        .or_else(|_| NaiveDate::parse_from_str(&format!("{s}-01-01"), "%Y-%m-%d"))
        .ok()
}

fn to_url_slug(s: &str) -> String {
    let ascii: String = s
        .chars()
        .map(|c| match c {
            'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => {
                'a'
            }
            'È' | 'É' | 'Ê' | 'Ë' | 'è' | 'é' | 'ê' | 'ë' => 'e',
            'Ì' | 'Í' | 'Î' | 'Ï' | 'ì' | 'í' | 'î' | 'ï' => 'i',
            'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
            'Ù' | 'Ú' | 'Û' | 'Ü' | 'ù' | 'ú' | 'û' | 'ü' => 'u',
            'Ñ' | 'ñ' => 'n',
            'Ç' | 'ç' => 'c',
            'Ý' | 'ý' | 'ÿ' => 'y',
            'Ð' | 'ð' => 'd',
            'Þ' | 'þ' => 't',
            'ß' => 's',
            'Æ' | 'æ' => 'a',
            'Œ' | 'œ' => 'o',
            _ => c,
        })
        .collect();
    let slug: String = ascii
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug.split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Reads a response body, failing on a non-2xx status so that a blocked or failing source is
/// reported to the client instead of silently yielding no results. Cloudflare's bot check is
/// called out specifically, since it is the usual reason a scraped source suddenly goes dark.
async fn response_text(resp: wreq::Response) -> anyhow::Result<String> {
    let status = resp.status();
    let challenged = resp
        .headers()
        .get("cf-mitigated")
        .is_some_and(|v| v == "challenge");
    let text = resp.text().await?;
    if challenged || (status.as_u16() == 403 && text.contains("challenge-platform")) {
        return Err(BotCheckBlocked(status).into());
    }
    anyhow::ensure!(status.is_success(), "request failed with HTTP {status}");
    Ok(text)
}

/// A request was answered with Cloudflare's bot check instead of the page.
#[derive(Debug)]
struct BotCheckBlocked(wreq::StatusCode);

impl std::fmt::Display for BotCheckBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "request blocked by Cloudflare's bot check (HTTP {})",
            self.0
        )
    }
}

impl std::error::Error for BotCheckBlocked {}

async fn response_json(resp: wreq::Response) -> anyhow::Result<serde_json::Value> {
    let text = response_text(resp).await?;
    serde_json::from_str(&text).context("response is not valid JSON")
}

/// Fetches a Beatport page's embedded `__NEXT_DATA__` JSON, sending the browser clearance from
/// [`crate::beatport`] when connected. A page without that JSON means Beatport changed its markup
/// or served something other than the requested page, which is an error rather than "no
/// results". A bot-check block says how to get past it, since only the user can.
async fn bp_page<Q: serde::Serialize + ?Sized>(
    client: &Client,
    url: &str,
    params: &Q,
) -> anyhow::Result<serde_json::Value> {
    let req = crate::beatport::authorize(client.get(url).query(params)).await;
    let html = match response_text(req.send().await?).await {
        Ok(html) => html,
        Err(e) if e.is::<BotCheckBlocked>() => {
            anyhow::bail!(match crate::beatport::connected_browser().await {
                Some(browser) => format!(
                    "{e}. The clearance imported from {browser} was rejected, probably because \
                     it expired: run a search on beatport.com in {browser}, then reconnect \
                     Beatport in Settings."
                ),
                None => format!(
                    "{e}. Connect Beatport in Settings to search with your browser's clearance."
                ),
            })
        }
        Err(e) => return Err(e),
    };
    get_next_data(&html).context("page has no __NEXT_DATA__ (did Beatport change its markup?)")
}

/// Whether Beatport's search lets a request with this `Cookie` header and User-Agent past its bot
/// check. Fails when that can't be told, e.g. because Beatport is unreachable.
pub async fn bp_clearance_works(
    client: &Client,
    cookie: &str,
    user_agent: &str,
) -> anyhow::Result<bool> {
    let req = client
        .get(crate::beatport::SEARCH_URL)
        .query(&[("q", "stereo"), ("per_page", "1")])
        .header("Cookie", cookie)
        .header("User-Agent", user_agent);
    match response_text(req.send().await?).await {
        Ok(html) => {
            anyhow::ensure!(
                get_next_data(&html).is_some(),
                "Beatport's search page has no __NEXT_DATA__ (did Beatport change its markup?)"
            );
            Ok(true)
        }
        Err(e) if e.is::<BotCheckBlocked>() => Ok(false),
        Err(e) => Err(e.context("checking the clearance with a Beatport search failed")),
    }
}

fn get_next_data(html: &str) -> Option<serde_json::Value> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("script#__NEXT_DATA__").ok()?;
    let el = doc.select(&sel).next()?;
    let text = el.text().collect::<String>();
    serde_json::from_str(&text).ok()
}

// ── Shazam ──────────────────────────────────────────────────────────────────

/// Parses a Shazam song link and returns its numeric id plus an absolute URL.
///
/// Shazam currently emits `/song/{id}/{slug}` links for this section, but accepting
/// `/track/{id}/{slug}` as well makes the parser tolerant of older page variants.
fn parse_shazam_song_link(href: &str) -> Option<(i64, String)> {
    let url = url::Url::parse(href)
        .or_else(|_| url::Url::parse(&format!("https://www.shazam.com{href}")))
        .ok()?;
    let host = url.host_str()?;
    if !matches!(host, "www.shazam.com" | "shazam.com") {
        return None;
    }

    let mut segments = url.path_segments()?;
    let kind = segments.next()?;
    if kind != "song" && kind != "track" {
        return None;
    }
    let id = segments.next()?.parse().ok()?;
    Some((id, url.to_string()))
}

/// Extracts the server-rendered `Similar Songs` cards from a Shazam song page.
///
/// The title and artist test ids are scoped to the similar-songs section, rather than the
/// generic `songItem` test id, so this does not accidentally include top tracks, playlists, or
/// other recommendation sections on the page. Shazam renders an empty link before the visible
/// title link for its play-button overlay; the first non-empty title is therefore intentional.
pub fn parse_shazam_similar_tracks(html: &str, limit: usize) -> Vec<ShazamTrack> {
    if limit == 0 {
        return vec![];
    }

    let doc = Html::parse_document(html);
    let item_sel = Selector::parse("div[data-test-id=\"songItem\"]").unwrap();
    let title_sel =
        Selector::parse("a[data-test-id=\"track_userevent_similar-songs_songTitle\"]").unwrap();
    let artist_sel =
        Selector::parse("a[data-test-id=\"track_userevent_similar-songs_artistName\"]").unwrap();
    let mut seen = HashSet::new();
    let mut tracks = Vec::new();

    for item in doc.select(&item_sel) {
        let Some(title_link) = item
            .select(&title_sel)
            .find(|link| !link.text().collect::<String>().trim().is_empty())
        else {
            continue;
        };
        let Some(href) = title_link.value().attr("href") else {
            continue;
        };
        let Some((id, url)) = parse_shazam_song_link(href) else {
            continue;
        };

        let title = title_link.text().collect::<String>().trim().to_string();
        let Some(artist_link) = item.select(&artist_sel).next() else {
            continue;
        };
        let artists = artist_link
            .value()
            .attr("aria-label")
            .map(str::to_string)
            .unwrap_or_else(|| artist_link.text().collect::<String>().trim().to_string());
        let artists = artists.trim().to_string();
        if title.is_empty() || artists.is_empty() || !seen.insert(id) {
            continue;
        }

        tracks.push(ShazamTrack {
            id,
            title,
            artists: vec![artists],
            url,
        });
        if tracks.len() >= limit {
            break;
        }
    }

    tracks
}

/// Fetches a Shazam song page and returns its similar-song recommendations.
///
/// This intentionally scrapes the page instead of depending on Shazam's private similarities
/// endpoint. The endpoint is not consistently available for older ids, while the public page
/// follows old links to the current canonical song and contains the rendered recommendation
/// cards. `limit` only caps the locally parsed page results; Shazam currently renders the first
/// recommendation page in the HTML response.
pub async fn shazam_similar_tracks(
    client: &Client,
    song_url: &str,
    limit: usize,
) -> anyhow::Result<Vec<ShazamTrack>> {
    let parsed = url::Url::parse(song_url).context("invalid Shazam song URL")?;
    anyhow::ensure!(
        parsed.scheme() == "https"
            && matches!(
                parsed.host_str(),
                Some("www.shazam.com") | Some("shazam.com")
            ),
        "expected an https://www.shazam.com/song/... URL"
    );

    let resp = client
        .get(song_url)
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await?;
    anyhow::ensure!(
        resp.status().is_success(),
        "Shazam song page returned {}",
        resp.status()
    );
    let html = resp.text().await?;
    let tracks = parse_shazam_similar_tracks(&html, limit);
    tracing::info!(
        "Shazam returned {} similar tracks for {}",
        tracks.len(),
        song_url
    );
    Ok(tracks)
}

/// Finds the Shazam id for a normal collection track: finds the track on Apple Music, then asks
/// Shazam's Apple-id mapping endpoint for it. Collection tracks do not store a Shazam id, so this
/// is the bridge used by the row-level "similar songs" action.
pub async fn shazam_id_for_track(client: &Client, track: &Track) -> anyhow::Result<i64> {
    let apple_id = apple_music_id_for_track(client, track)
        .await?
        .context("Apple Music search found no matching song")?;
    let mapping_url = format!("https://www.shazam.com/services/sd/s/a2st/US/en-US/{apple_id}");
    let mapping = response_json(client.get(mapping_url).send().await?).await?;
    mapping
        .as_object()
        .and_then(|items| items.values().find_map(|value| value.as_str()))
        .and_then(|id| id.parse().ok())
        .context("Shazam did not map the Apple Music song")
}

/// The Apple Music song id of `track`, if Apple Music has it. Searched for with its version first,
/// so an extended mix maps to the extended mix, then without, since Apple often doesn't carry the
/// version in the title at all; the best-scoring song wins, as in `fixup_track`.
async fn apple_music_id_for_track(client: &Client, track: &Track) -> anyhow::Result<Option<i64>> {
    let title = crate::utils::strip_feat(&track.title);
    let artists = crate::utils::strip_artist_disambiguators(&track.artists.join(" "));
    let base_query = format!("{artists} {title}").trim().to_string();
    anyhow::ensure!(!base_query.is_empty(), "the track has no title or artist");
    let mix_name = track.mix_name.as_deref().filter(|m| !is_original_mix(m));
    let queries = mix_name
        .map(|mix| format!("{base_query} {mix}"))
        .into_iter()
        .chain([base_query]);
    for query in queries {
        let candidates =
            apple_music::search_tracks(client, &query, apple_music::SearchField::Any, 10).await?;
        let best = candidates
            .into_iter()
            .map(RawTrack::Am)
            .map(|raw| {
                let score = score_raw_match(&raw, &track.title, &track.artists, mix_name);
                (score, raw)
            })
            .filter(|(score, _)| *score > 0.5)
            .max_by(|(a, _), (b, _)| a.total_cmp(b));
        if let Some((_, RawTrack::Am(song))) = best {
            return Ok(Some(song.id));
        }
    }
    Ok(None)
}

/// Resolves a collection track to its Shazam page and returns the page's similar songs.
pub async fn shazam_similar_tracks_for_track(
    client: &Client,
    track: &Track,
    limit: usize,
) -> anyhow::Result<Vec<ShazamTrack>> {
    let shazam_id = shazam_id_for_track(client, track).await?;
    shazam_similar_tracks(
        client,
        &format!("https://www.shazam.com/track/{shazam_id}"),
        limit,
    )
    .await
}

pub async fn bp_search_tracks(client: &Client, q: &str) -> anyhow::Result<Vec<BPTrack>> {
    tracing::info!("Beatport track search: {q}");
    let json = bp_page(
        client,
        "https://www.beatport.com/search/tracks",
        &[("q", q), ("per_page", "1000"), ("page", "1")],
    )
    .await?;

    let mut tracks = vec![];
    if let Some(queries) = json["props"]["pageProps"]["dehydratedState"]["queries"].as_array() {
        for query in queries {
            if let Some(items) = query["state"]["data"]["data"].as_array() {
                for item in items {
                    if let Some(t) = parse_bp_track_from_search(item) {
                        tracks.push(t);
                    }
                }
            }
        }
    }
    tracing::info!("Beatport returned {} tracks", tracks.len());
    Ok(tracks)
}

fn parse_bp_track_from_search(item: &serde_json::Value) -> Option<BPTrack> {
    let artists: Vec<String> = item["artists"]
        .as_array()?
        .iter()
        .filter_map(|a| a["artist_name"].as_str().map(String::from))
        .collect();
    let track_name = item["track_name"].as_str()?.trim().to_string();
    let mix_name = item["mix_name"].as_str()?.trim().to_string();
    let release_date = parse_release_date(item["release_date"].as_str().unwrap_or(""))?;
    let track_id = item["track_id"].as_i64()?;
    let label = item["label"]["label_name"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let bpm = item["bpm"].as_i64();
    let key = item["key_name"].as_str().map(String::from);
    let isrc = item["isrc"].as_str().map(String::from);
    let genre: Vec<String> = item["genre"]
        .as_array()
        .map(|g| {
            g.iter()
                .filter_map(|x| x["genre_name"].as_str().map(|s| s.trim().to_string()))
                .collect()
        })
        .unwrap_or_default();

    Some(BPTrack {
        artists,
        bpm,
        key,
        isrc,
        label,
        release_date,
        track_id,
        track_name,
        mix_name,
        genre,
    })
}

fn parse_bp_track_from_releases(item: &serde_json::Value) -> Option<BPTrack> {
    let artists: Vec<String> = item["artists"]
        .as_array()?
        .iter()
        .filter_map(|a| a["name"].as_str().map(|s| s.trim().to_string()))
        .collect();
    let track_name = item["name"].as_str()?.trim().to_string();
    let mix_name = item["mix_name"].as_str()?.trim().to_string();
    let release_date = parse_release_date(item["new_release_date"].as_str().unwrap_or(""))?;
    let track_id = item["id"].as_i64()?;
    let label = item["release"]["label"]["name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let bpm = item["bpm"].as_i64();
    let key = item["key"]["name"].as_str().map(|s| s.trim().to_string());
    let isrc = item["isrc"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.trim().to_string());
    let genre = item["genre"]["name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();

    Some(BPTrack {
        artists,
        bpm,
        key,
        isrc,
        label,
        release_date,
        track_id,
        track_name,
        mix_name,
        genre: vec![genre],
    })
}

pub async fn bp_search_labels(
    client: &Client,
    name: &str,
    limit: usize,
) -> anyhow::Result<Vec<BPLabel>> {
    let json = bp_page(
        client,
        "https://www.beatport.com/search/labels",
        &[("q", name)],
    )
    .await?;

    let mut labels = vec![];
    if let Some(queries) = json["props"]["pageProps"]["dehydratedState"]["queries"].as_array() {
        for query in queries {
            if let Some(items) = query["state"]["data"]["data"].as_array() {
                for item in items {
                    let display_name = item["label_name"].as_str().unwrap_or("").trim().to_string();
                    let slug = item["slug"]
                        .as_str()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| to_url_slug(&display_name));
                    let id = item["label_id"].as_i64().unwrap_or(0);
                    tracing::debug!("Label result: display={display_name:?} slug={slug:?} id={id}");
                    labels.push(BPLabel {
                        display_name,
                        name: slug,
                        id,
                    });
                    if labels.len() >= limit {
                        return Ok(labels);
                    }
                }
            }
        }
    }
    Ok(labels)
}

pub async fn bp_search_artist(
    client: &Client,
    name: &str,
    limit: usize,
) -> anyhow::Result<Vec<BPArtist>> {
    let json = bp_page(
        client,
        "https://www.beatport.com/search/artists",
        &[("q", name)],
    )
    .await?;

    let mut artists = vec![];
    if let Some(queries) = json["props"]["pageProps"]["dehydratedState"]["queries"].as_array() {
        for query in queries {
            if let Some(items) = query["state"]["data"]["data"].as_array() {
                for item in items {
                    let display_name = item["artist_name"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let slug = item["slug"]
                        .as_str()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| to_url_slug(&display_name));
                    let id = item["artist_id"].as_i64().unwrap_or(0);
                    let image_uri = item["artist_image_uri"].as_str().unwrap_or("").to_string();
                    tracing::debug!(
                        "Artist result: display={display_name:?} slug={slug:?} id={id}"
                    );
                    artists.push(BPArtist {
                        display_name,
                        name: slug,
                        id,
                        image_uri,
                    });
                    if artists.len() >= limit {
                        return Ok(artists);
                    }
                }
            }
        }
    }
    Ok(artists)
}

/// Beatport track ids from the user's collection with the artists and label stored for them.
/// Beatport's track pages (unlike its search) aren't behind its bot check and list the Beatport
/// ids of a track's artists and label, so these let artist/label searches find names already in
/// the collection without Beatport's search.
#[derive(Clone, Default)]
pub struct KnownBpTracks(Arc<Vec<BpTrackCredits>>);

/// A collection track's `(bp_id, artists, label)`.
pub type BpTrackCredits = (i64, Vec<String>, Option<String>);

/// How many of a name's collection tracks to try before falling back to Beatport's search; one
/// normally suffices, more only help if Beatport has since removed a track.
const KNOWN_BP_TRACKS_TRIED: usize = 3;

impl KnownBpTracks {
    pub fn new(tracks: Vec<BpTrackCredits>) -> Self {
        Self(Arc::new(tracks))
    }

    fn by_artist(&self, name: &str) -> Vec<i64> {
        self.0
            .iter()
            .filter(|(_, artists, _)| artists.iter().any(|a| is_same_name(a, name)))
            .map(|(id, _, _)| *id)
            .take(KNOWN_BP_TRACKS_TRIED)
            .collect()
    }

    fn on_label(&self, name: &str) -> Vec<i64> {
        self.0
            .iter()
            .filter(|(_, _, label)| label.as_deref().is_some_and(|l| is_same_name(l, name)))
            .map(|(id, _, _)| *id)
            .take(KNOWN_BP_TRACKS_TRIED)
            .collect()
    }
}

/// Beatport artists and labels seen on track pages, keyed by normalized name, so each name costs
/// at most one track-page fetch per process.
static BP_ARTISTS: LazyLock<RwLock<HashMap<String, BPArtist>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
static BP_LABELS: LazyLock<RwLock<HashMap<String, BPLabel>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Reads a track page's artist and label credits and caches them in `BP_ARTISTS`/`BP_LABELS`.
async fn bp_cache_track_credits(client: &Client, track_id: i64) -> anyhow::Result<()> {
    let url = format!("https://www.beatport.com/track/track/{track_id}");
    let json = bp_page(client, &url, &[] as &[(&str, &str)]).await?;
    let key = format!("track-details-{track_id}");
    let track = json["props"]["pageProps"]["dehydratedState"]["queries"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|q| q["queryKey"][0].as_str() == Some(key.as_str()))
        .map(|q| &q["state"]["data"])
        .with_context(|| format!("no details on the page of Beatport track {track_id}"))?;
    let (artists, label) = parse_bp_track_credits(track);
    let mut cache = BP_ARTISTS.write().await;
    for artist in artists {
        cache.insert(
            crate::utils::normalize_for_match(&artist.display_name),
            artist,
        );
    }
    drop(cache);
    if let Some(label) = label {
        BP_LABELS.write().await.insert(
            crate::utils::normalize_for_match(&label.display_name),
            label,
        );
    }
    Ok(())
}

/// The artists and label of a track page's `track-details` query.
fn parse_bp_track_credits(track: &serde_json::Value) -> (Vec<BPArtist>, Option<BPLabel>) {
    let credit = |v: &serde_json::Value| {
        Some((
            v["id"].as_i64()?,
            v["name"].as_str()?.trim().to_string(),
            v["slug"].as_str().map(|s| s.trim().to_string()),
        ))
    };
    let artists = track["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(credit)
        .map(|(id, display_name, slug)| BPArtist {
            name: slug.unwrap_or_else(|| to_url_slug(&display_name)),
            display_name,
            id,
            image_uri: String::new(),
        })
        .collect();
    let label = credit(&track["label"]).map(|(id, display_name, slug)| BPLabel {
        name: slug.unwrap_or_else(|| to_url_slug(&display_name)),
        display_name,
        id,
    });
    (artists, label)
}

/// A Beatport artist or label.
trait BpCredit: Clone {
    fn display_name(&self) -> &str;
}

impl BpCredit for BPArtist {
    fn display_name(&self) -> &str {
        &self.display_name
    }
}

impl BpCredit for BPLabel {
    fn display_name(&self) -> &str {
        &self.display_name
    }
}

/// Looks up `name` in a credits cache, matching names the way [`is_same_name`] does.
async fn bp_cached<T: BpCredit>(cache: &RwLock<HashMap<String, T>>, name: &str) -> Option<T> {
    cache
        .read()
        .await
        .values()
        .find(|v| is_same_name(v.display_name(), name))
        .cloned()
}

/// Resolves `name` to a Beatport artist or label: first via the collection's tracks by that
/// name (see [`KnownBpTracks`]), then via Beatport's search.
async fn bp_find_credit<T: BpCredit>(
    client: &Client,
    name: &str,
    known_tracks: Vec<i64>,
    cache: &RwLock<HashMap<String, T>>,
) -> Option<T> {
    if let Some(found) = bp_cached(cache, name).await {
        return Some(found);
    }
    for track_id in known_tracks {
        if let Err(e) = bp_cache_track_credits(client, track_id).await {
            tracing::warn!("Reading credits of Beatport track {track_id} failed: {e}");
            continue;
        }
        if let Some(found) = bp_cached(cache, name).await {
            return Some(found);
        }
    }
    None
}

/// Finds the Beatport artist named `name`, without Beatport's search if the collection has a
/// Beatport track by them. Otherwise takes the most relevant search result whose name actually
/// matches, rather than the top hit, which may only be a similar name.
async fn bp_find_artist(
    client: &Client,
    name: &str,
    known: &KnownBpTracks,
) -> anyhow::Result<Option<BPArtist>> {
    if let Some(artist) = bp_find_credit(client, name, known.by_artist(name), &BP_ARTISTS).await {
        return Ok(Some(artist));
    }
    Ok(bp_search_artist(client, name, 10)
        .await?
        .into_iter()
        .find(|a| is_same_name(&a.display_name, name)))
}

/// Finds the Beatport label named `name`, like [`bp_find_artist`]. Search results fall back to
/// the top hit when none matches exactly, since label names vary more ("Defected" vs.
/// "Defected Records").
async fn bp_find_label(
    client: &Client,
    name: &str,
    known: &KnownBpTracks,
) -> anyhow::Result<Option<BPLabel>> {
    if let Some(label) = bp_find_credit(client, name, known.on_label(name), &BP_LABELS).await {
        return Ok(Some(label));
    }
    let labels = bp_search_labels(client, name, 10).await?;
    let exact = labels
        .iter()
        .position(|l| is_same_name(&l.display_name, name));
    Ok(labels.into_iter().nth(exact.unwrap_or(0)))
}

/// The tracks by the Beatport artist named `name`, newest first, or none if Beatport has no
/// such artist.
pub async fn bp_get_artist_tracks(
    client: &Client,
    name: &str,
    known: &KnownBpTracks,
) -> anyhow::Result<Vec<BPTrack>> {
    match bp_find_artist(client, name, known).await? {
        Some(artist) => bp_get_artist_releases(client, &artist, None).await,
        None => Ok(vec![]),
    }
}

/// The tracks on the Beatport label named `name`, newest first, or none if Beatport has no
/// such label.
pub async fn bp_get_label_tracks(
    client: &Client,
    name: &str,
    known: &KnownBpTracks,
) -> anyhow::Result<Vec<BPTrack>> {
    match bp_find_label(client, name, known).await? {
        Some(label) => bp_get_label_releases(client, &label, None).await,
        None => Ok(vec![]),
    }
}

/// Beatport serves at most this many tracks a page, whatever `per_page` asks for.
const BP_PAGE_SIZE: usize = 100;

/// Page `page` (from 1) of the Beatport track list at `url`, newest first and back to
/// `start_date`, and whether the page was full, so the list may go on.
async fn bp_get_releases(
    client: &Client,
    url: &str,
    page: usize,
    start_date: Option<NaiveDate>,
) -> anyhow::Result<(Vec<BPTrack>, bool)> {
    let mut params: Vec<(&str, String)> = vec![
        ("page", page.to_string()),
        ("per_page", BP_PAGE_SIZE.to_string()),
    ];
    if let Some(start) = start_date {
        let end = chrono::Local::now().date_naive();
        params.push(("publish_date", format!("{}:{}", start, end)));
    }
    let json = bp_page(client, url, &params).await?;

    let mut rows = 0;
    let mut tracks = vec![];
    if let Some(queries) = json["props"]["pageProps"]["dehydratedState"]["queries"].as_array() {
        for query in queries {
            let has_tracks = query["queryKey"]
                .as_array()
                .map(|k| k.iter().any(|v| v.as_str() == Some("tracks")))
                .unwrap_or(false);
            if !has_tracks {
                continue;
            }
            if let Some(results) = query["state"]["data"]["results"].as_array() {
                rows += results.len();
                tracks.extend(results.iter().filter_map(parse_bp_track_from_releases));
            }
        }
    }
    Ok((tracks, rows >= BP_PAGE_SIZE))
}

/// A Beatport URL with these path segments, percent-encoded. Slugs from track pages keep
/// non-ASCII letters (RBØR's is `rbør`), which the HTTP client would send raw and Beatport
/// rejects with HTTP 400.
fn bp_url(segments: &[&str]) -> String {
    let mut url = url::Url::parse("https://www.beatport.com").expect("valid base URL");
    url.path_segments_mut()
        .expect("base URL has a path")
        .extend(segments);
    url.into()
}

fn bp_label_tracks_url(label: &BPLabel) -> String {
    bp_url(&["label", &label.name, &label.id.to_string(), "tracks"])
}

fn bp_artist_tracks_url(artist: &BPArtist) -> String {
    bp_url(&["artist", &artist.name, &artist.id.to_string(), "tracks"])
}

/// The newest page of the label's tracks, back to `start_date`.
pub async fn bp_get_label_releases(
    client: &Client,
    label: &BPLabel,
    start_date: Option<NaiveDate>,
) -> anyhow::Result<Vec<BPTrack>> {
    let url = bp_label_tracks_url(label);
    Ok(bp_get_releases(client, &url, 1, start_date).await?.0)
}

/// The newest page of the artist's tracks, back to `start_date`.
pub async fn bp_get_artist_releases(
    client: &Client,
    artist: &BPArtist,
    start_date: Option<NaiveDate>,
) -> anyhow::Result<Vec<BPTrack>> {
    let url = bp_artist_tracks_url(artist);
    tracing::info!("Fetching artist releases: {url}");
    Ok(bp_get_releases(client, &url, 1, start_date).await?.0)
}

/// Extracts the chart from a genre's top-100 page `__NEXT_DATA__` as (1-based chart position,
/// track) pairs, in chart order. The position is taken before unparseable entries are dropped,
/// so a skipped entry leaves a gap instead of shifting everything below it. The chart's query
/// key looks like `genre-6-top-100-tracks-per_page=100&hype=false`.
fn parse_bp_top100(json: &serde_json::Value) -> Option<Vec<(usize, BPTrack)>> {
    let queries = json["props"]["pageProps"]["dehydratedState"]["queries"].as_array()?;
    let chart = queries.iter().find(|q| {
        q["queryKey"]
            .as_array()
            .and_then(|k| k.first())
            .and_then(|k| k.as_str())
            .is_some_and(|k| k.contains("top-100-tracks"))
    })?;
    let results = chart["state"]["data"]["results"].as_array()?;
    Some(
        results
            .iter()
            .enumerate()
            .filter_map(|(i, item)| Some((i + 1, parse_bp_track_from_releases(item)?)))
            .collect(),
    )
}

/// Fetches the Beatport top-100 chart for a genre. Only the id identifies the genre — Beatport
/// ignores the slug in the URL, so a placeholder is used.
pub async fn bp_get_genre_top100(
    client: &Client,
    genre_id: i64,
) -> anyhow::Result<Vec<(usize, BPTrack)>> {
    let url = format!("https://www.beatport.com/genre/genre/{genre_id}/top-100");
    tracing::info!("Fetching Beatport top 100: {url}");
    let json = bp_page(client, &url, &[] as &[(&str, &str)]).await?;
    parse_bp_top100(&json).with_context(|| format!("no top-100 chart found for genre {genre_id}"))
}

// ── SoundCloud ───────────────────────────────────────────────────────────────

// SoundCloud's public API requires an unofficial `client_id` that's embedded in one of
// its web app's JS bundles and rotates periodically — cache it and refetch on 401.
static SC_CLIENT_ID: LazyLock<RwLock<Option<String>>> = LazyLock::new(|| RwLock::new(None));

fn extract_client_id(js: &str) -> Option<String> {
    let idx = js.find("client_id:\"")?;
    let rest = &js[idx + "client_id:\"".len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

async fn fetch_sc_client_id(client: &Client) -> anyhow::Result<String> {
    let html = response_text(client.get("https://soundcloud.com/").send().await?).await?;
    let script_urls: Vec<String> = {
        let doc = Html::parse_document(&html);
        let sel = Selector::parse("script[src]").unwrap();
        doc.select(&sel)
            .filter_map(|el| el.value().attr("src"))
            .filter(|src| src.contains("sndcdn.com/assets"))
            .map(String::from)
            .collect()
    };

    let results = join_all(script_urls.iter().map(|url| async move {
        let js = client.get(url).send().await.ok()?.text().await.ok()?;
        extract_client_id(&js)
    }))
    .await;

    results
        .into_iter()
        .flatten()
        .next()
        .context("could not locate SoundCloud client_id")
}

async fn get_sc_client_id(client: &Client) -> anyhow::Result<String> {
    if let Some(id) = SC_CLIENT_ID.read().await.clone() {
        return Ok(id);
    }
    let id = fetch_sc_client_id(client).await?;
    *SC_CLIENT_ID.write().await = Some(id.clone());
    Ok(id)
}

async fn sc_get(
    client: &Client,
    path: &str,
    params: &[(&str, String)],
) -> anyhow::Result<serde_json::Value> {
    for attempt in 0..2 {
        let client_id = get_sc_client_id(client).await?;
        let mut pairs: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        pairs.push(("client_id".to_string(), client_id));

        let resp = client
            .get(format!("https://api-v2.soundcloud.com{path}"))
            .query(&pairs)
            .send()
            .await?;
        if resp.status().as_u16() == 401 && attempt == 0 {
            *SC_CLIENT_ID.write().await = None;
            continue;
        }
        return response_json(resp).await;
    }
    anyhow::bail!("SoundCloud request failed after client_id refresh")
}

fn parse_sc_track(item: &serde_json::Value) -> Option<SCTrack> {
    let track_name = item["title"].as_str()?.trim().to_string();
    let username = item["user"]["username"].as_str().unwrap_or("").to_string();
    let artists = item["publisher_metadata"]["artist"]
        .as_str()
        .map(|s| {
            s.split(',')
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![username]);
    let release_date = item["release_date"]
        .as_str()
        .or_else(|| item["display_date"].as_str())
        .or_else(|| item["created_at"].as_str())
        .and_then(parse_release_date)?;
    let label = item["label_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let genre = item["genre"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default();

    Some(SCTrack {
        artists,
        label,
        release_date,
        track_name,
        genre,
    })
}

pub async fn sc_search_tracks(
    client: &Client,
    q: &str,
    limit: usize,
) -> anyhow::Result<Vec<SCTrack>> {
    tracing::info!("SoundCloud track search: {q}");
    let json = sc_get(
        client,
        "/search/tracks",
        &[("q", q.to_string()), ("limit", limit.to_string())],
    )
    .await?;
    Ok(json["collection"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_sc_track)
        .collect())
}

pub async fn sc_search_users(
    client: &Client,
    q: &str,
    limit: usize,
) -> anyhow::Result<Vec<SCUser>> {
    let json = sc_get(
        client,
        "/search/users",
        &[("q", q.to_string()), ("limit", limit.to_string())],
    )
    .await?;
    Ok(json["collection"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item["id"].as_i64()?;
            let username = item["username"].as_str()?.to_string();
            Some(SCUser { id, username })
        })
        .collect())
}

/// Up to `limit` of the user's tracks, newest first, from `cursor` (the start if none), and the
/// cursor of the tracks after them, if any. The cursor is the `offset` of the response's
/// `next_href`, which isn't a count: SoundCloud returns no tracks for a numeric one.
pub async fn sc_get_user_tracks(
    client: &Client,
    user_id: i64,
    limit: usize,
    cursor: Option<&str>,
) -> anyhow::Result<(Vec<SCTrack>, Option<String>)> {
    let mut params = vec![("limit", limit.to_string())];
    params.extend(cursor.map(|c| ("offset", c.to_string())));
    let json = sc_get(client, &format!("/users/{user_id}/tracks"), &params).await?;
    let items = json["collection"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let next = json["next_href"]
        .as_str()
        .filter(|_| !items.is_empty())
        .and_then(|href| url::Url::parse(href).ok())
        .and_then(|url| {
            url.query_pairs()
                .find(|(k, _)| k == "offset")
                .map(|(_, v)| v.into_owned())
        });
    Ok((items.iter().filter_map(parse_sc_track).collect(), next))
}

/// Up to `limit` tracks of the SoundCloud account of the artist named `name`.
pub async fn sc_get_artist_tracks(
    client: &Client,
    name: &str,
    limit: usize,
) -> anyhow::Result<Vec<SCTrack>> {
    sc_tracks_by_person(client, name, limit, false).await
}

/// Up to `limit` tracks of the SoundCloud account of the label named `name`, labeled with the
/// account's name.
pub async fn sc_get_label_tracks(
    client: &Client,
    name: &str,
    limit: usize,
) -> anyhow::Result<Vec<SCTrack>> {
    sc_tracks_by_person(client, name, limit, true).await
}

/// The SoundCloud account of the artist or label named `name` (an artist or label both being
/// SoundCloud "people").
async fn sc_find_person(
    client: &Client,
    name: &str,
    is_label: bool,
) -> anyhow::Result<Option<SCUser>> {
    // For artists, take the first account actually named `name` rather than the top hit, which
    // may just be a similar name (searching "Luch" also returns "LUCH!Q"). Label accounts are
    // often named differently from the label itself ("Defected" for "Defected Records"), so
    // label lookups keep the top hit.
    let users = sc_search_users(client, name, if is_label { 1 } else { 10 }).await?;
    Ok(if is_label {
        users.into_iter().next()
    } else {
        users.into_iter().find(|u| is_same_name(&u.username, name))
    })
}

/// For a label, the account *is* the label regardless of what a track's own `label_name`
/// says, so every track is labeled with the account's username.
fn sc_label_tracks(tracks: &mut [SCTrack], user: &SCUser) {
    for track in tracks {
        track.label = Some(user.username.clone());
    }
}

/// The newest tracks of the account matching `name` (see [`sc_find_person`]).
async fn sc_tracks_by_person(
    client: &Client,
    name: &str,
    limit: usize,
    is_label: bool,
) -> anyhow::Result<Vec<SCTrack>> {
    let Some(user) = sc_find_person(client, name, is_label).await? else {
        return Ok(vec![]);
    };
    let (mut tracks, _) = sc_get_user_tracks(client, user.id, limit, None).await?;
    if is_label {
        sc_label_tracks(&mut tracks, &user);
    }
    Ok(tracks)
}

// ── Volumo ───────────────────────────────────────────────────────────────────

// Volumo's genre list is small (~30 entries) and effectively static — cache it for the
// process lifetime rather than refetching on every search.
static VL_GENRES: LazyLock<RwLock<Option<HashMap<i64, String>>>> =
    LazyLock::new(|| RwLock::new(None));

async fn fetch_vl_genres(client: &Client) -> anyhow::Result<HashMap<i64, String>> {
    let json = response_json(
        client
            .get("https://volumo.com/api/v1/genres")
            .header("Accept", "application/json")
            .send()
            .await?,
    )
    .await?;
    Ok(json
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| {
            let id = g["id"].as_i64()?;
            let name = g["name"].as_str()?.to_string();
            Some((id, name))
        })
        .collect())
}

async fn get_vl_genres(client: &Client) -> anyhow::Result<HashMap<i64, String>> {
    if let Some(genres) = VL_GENRES.read().await.clone() {
        return Ok(genres);
    }
    let genres = fetch_vl_genres(client).await?;
    *VL_GENRES.write().await = Some(genres.clone());
    Ok(genres)
}

fn parse_vl_track(item: &serde_json::Value, genres: &HashMap<i64, String>) -> Option<VLTrack> {
    let artists: Vec<String> = item["artists"]
        .as_array()?
        .iter()
        .filter_map(|a| a["name"].as_str().map(String::from))
        .collect();
    let track_name = item["title"].as_str()?.trim().to_string();
    let mix_name = item["version"].as_str().unwrap_or("").trim().to_string();
    let release_date = parse_release_date(item["release_start_at"].as_str().unwrap_or(""))?;
    let track_id = item["id"].as_i64()?;
    let label = item["recordlabel"]["name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let isrc = item["isrc"].as_str().map(String::from);
    let bpm = item["bpm"].as_i64();
    let key = item["keysign"].as_str().map(|s| s.trim().to_string());
    let genre = item["genre_id"]
        .as_i64()
        .and_then(|id| genres.get(&id).cloned());

    Some(VLTrack {
        artists,
        label,
        release_date,
        track_id,
        track_name,
        mix_name,
        isrc,
        bpm,
        key,
        genre,
    })
}

pub async fn vl_search_tracks(
    client: &Client,
    q: &str,
    limit: usize,
) -> anyhow::Result<Vec<VLTrack>> {
    tracing::info!("Volumo track search: {q}");
    let filter = serde_json::json!({ "search": q, "curation": "all" }).to_string();
    let limit_str = limit.to_string();
    let (resp, genres) = tokio::join!(
        client
            .get("https://volumo.com/api/v1/tracks")
            .header("Accept", "application/json")
            .query(&[
                ("filter", filter.as_str()),
                ("sort", "relevance"),
                ("limit", limit_str.as_str()),
            ])
            .send(),
        get_vl_genres(client),
    );
    let json = response_json(resp?).await?;
    let genres = genres.unwrap_or_else(|e| {
        tracing::warn!("Volumo genre list fetch failed: {e}");
        HashMap::new()
    });
    let tracks = json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| parse_vl_track(item, &genres))
        .collect();
    Ok(tracks)
}

/// Whose catalog a label or artist search fetches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Credit {
    Label,
    Artist,
}

impl Credit {
    fn noun(self) -> &'static str {
        match self {
            Credit::Label => "label",
            Credit::Artist => "artist",
        }
    }

    /// Whether a source's `candidate` name is the label or artist the user searched for.
    pub fn matches(self, candidate: &str, wanted: &str) -> bool {
        match self {
            Credit::Label => is_same_label(candidate, wanted),
            Credit::Artist => is_same_name(candidate, wanted),
        }
    }

    /// The names to search a source for: `name`, then for a label its name without a generic
    /// suffix ("Defected Records" → "Defected"). A source may list the label only under its
    /// short name, and its search won't find that from the full one.
    fn queries(self, name: &str) -> Vec<String> {
        let mut queries = vec![name.to_string()];
        if self == Credit::Label {
            queries.extend(strip_label_suffixes(name));
        }
        queries
    }
}

/// Picks the catalog for `wanted` among a source's `candidates`, given in the source's
/// relevance order. The best kind of match wins, then the source's ranking: exactly the same
/// name, then the same name with a disambiguator ("Lucho (AR)" for "Lucho"), then a label
/// alias that [`Credit::matches`] accepts ("Solid Grooves Records" for "Solid Grooves"). So
/// "Lucho" isn't taken for "Lucho (VE)", nor "Solid Grooves" for "Solid Grooves Records",
/// when the source lists them first. Several equally good matches, such as two aliases, are
/// usually one label listed twice, so the source's ranking decides between them.
fn pick_credit<T>(
    credit: Credit,
    wanted: &str,
    candidates: impl IntoIterator<Item = (String, T)>,
) -> Option<T> {
    let wanted_key = crate::utils::normalize_for_match(wanted);
    let tier = |name: &str| {
        if crate::utils::normalize_for_match(name) == wanted_key {
            Some(0)
        } else if is_same_name(name, wanted) {
            Some(1)
        } else if credit.matches(name, wanted) {
            Some(2)
        } else {
            None
        }
    };
    let mut ranked: Vec<(u8, String, T)> = candidates
        .into_iter()
        .filter_map(|(name, id)| Some((tier(&name)?, name, id)))
        .collect();
    // Stable, so the source's order decides within a tier.
    ranked.sort_by_key(|(tier, _, _)| *tier);
    let best = ranked.first().map(|(tier, _, _)| *tier)?;
    let ties: Vec<&str> = ranked
        .iter()
        .take_while(|(tier, _, _)| *tier == best)
        .map(|(_, name, _)| name.as_str())
        .collect();
    if best > 0 && ties.len() > 1 {
        tracing::info!(
            "Several {}s match {wanted:?}: {ties:?}; taking the first",
            credit.noun()
        );
    }
    ranked.into_iter().next().map(|(_, _, id)| id)
}

/// Fetches up to `limit` tracks released on the Volumo label named `name`, newest first and
/// back to `since`, or none if Volumo has no label by that name.
pub async fn vl_get_label_tracks(
    client: &Client,
    name: &str,
    limit: usize,
    since: Option<NaiveDate>,
) -> anyhow::Result<Vec<VLTrack>> {
    vl_get_credit_tracks(client, Credit::Label, name, limit, since).await
}

/// Fetches up to `limit` tracks by the Volumo artist named `name`, including remixes, newest
/// first and back to `since`, or none if Volumo has no artist by that name.
pub async fn vl_get_artist_tracks(
    client: &Client,
    name: &str,
    limit: usize,
    since: Option<NaiveDate>,
) -> anyhow::Result<Vec<VLTrack>> {
    vl_get_credit_tracks(client, Credit::Artist, name, limit, since).await
}

/// The `items` of a Volumo list response, which must be there even when empty, so a changed
/// response isn't mistaken for a search without matches.
fn vl_items(json: &serde_json::Value) -> anyhow::Result<&Vec<serde_json::Value>> {
    json["items"]
        .as_array()
        .context("Volumo's response has no items list; its API may have changed")
}

/// The Volumo id of the label or artist named `name` (see [`pick_credit`]).
async fn vl_find_credit(
    client: &Client,
    credit: Credit,
    name: &str,
) -> anyhow::Result<Option<i64>> {
    let contributor_type = match credit {
        Credit::Label => "recordlabel",
        Credit::Artist => "artist",
    };
    for query in credit.queries(name) {
        let filter = serde_json::json!({ "search": query }).to_string();
        let resp = client
            .get(format!(
                "https://volumo.com/api/v1/contributors/{contributor_type}"
            ))
            .header("Accept", "application/json")
            .query(&[
                ("filter", filter.as_str()),
                ("sort", "relevance"),
                ("limit", "10"),
            ])
            .send()
            .await?;
        let json = response_json(resp).await?;
        let candidates = vl_items(&json)?
            .iter()
            .filter_map(|item| Some((item["name"].as_str()?.to_string(), item["id"].as_i64()?)));
        if let Some(id) = pick_credit(credit, name, candidates) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// The track list filter for the Volumo label or artist named `name`, released back to
/// `since`, or none if Volumo has no label or artist by that name. A track search filters by
/// one contributor id only. Volumo credits collaborators separately, so a joint entry such as
/// "Solomun & Stimming" has no tracks of its own to miss.
async fn vl_credit_filter(
    client: &Client,
    credit: Credit,
    name: &str,
    since: Option<NaiveDate>,
) -> anyhow::Result<Option<String>> {
    let Some(id) = vl_find_credit(client, credit, name).await? else {
        tracing::info!("Volumo has no {} named {name:?}", credit.noun());
        return Ok(None);
    };
    tracing::info!("Volumo {} tracks: {name} ({id})", credit.noun());
    let id_key = match credit {
        Credit::Label => "recordlabel_id",
        Credit::Artist => "artist_id",
    };
    // Pre-orders end at today's release date.
    let today = chrono::Local::now().date_naive();
    let mut filter = serde_json::json!({
        id_key: id,
        "curation": "all",
        "release_start_to": today.to_string(),
    });
    if let Some(since) = since {
        filter["release_start_from"] = since.to_string().into();
    }
    Ok(Some(filter.to_string()))
}

/// Up to `limit` tracks matching `filter` from `offset` on, newest first, and how many the
/// response listed, released or not.
async fn vl_tracks_page(
    client: &Client,
    filter: &str,
    offset: usize,
    limit: usize,
) -> anyhow::Result<(usize, Vec<VLTrack>)> {
    let (offset, limit) = (offset.to_string(), limit.to_string());
    let (resp, genres) = tokio::join!(
        client
            .get("https://volumo.com/api/v1/tracks")
            .header("Accept", "application/json")
            .query(&[
                ("filter", filter),
                // Newest first.
                ("sort", "date"),
                ("limit", limit.as_str()),
                ("offset", offset.as_str()),
            ])
            .send(),
        get_vl_genres(client),
    );
    let json = response_json(resp?).await?;
    let genres = genres.unwrap_or_else(|e| {
        tracing::warn!("Volumo genre list fetch failed: {e}");
        HashMap::new()
    });
    let items = vl_items(&json)?;
    let today = chrono::Local::now().date_naive();
    let tracks = items
        .iter()
        .filter_map(|item| parse_vl_track(item, &genres))
        .filter(|t| t.release_date <= today)
        .collect();
    Ok((items.len(), tracks))
}

async fn vl_get_credit_tracks(
    client: &Client,
    credit: Credit,
    name: &str,
    limit: usize,
    since: Option<NaiveDate>,
) -> anyhow::Result<Vec<VLTrack>> {
    match vl_credit_filter(client, credit, name, since).await? {
        Some(filter) => Ok(vl_tracks_page(client, &filter, 0, limit).await?.1),
        None => Ok(vec![]),
    }
}

// ── Traxsource ───────────────────────────────────────────────────────────────

// Traxsource has no JSON API; its combined `/search` page server-renders a "Tracks" preview
// (capped at ~10 results, regardless of the total match count shown in the page's tab
// counter) that we scrape directly. The dedicated `/search/tracks` (and `/search/titles`)
// pages behind the "see all" links are Cloudflare-challenge-protected, so we don't use them.
fn parse_tx_track(row: &scraper::ElementRef) -> Option<TXTrack> {
    let title_sel = Selector::parse("div.trk-cell.title > a").ok()?;
    let version_sel = Selector::parse("div.trk-cell.title span.version").ok()?;
    let artist_sel = Selector::parse("div.trk-cell.artists a.com-artists").ok()?;
    let label_sel = Selector::parse("div.trk-cell.label a").ok()?;
    let key_bpm_sel = Selector::parse("div.trk-cell.key-bpm").ok()?;
    let genre_sel = Selector::parse("div.trk-cell.genre a").ok()?;
    let date_sel = Selector::parse("div.trk-cell.r-date").ok()?;

    let track_id = row.value().attr("data-trid")?.parse::<i64>().ok()?;
    let track_name = row
        .select(&title_sel)
        .next()?
        .text()
        .collect::<String>()
        .trim()
        .to_string();
    let mix_name = row
        .select(&version_sel)
        .next()
        .and_then(|el| el.text().next())
        .unwrap_or("")
        .trim()
        .to_string();
    let artists: Vec<String> = row
        .select(&artist_sel)
        .map(|el| el.text().collect::<String>().trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let label = row
        .select(&label_sel)
        .next()
        .map(|el| el.text().collect::<String>().trim().to_string())
        .unwrap_or_default();
    let genre = row
        .select(&genre_sel)
        .next()
        .map(|el| el.text().collect::<String>().trim().to_string())
        .filter(|s| !s.is_empty());
    let release_date = row
        .select(&date_sel)
        .next()
        .and_then(|el| parse_release_date(el.text().collect::<String>().trim()))?;

    let key_bpm_parts: Vec<String> = row
        .select(&key_bpm_sel)
        .next()
        .map(|el| {
            el.text()
                .map(|t| t.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut bpm = None;
    let mut key = None;
    for part in key_bpm_parts {
        if let Ok(b) = part.parse::<i64>() {
            bpm = Some(b);
        } else {
            key = Some(part);
        }
    }

    Some(TXTrack {
        artists,
        label,
        release_date,
        track_id,
        track_name,
        mix_name,
        bpm,
        key,
        genre,
    })
}

// The search page fails with a 502 unless the request carries a `PHPSESSID` cookie. Any value
// is accepted, including one the server never issued, so send a random one made once per
// process instead of fetching a session first. It's kept off the shared client's other
// requests, which have no cookie store.
static TX_SESSION_COOKIE: LazyLock<String> =
    LazyLock::new(|| format!("PHPSESSID={}", uuid::Uuid::new_v4().simple()));

/// Traxsource's Cloudflare rule answers more than about 17 requests from one IP within ten
/// seconds with a 429 challenge, even when they're made one at a time, and lifts it within
/// seconds. A latest-releases search makes a few requests for each of dozens of names, so every
/// request to the site waits its turn here, spaced to stay under the limit.
static TX_THROTTLE: LazyLock<Throttle> =
    LazyLock::new(|| Throttle::new(std::time::Duration::from_millis(700)));
/// How long a 429 pauses Traxsource requests before they're retried.
const TX_BLOCK_PAUSE: std::time::Duration = std::time::Duration::from_secs(10);
const TX_BLOCK_RETRIES: usize = 2;

/// Spaces out requests to a rate-limited site: each [`Throttle::wait`] returns at least
/// `interval` after the previous one returned, and none before the end of a
/// [`Throttle::pause`]. Waits return one at a time, in the order they began; the time is
/// recorded only when a wait returns, so waits that return late can't send at once, and a
/// canceled wait holds up none of the others.
struct Throttle {
    interval: std::time::Duration,
    /// When the last wait returned. Held by the wait whose turn it is until it returns.
    last: tokio::sync::Mutex<Option<tokio::time::Instant>>,
    paused_until: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl Throttle {
    fn new(interval: std::time::Duration) -> Self {
        Self {
            interval,
            last: tokio::sync::Mutex::new(None),
            paused_until: std::sync::Mutex::new(None),
        }
    }

    async fn wait(&self) {
        self.wait_checked(|| Ok(())).await.unwrap();
    }

    /// A request canceled by the final check doesn't take a turn from the next waiter.
    async fn wait_checked(&self, check: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let mut last = self.last.lock().await;
        loop {
            let next = last.map(|last| last + self.interval);
            let paused_until = *self.paused_until.lock().unwrap();
            let Some(until) = next.max(paused_until) else {
                break;
            };
            if until <= tokio::time::Instant::now() {
                break;
            }
            // Checked again after sleeping, for a pause that began meanwhile.
            tokio::time::sleep_until(until).await;
        }
        check()?;
        *last = Some(tokio::time::Instant::now());
        Ok(())
    }

    fn pause(&self, duration: std::time::Duration) {
        let until = tokio::time::Instant::now() + duration;
        let mut paused_until = self.paused_until.lock().unwrap();
        *paused_until = (*paused_until).max(Some(until));
    }
}

/// Sends a request to Traxsource through [`TX_THROTTLE`], with the session cookie, and reads
/// its body. A 429 pauses every Traxsource request for a while before this one is retried.
async fn tx_fetch(request: impl Fn() -> wreq::RequestBuilder) -> anyhow::Result<String> {
    let mut retries = 0;
    loop {
        TX_THROTTLE.wait().await;
        let resp = request()
            .header(wreq::header::COOKIE, TX_SESSION_COOKIE.as_str())
            .send()
            .await?;
        let rate_limited = resp.status() == wreq::StatusCode::TOO_MANY_REQUESTS;
        if rate_limited {
            // Even when this request gives up, the others wait out the block.
            TX_THROTTLE.pause(TX_BLOCK_PAUSE);
        }
        match response_text(resp).await {
            Err(e) if rate_limited && retries < TX_BLOCK_RETRIES => {
                tracing::info!("Traxsource rate limit hit, retrying: {e:#}");
                retries += 1;
            }
            result => return result,
        }
    }
}

async fn tx_search_page(client: &Client, q: &str) -> anyhow::Result<Html> {
    let html = tx_fetch(|| {
        client
            .get("https://www.traxsource.com/search")
            .query(&[("term", q)])
    })
    .await?;
    Ok(Html::parse_document(&html))
}

/// A page's number of track rows and the released tracks among them. Pre-orders show
/// "Pre-order for <date>" in place of the release date and are skipped, since they can't be
/// played yet.
fn parse_tx_page(doc: &Html) -> (usize, Vec<TXTrack>) {
    let row_sel = Selector::parse("div.trk-row[data-trid]").unwrap();
    let pre_order_sel = Selector::parse("div.trk-cell.r-date .pre-ord-txt").unwrap();
    let today = chrono::Local::now().date_naive();
    let rows: Vec<_> = doc.select(&row_sel).collect();
    let tracks = rows
        .iter()
        .filter(|row| row.select(&pre_order_sel).next().is_none())
        .filter_map(parse_tx_track)
        .filter(|t| t.release_date <= today)
        .collect();
    (rows.len(), tracks)
}

pub async fn tx_search_tracks(client: &Client, q: &str) -> anyhow::Result<Vec<TXTrack>> {
    tracing::info!("Traxsource track search: {q}");
    let (_, tracks) = parse_tx_page(&tx_search_page(client, q).await?);
    tracing::info!("Traxsource returned {} tracks", tracks.len());
    Ok(tracks)
}

/// The labels or artists a search page links to, as (name, `/label/<id>/<slug>` or
/// `/artist/<id>/<slug>` path) in page order: its label or artist results, then the credits of
/// its track and release results.
fn tx_credit_candidates(doc: &Html, credit: Credit) -> Vec<(String, String)> {
    let link_sel = Selector::parse(match credit {
        Credit::Label => "div.label-grid a.title, div.trk-cell.label a, a.com-label",
        Credit::Artist => "div.artist-grid a.title, div.trk-cell.artists a.com-artists",
    })
    .unwrap();
    let prefix = format!("/{}/", credit.noun());
    doc.select(&link_sel)
        .filter_map(|a| {
            let href = a.value().attr("href")?;
            let path = href.split(['?', '#']).next().unwrap_or(href);
            let name = a.text().collect::<String>().trim().to_string();
            path.starts_with(&prefix).then(|| (name, path.to_string()))
        })
        .collect()
}

/// The paths [`tx_find_credit_path`] found (or `None` for no match) and when, by credit and
/// name as searched for (not normalized: names that normalize alike, such as "North West" and
/// "West North", are different searches and may rank Traxsource's catalogs differently).
/// Latest releases look up the same names each time, and this halves the requests they make
/// to Traxsource, whose rate limit (see [`TX_THROTTLE`]) sets their pace. Ages are measured by
/// the wall clock, since `Instant` stops while the system sleeps.
type TxCreditPaths = HashMap<(Credit, String), (std::time::SystemTime, Option<String>)>;
static TX_CREDIT_PATHS: LazyLock<std::sync::Mutex<TxCreditPaths>> = LazyLock::new(Default::default);
const TX_CREDIT_PATH_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// How long "no such label or artist" is kept: one may be added to Traxsource any day.
const TX_NO_CREDIT_PATH_TTL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Whether a lookup made at `found_at` that found `path` is still good.
fn tx_credit_path_is_fresh(found_at: std::time::SystemTime, path: &Option<String>) -> bool {
    let ttl = match path {
        Some(_) => TX_CREDIT_PATH_TTL,
        None => TX_NO_CREDIT_PATH_TTL,
    };
    found_at.elapsed().is_ok_and(|age| age < ttl)
}

/// Forgets the cached Traxsource label or artist named `name`, so that the next lookup searches
/// again. The health check uses this to test the search rather than the cache.
pub fn tx_forget_credit_path(credit: Credit, name: &str) {
    TX_CREDIT_PATHS
        .lock()
        .unwrap()
        .remove(&(credit, name.to_string()));
}

/// The path of the Traxsource label or artist named `name` (see [`pick_credit`]).
async fn tx_find_credit_path(
    client: &Client,
    credit: Credit,
    name: &str,
) -> anyhow::Result<Option<String>> {
    let key = (credit, name.to_string());
    if let Some((found_at, path)) = TX_CREDIT_PATHS.lock().unwrap().get(&key) {
        if tx_credit_path_is_fresh(*found_at, path) {
            return Ok(path.clone());
        }
    }
    let mut path = None;
    for query in credit.queries(name) {
        let candidates = tx_credit_candidates(&tx_search_page(client, &query).await?, credit);
        path = pick_credit(credit, name, candidates);
        if path.is_some() {
            break;
        }
    }
    let mut cache = TX_CREDIT_PATHS.lock().unwrap();
    cache.retain(|_, (found_at, path)| tx_credit_path_is_fresh(*found_at, path));
    cache.insert(key, (std::time::SystemTime::now(), path.clone()));
    Ok(path)
}

/// Fetches up to `limit` tracks released on the Traxsource label named `name`, newest first
/// and back to about `since`, or none if a search finds no label by that name.
pub async fn tx_get_label_tracks(
    client: &Client,
    name: &str,
    limit: usize,
    since: Option<NaiveDate>,
) -> anyhow::Result<Vec<TXTrack>> {
    tx_get_credit_tracks(client, Credit::Label, name, limit, since).await
}

/// Fetches up to `limit` tracks by the Traxsource artist named `name`, including remixes,
/// newest first and back to about `since`, or none if a search finds no artist by that name.
pub async fn tx_get_artist_tracks(
    client: &Client,
    name: &str,
    limit: usize,
    since: Option<NaiveDate>,
) -> anyhow::Result<Vec<TXTrack>> {
    tx_get_credit_tracks(client, Credit::Artist, name, limit, since).await
}

const TX_PAGE_SIZE: usize = 100;
/// Bounds the requests for one catalog, whatever the limit.
const TX_MAX_PAGES: usize = 10;

/// The URL of the Traxsource label's or artist's track list (see [`tx_credit_page`]), or none
/// if a search finds no label or artist named `name`.
async fn tx_credit_url(
    client: &Client,
    credit: Credit,
    name: &str,
) -> anyhow::Result<Option<String>> {
    let Some(path) = tx_find_credit_path(client, credit, name).await? else {
        tracing::info!("Traxsource has no {} named {name:?}", credit.noun());
        return Ok(None);
    };
    let url = format!("https://www.traxsource.com/scripts/builder.php{path}");
    tracing::info!("Traxsource {} tracks: {url}", credit.noun());
    Ok(Some(url))
}

/// Page `page` (from 1) of a label's or artist's tracks, newest first: its number of rows and
/// the released tracks among them (see [`parse_tx_page`]). Label and artist pages are
/// Cloudflare-challenge-protected, but the same page loaded through `builder.php`, which the
/// site uses for in-page navigation, isn't.
async fn tx_credit_page(
    client: &Client,
    url: &str,
    page: usize,
) -> anyhow::Result<(usize, Vec<TXTrack>)> {
    let html = tx_fetch(|| {
        client.get(url).query(&[
            ("cn", "tracks"),
            ("ipp", TX_PAGE_SIZE.to_string().as_str()),
            ("ob", "r_date"),
            ("so", "desc"),
            ("page", page.to_string().as_str()),
        ])
    })
    .await?;
    Ok(parse_tx_page(&Html::parse_document(&html)))
}

/// Pre-orders come first and can fill whole pages, so this pages on until it has `limit`
/// released tracks, reaches `since` (the last page may reach further back) or the catalog ends.
async fn tx_get_credit_tracks(
    client: &Client,
    credit: Credit,
    name: &str,
    limit: usize,
    since: Option<NaiveDate>,
) -> anyhow::Result<Vec<TXTrack>> {
    let Some(url) = tx_credit_url(client, credit, name).await? else {
        return Ok(vec![]);
    };
    let mut tracks = vec![];
    for page in 1..=TX_MAX_PAGES {
        let (rows, page_tracks) = tx_credit_page(client, &url, page).await?;
        let reached_since = since.is_some_and(|since| {
            page_tracks
                .last()
                .is_some_and(|t: &TXTrack| t.release_date < since)
        });
        tracks.extend(page_tracks);
        if rows < TX_PAGE_SIZE || tracks.len() >= limit || reached_since {
            break;
        }
    }
    tracks.truncate(limit);
    tracing::info!(
        "Traxsource returned {} {} tracks",
        tracks.len(),
        credit.noun()
    );
    Ok(tracks)
}

/// Extracts the cross-genre top-100 chart from Traxsource's `/top/tracks` page as (1-based chart
/// position, track) pairs, in chart order. The rows are the same `div.trk-row` markup as the search
/// page, plus a `div.tnum` position cell (and no key/BPM cell). The page's own position is used,
/// falling back to the row's index, so an unparseable row leaves a gap instead of shifting
/// everything below it.
fn parse_tx_top100(html: &str) -> Vec<(usize, TXTrack)> {
    let doc = Html::parse_document(html);
    let row_sel = Selector::parse("div.trk-row[data-trid]").unwrap();
    let pos_sel = Selector::parse("div.tnum").unwrap();
    doc.select(&row_sel)
        .enumerate()
        .filter_map(|(i, row)| {
            let position = row
                .select(&pos_sel)
                .next()
                .and_then(|el| el.text().collect::<String>().trim().parse().ok())
                .unwrap_or(i + 1);
            Some((position, parse_tx_track(&row)?))
        })
        .collect()
}

/// Fetches Traxsource's top-100 chart across all genres.
pub async fn tx_get_top100(client: &Client) -> anyhow::Result<Vec<(usize, TXTrack)>> {
    let url = "https://www.traxsource.com/top/tracks";
    tracing::info!("Fetching Traxsource top 100: {url}");
    let html = tx_fetch(|| client.get(url)).await?;
    let chart = parse_tx_top100(&html);
    if chart.is_empty() {
        anyhow::bail!("no top-100 chart found on {url}");
    }
    Ok(chart)
}

// ── YouTube ───────────────────────────────────────────────────────────────────

const YT_CLIENTS: &[(&str, &str)] = &[
    ("WEB", "2.20240201.00.00"),
    ("MWEB", "2.20240201.00.00"),
    ("ANDROID", "19.09.37"),
];

/// Extracts a playlist id from a public YouTube or YouTube Music playlist URL.
pub fn parse_youtube_playlist_id(input: &str) -> Option<String> {
    let parsed = url::Url::parse(input.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !(host == "youtube.com" || host.ends_with(".youtube.com")) {
        return None;
    }

    let id = parsed
        .query_pairs()
        .find(|(key, _)| key == "list")
        .map(|(_, value)| value.into_owned())?;
    (!id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then_some(id)
}

/// Extracts a video id from a YouTube or YouTube Music video link (`watch?v=`, `youtu.be/`,
/// `/shorts/`, `/embed/`, `/live/`).
pub fn parse_youtube_video_id(input: &str) -> Option<String> {
    let parsed = url::Url::parse(input.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let mut segments = parsed.path_segments()?;
    let id = if host == "youtu.be" {
        segments.next().map(str::to_string)
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        match segments.next() {
            Some("watch") => parsed
                .query_pairs()
                .find(|(key, _)| key == "v")
                .map(|(_, value)| value.into_owned()),
            Some("shorts" | "embed" | "live" | "v") => segments.next().map(str::to_string),
            _ => None,
        }
    } else {
        None
    }?;
    crate::audio::is_valid_id(&id).then_some(id)
}

/// Bare IDs are unambiguous here, unlike in the video picker's free-text search.
pub fn youtube_import_id(input: &str) -> Result<String, &'static str> {
    let input = input.trim();
    if crate::audio::is_valid_id(input) {
        return Ok(input.to_owned());
    }
    parse_youtube_video_id(input).ok_or_else(|| {
        if parse_youtube_playlist_id(input).is_some() {
            "For a playlist, choose YouTube playlist in the Import menu."
        } else {
            "Enter a YouTube or YouTube Music video URL or an 11-character video ID."
        }
    })
}

fn extract_json_assignment(html: &str, marker: &str) -> Option<serde_json::Value> {
    let start = html.find(marker)? + marker.len();
    let json_start = html[start..].find('{')? + start;
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (offset, byte) in bytes[json_start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }

        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return serde_json::from_slice(&bytes[json_start..=json_start + offset]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

fn text_content(value: &serde_json::Value) -> String {
    value["content"]
        .as_str()
        .or_else(|| value["simpleText"].as_str())
        .map(str::to_string)
        .or_else(|| {
            value["runs"].as_array().map(|runs| {
                runs.iter()
                    .filter_map(|run| run["text"].as_str())
                    .collect::<String>()
            })
        })
        .unwrap_or_default()
}

fn first_video_id(value: &serde_json::Value) -> Option<String> {
    if let Some(id) = value["videoId"].as_str() {
        return Some(id.to_string());
    }
    if let Some(sources) = value["sources"].as_array() {
        for source in sources {
            if let Some(url) = source["url"].as_str() {
                if let Some(rest) = url.split("/vi/").nth(1) {
                    if let Some(id) = rest.split('/').next().filter(|id| !id.is_empty()) {
                        return Some(id.to_string());
                    }
                }
            }
        }
    }
    value.as_object()?.values().find_map(first_video_id)
}

fn topic_artist(value: String) -> String {
    value
        .strip_suffix(" - Topic")
        .or_else(|| value.strip_suffix(" – Topic"))
        .unwrap_or(&value)
        .trim()
        .to_string()
}

// Only discard known presentation tags. Other bracketed text can be part of the
// song name or identify a recording that isn't in a catalog at all.
static VIDEO_ANNOTATION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?ix)
        \s* [(\[] \s*
        (?: (?:official|music|video|audio|(?:with\s+)?lyrics?|visuali[sz]er|
                4k(?:\s+remaster(?:ed)?)?|uhd|hd|hq|1080p|explicit|free\s+download)
            [\s,|/-]* )+
        [)\]]",
    )
    .unwrap()
});
static VIDEO_SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?ix)
          (?: \s+ [-–—|] \s+ lyrics?
            | \s+ (?:[-–—|]\s+)? (?:official\s+(?:music\s+)?(?:video|audio)|4k|hd|hq)
          )+ \s* $",
    )
    .unwrap()
});

static VIDEO_DASH: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\s+[-–—]\s+").unwrap());

// Keep an ambiguous ampersand credit (e.g. Above & Beyond) intact. A catalog
// can still resolve it to separate artists since matching ignores punctuation.
static CREDIT_SEPARATOR: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i),\s*|\s+(?:feat\.?|ft\.?|featuring|x|vs\.?)\s+").unwrap()
});

fn ends_in_mix_keyword(segment: &str) -> bool {
    segment
        .split_whitespace()
        .next_back()
        .is_some_and(|word| MIX_KEYWORDS.contains(&word.to_lowercase().as_str()))
}

fn youtube_mix(name: &str, topic: bool) -> (String, Option<String>) {
    // A label often follows the version, e.g. "Song (Luna Remix) [Label]"
    // or "Song (Luna Remix) | Label". Only discard it if a version was found.
    let mut parts = name.split(" | ");
    let mut prefix = parts.next().unwrap().trim_end();
    // A promoter can also put the actual version after the pipe, even
    // when the first part names the original mix.
    for part in parts {
        let part = part.trim();
        let version = if apple_music::trailing_group_start(part) == Some(0) {
            part[1..part.len() - 1].trim()
        } else {
            part
        };
        if ends_in_mix_keyword(version) {
            return (
                crate::utils::strip_generic_mix_suffix(prefix),
                Some(version.to_owned()),
            );
        }
        if extract_mix_tag(part).is_some() {
            // Keep ambiguous version information rather than guessing a label.
            return (name.to_owned(), None);
        }
    }
    while let Some(start) = apple_music::trailing_group_start(prefix) {
        let (mut title, mix) = apple_music::split_mix(prefix);
        if mix.is_some() {
            let suffix = name[prefix.len()..].trim();
            if matches!(
                suffix
                    .trim_matches(['(', ')', '[', ']'])
                    .to_lowercase()
                    .as_str(),
                "remaster" | "remastered"
            ) {
                title.push(' ');
                title.push_str(suffix);
            }
            return (title, mix);
        }
        prefix = prefix[..start].trim_end();
    }

    // Only interpret a whole separated segment as a mix after taking off
    // the artist. A word like "Dub" at the start of the song is not a mix.
    if !topic {
        if let Some(dash) = VIDEO_DASH.find_iter(name).last() {
            let suffix = &name[dash.end()..];
            if ends_in_mix_keyword(suffix) {
                return (name[..dash.start()].to_owned(), Some(suffix.to_owned()));
            }
        }
    }
    static CUT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\s+((?:extended|radio|club|original)\s+(?:mix|edit|version))$")
            .unwrap()
    });
    if let Some(cut) = CUT.captures(name) {
        let title = &name[..cut.get(0).unwrap().start()];
        if !title.ends_with(['-', '–', '—']) {
            return (title.to_owned(), Some(cut[1].to_owned()));
        }
    }
    (name.to_owned(), None)
}

/// Treat featured artists the same whether listed as artists or in the title.
/// Keep ambiguous text like "feat. Singer Luna Bootleg" in the title so a
/// catalog original can't match by dropping the entire suffix.
fn video_credits(name: &str, artists: &mut Vec<String>) -> String {
    static INLINE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\s+(?:feat\.?|ft\.?|featuring)\s+").unwrap());
    let mut add = |credit: &str| {
        for part in CREDIT_SEPARATOR.split(credit).map(str::trim) {
            if !part.is_empty() && !artists.iter().any(|a| a.eq_ignore_ascii_case(part)) {
                artists.push(part.to_owned());
            }
        }
    };
    let (mut title, featured) = apple_music::split_featured(name);
    for (credit, _) in featured {
        add(&credit);
    }
    if let Some(marker) = INLINE.find(&title) {
        let tail = &title[marker.end()..];
        let credit = tail.split(['(', ')', '[', ']', '|']).next().unwrap();
        let credit = VIDEO_DASH.split(credit).next().unwrap().trim_end();
        if !credit.is_empty() && extract_mix_tag(credit).is_none() {
            add(credit);
            title.replace_range(marker.start()..marker.end() + credit.len(), "");
        }
    }
    title
}

fn youtube_track(video: &YTVideo) -> Track {
    let cleaned = VIDEO_ANNOTATION.replace_all(&video.title, "");
    let cleaned = VIDEO_SUFFIX.replace(&cleaned, "");
    let name = if cleaned.trim().is_empty() {
        video.title.trim()
    } else {
        cleaned.trim()
    };
    let channel = video.channel.trim();
    let artist = topic_artist(channel.to_owned());
    let topic = artist != channel;
    // Topic titles have no artist prefix. "Song - Extended Mix" is also
    // uncredited, but "Artist - Track Extended Mix" has an artist.
    let separator = VIDEO_DASH.find(name).filter(|dash| {
        let rest = &name[dash.end()..];
        let only_cut = !VIDEO_DASH.is_match(rest) && ends_in_mix_keyword(rest) && is_cut(rest);
        !topic && !only_cut
    });
    let (mut artists, name) = match separator {
        Some(dash) => {
            let names = CREDIT_SEPARATOR
                .split(&name[..dash.start()])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            (names, &name[dash.end()..])
        }
        _ => (vec![artist], name),
    };
    let name = video_credits(name, &mut artists);
    let (title, mix_name) = youtube_mix(&name, topic);
    Track {
        yt_id: video.id.clone(),
        title,
        artists,
        mix_name,
        length: video.duration_secs.map(i64::from),
        ..Default::default()
    }
}

async fn youtube_oembed(client: &Client, url: &str, yt_id: &str) -> anyhow::Result<YTVideo> {
    let response = client
        .get("https://www.youtube.com/oembed")
        .query(&[("format", "json"), ("url", url)])
        .send()
        .await?;
    let data = response_json(response).await?;
    let field = |key: &str| {
        data[key]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .with_context(|| format!("YouTube omitted {key}"))
    };
    Ok(YTVideo {
        id: yt_id.to_owned(),
        title: field("title")?.to_owned(),
        channel: field("author_name")?.to_owned(),
        duration_secs: None,
    })
}

// Public videos can disable embedding. Only then (or on another oEmbed
// failure) try search, which omits long videos and can return an ID alone.
async fn import_video(
    oembed: anyhow::Result<YTVideo>,
    search: impl std::future::Future<Output = anyhow::Result<Vec<YTVideo>>>,
) -> anyhow::Result<YTVideo> {
    let error = match oembed {
        Ok(video) => return Ok(video),
        Err(error) => error,
    };
    tokio::time::timeout(Duration::from_secs(15), search)
        .await??
        .into_iter()
        .find(|video| !video.title.trim().is_empty())
        .with_context(|| format!("YouTube search missed the video after oEmbed failed: {error:#}"))
}

pub async fn lookup_youtube_video(
    client: Arc<Client>,
    yt_id: String,
) -> anyhow::Result<(Track, String, String)> {
    let url = format!("https://www.youtube.com/watch?v={yt_id}");
    let video = import_video(
        youtube_oembed(&client, &url, &yt_id).await,
        yt_find_videos(&client, &url),
    )
    .await?;
    let track = youtube_track(&video);
    let enriched = tokio::time::timeout(
        Duration::from_secs(10),
        find_fixup(client, &track, same_recording),
    )
    .await
    .ok()
    .flatten();
    Ok((enriched.unwrap_or(track), video.title, video.channel))
}

fn parse_lockup_track(lockup: &serde_json::Value) -> Option<Track> {
    let metadata = &lockup["metadata"]["lockupMetadataViewModel"];
    let title = text_content(&metadata["title"]);
    if title.is_empty() || lockup["contentImage"]["thumbnailViewModel"].is_null() {
        return None;
    }

    let yt_id = first_video_id(lockup)?;
    let artist = metadata["metadata"]["contentMetadataViewModel"]["metadataRows"]
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row["metadataParts"].as_array())
        .and_then(|parts| parts.first())
        .map(|part| topic_artist(text_content(&part["text"])))
        .filter(|artist| !artist.is_empty());

    Some(Track {
        yt_id,
        title,
        artists: artist.into_iter().collect(),
        ..Default::default()
    })
}

fn parse_legacy_playlist_video(video: &serde_json::Value) -> Option<Track> {
    let yt_id = video["videoId"].as_str()?.to_string();
    let title = text_content(&video["title"]);
    if title.is_empty() {
        return None;
    }
    let artist = text_content(&video["shortBylineText"]);
    Some(Track {
        yt_id,
        title,
        artists: (!artist.is_empty())
            .then(|| topic_artist(artist))
            .into_iter()
            .collect(),
        ..Default::default()
    })
}

fn collect_playlist_tracks(value: &serde_json::Value, tracks: &mut Vec<Track>) {
    if let Some(video) = value.get("playlistVideoRenderer") {
        if let Some(track) = parse_legacy_playlist_video(video) {
            tracks.push(track);
        }
        return;
    }
    if let Some(lockup) = value.get("lockupViewModel") {
        if let Some(track) = parse_lockup_track(lockup) {
            tracks.push(track);
        }
        return;
    }
    if let Some(object) = value.as_object() {
        for child in object.values() {
            collect_playlist_tracks(child, tracks);
        }
    } else if let Some(array) = value.as_array() {
        for child in array {
            collect_playlist_tracks(child, tracks);
        }
    }
}

fn html_config_value(html: &str, key: &str) -> Option<String> {
    let marker = format!("\"{key}\":\"");
    let start = html.find(&marker)? + marker.len();
    let end = html[start..].find('"')? + start;
    Some(html[start..end].to_string())
}

fn continuation_token(value: &serde_json::Value) -> Option<String> {
    value["continuationCommand"]["token"]
        .as_str()
        .map(String::from)
        .or_else(|| value.as_object()?.values().find_map(continuation_token))
        .or_else(|| value.as_array()?.iter().find_map(continuation_token))
}

fn playlist_name(data: &serde_json::Value) -> Option<String> {
    data["metadata"]["playlistMetadataRenderer"]["title"]
        .as_str()
        .map(String::from)
        .or_else(|| {
            data["sidebar"]["playlistSidebarRenderer"]["items"]
                .as_array()?
                .iter()
                .find_map(|item| {
                    let title = &item["playlistSidebarPrimaryInfoRenderer"]["title"];
                    let value = text_content(title);
                    (!value.is_empty()).then_some(value)
                })
        })
}

fn unique_tracks(tracks: impl IntoIterator<Item = Track>) -> Vec<Track> {
    let mut seen = std::collections::HashSet::new();
    tracks
        .into_iter()
        .filter(|track| seen.insert(track.yt_id.clone()))
        .collect()
}

pub struct YouTubePlaylist {
    pub name: String,
    pub tracks: Vec<Track>,
}

/// Loads a public YouTube playlist page and converts its videos to collection tracks. This uses
/// the public page's embedded data rather than the authenticated YouTube Data API, so importing
/// does not require a Google account or API key.
pub async fn yt_import_playlist(client: &Client, input: &str) -> anyhow::Result<YouTubePlaylist> {
    let playlist_id =
        parse_youtube_playlist_id(input).context("not a valid YouTube playlist link")?;
    let page_url = format!("https://www.youtube.com/playlist?list={playlist_id}");
    let response = client
        .get(&page_url)
        .header("User-Agent", "Mozilla/5.0")
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await?;
    anyhow::ensure!(
        response.status().is_success(),
        "YouTube returned {}",
        response.status()
    );
    let html = response.text().await?;
    let data = extract_json_assignment(&html, "var ytInitialData = ")
        .context("could not read playlist data from YouTube")?;

    let name = playlist_name(&data).unwrap_or_else(|| playlist_id.clone());
    let mut tracks = Vec::new();
    collect_playlist_tracks(&data, &mut tracks);
    let mut token = continuation_token(&data);

    // The first page normally contains the complete playlist for smaller lists. Continue paging
    // for larger lists, with a bound so a changed YouTube response cannot loop forever.
    let api_key = html_config_value(&html, "INNERTUBE_API_KEY");
    let client_version = html_config_value(&html, "INNERTUBE_CLIENT_VERSION");
    let visitor_data = data["responseContext"]["visitorData"].as_str();

    for _ in 0..20 {
        let Some(current_token) = token.take() else {
            break;
        };
        let body = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": client_version.as_deref().unwrap_or("2.20240201.00.00"),
                    "visitorData": visitor_data,
                }
            },
            "continuation": url::form_urlencoded::parse(
                format!("token={current_token}").as_bytes(),
            )
                .next()
                .map(|(_, value)| value.into_owned())
                .unwrap_or(current_token),
        });
        let endpoint = if let Some(key) = api_key.as_deref() {
            format!("https://www.youtube.com/youtubei/v1/browse?key={key}")
        } else {
            "https://www.youtube.com/youtubei/v1/browse".to_string()
        };
        let response = client
            .post(endpoint)
            .header("User-Agent", "Mozilla/5.0")
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await?;
        if !response.status().is_success() {
            break;
        }
        let page: serde_json::Value = response.json().await?;
        let before = tracks.len();
        collect_playlist_tracks(&page, &mut tracks);
        token = continuation_token(&page);
        if tracks.len() == before && token.is_none() {
            break;
        }
    }

    let tracks = unique_tracks(tracks);
    anyhow::ensure!(!tracks.is_empty(), "playlist contains no public videos");
    Ok(YouTubePlaylist { name, tracks })
}

/// Videos longer than this are excluded from search results — likely DJ sets/mixes
/// rather than the single track being matched.
const MAX_VIDEO_LENGTH_SECS: u32 = 15 * 60;

fn get_text_runs(v: &serde_json::Value) -> String {
    v.as_array()
        .and_then(|a| a.first())
        .and_then(|f| f["text"].as_str())
        .map(String::from)
        .unwrap_or_default()
}

/// Parses a YouTube duration string like "3:45" or "1:02:34" into seconds.
fn parse_duration_secs(text: &str) -> Option<u32> {
    let mut secs = 0u32;
    for part in text.split(':') {
        secs = secs * 60 + part.parse::<u32>().ok()?;
    }
    Some(secs)
}

/// How long YouTube searches go straight to IPv4 once that got past a refusal.
const YT_IPV4_TTL: Duration = Duration::from_secs(3600);

/// YouTube refused a search for the address it came from, as it does with addresses it suspects
/// of automated queries.
#[derive(Debug)]
struct YtSearchRefused(wreq::StatusCode);

impl std::fmt::Display for YtSearchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "YouTube is refusing searches from your network (HTTP {}), likely because it suspects \
             automated queries — try again in {} minutes or switch networks and run “Health check”",
            self.0.as_u16(),
            YT_REFUSAL_PAUSE.as_secs() / 60
        )
    }
}

impl std::error::Error for YtSearchRefused {}

/// Paces YouTube searches: a search needs one or two per candidate track, and YouTube refuses
/// addresses that send too many.
static YT_SEARCHES: LazyLock<YtSearches> = LazyLock::new(YtSearches::new);
const YT_SEARCH_INTERVAL: Duration = Duration::from_millis(300);

/// How long to pause after a refusal. Further requests may prolong the block.
const YT_REFUSAL_PAUSE: Duration = Duration::from_secs(5 * 60);

/// YouTube's last refusal, unless it answered a request started after that refusal.
struct YtRefusal(Mutex<Option<(Instant, wreq::StatusCode)>>);

impl YtRefusal {
    /// Fails if YouTube refused a search less than [`YT_REFUSAL_PAUSE`] before `now`.
    fn check(&self, now: Instant) -> anyhow::Result<()> {
        match *self.0.lock().unwrap() {
            Some((at, status)) if now.saturating_duration_since(at) < YT_REFUSAL_PAUSE => {
                Err(YtSearchRefused(status).into())
            }
            _ => Ok(()),
        }
    }

    fn record<T>(&self, started: Instant, received: Instant, result: &anyhow::Result<T>) {
        let mut refusal = self.0.lock().unwrap();
        match result {
            Ok(_) => {
                // A response already in flight when the block began can't confirm recovery.
                if refusal.is_some_and(|(at, _)| at < started) {
                    *refusal = None;
                }
            }
            Err(e) => {
                if let Some(YtSearchRefused(status)) = e.downcast_ref() {
                    *refusal = Some((received, *status));
                }
            }
        }
    }
}

/// Recent YouTube search results by query and limit, so that repeating a search, or finding
/// the same track in another one, doesn't ask YouTube again.
const YT_RESULTS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const YT_RESULTS_MAX: usize = 5000;

#[derive(Default)]
struct YtResults(HashMap<(String, usize), (Instant, Vec<YTVideo>)>);

impl YtResults {
    fn get(&self, now: Instant, query: &str, limit: usize) -> Option<Vec<YTVideo>> {
        let (at, videos) = self.0.get(&(query.to_string(), limit))?;
        (now.saturating_duration_since(*at) < YT_RESULTS_TTL).then(|| videos.clone())
    }

    /// Keeps `videos`, unless there are none: a missing video may be uploaded any time.
    fn insert(&mut self, now: Instant, query: &str, limit: usize, videos: &[YTVideo]) {
        if videos.is_empty() {
            return;
        }
        if self.0.len() >= YT_RESULTS_MAX {
            self.0
                .retain(|_, (at, _)| now.saturating_duration_since(*at) < YT_RESULTS_TTL);
        }
        if self.0.len() >= YT_RESULTS_MAX {
            let oldest = self.0.iter().min_by_key(|(_, (at, _))| *at);
            if let Some(key) = oldest.map(|(key, _)| key.clone()) {
                self.0.remove(&key);
            }
        }
        self.0
            .insert((query.to_string(), limit), (now, videos.to_vec()));
    }
}

type YtQueryLock = tokio::sync::Mutex<()>;

#[derive(Clone, Copy)]
enum YtSearchMode {
    Lookup,
    HealthCheck,
}

struct YtSearches {
    throttle: Throttle,
    refusal: YtRefusal,
    prefer_ipv4_until: Mutex<Option<Instant>>,
    results: Mutex<YtResults>,
    pending: Mutex<HashMap<(String, usize), std::sync::Weak<YtQueryLock>>>,
}

impl YtSearches {
    fn new() -> Self {
        Self {
            throttle: Throttle::new(YT_SEARCH_INTERVAL),
            refusal: YtRefusal(Mutex::new(None)),
            prefer_ipv4_until: Mutex::new(None),
            results: Mutex::default(),
            pending: Mutex::default(),
        }
    }

    /// Only callers own the lock. Cancellation releases the next waiter and abandoned
    /// queries are pruned on the next miss.
    fn query_lock(&self, query: &str, limit: usize) -> Arc<YtQueryLock> {
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, lock| lock.strong_count() > 0);
        let entry = pending.entry((query.to_string(), limit)).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let lock = Arc::new(YtQueryLock::new(()));
            *entry = Arc::downgrade(&lock);
            lock
        })
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        fetch: impl std::future::Future<Output = anyhow::Result<Vec<YTVideo>>>,
    ) -> anyhow::Result<Vec<YTVideo>> {
        let cached = || {
            self.results
                .lock()
                .unwrap()
                .get(Instant::now(), query, limit)
        };
        if let Some(videos) = cached() {
            return Ok(videos);
        }
        self.refusal.check(Instant::now())?;

        // Another provider may be matching exactly the same track.
        let lock = self.query_lock(query, limit);
        let _guard = lock.lock().await;
        if let Some(videos) = cached() {
            return Ok(videos);
        }
        // A refusal during the wait should drain the queue without spending a turn per miss.
        self.throttle
            .wait_checked(|| self.refusal.check(Instant::now()))
            .await?;
        let videos = fetch.await?;
        self.results
            .lock()
            .unwrap()
            .insert(Instant::now(), query, limit, &videos);
        Ok(videos)
    }

    /// Another lookup can start a pause while this one is in flight. Check before each
    /// client and address retry, without counting a skipped request as a fresh refusal.
    async fn request<Fut>(
        &self,
        mode: YtSearchMode,
        send: impl Fn(bool) -> Fut,
    ) -> anyhow::Result<serde_json::Value>
    where
        Fut: std::future::Future<Output = anyhow::Result<serde_json::Value>>,
    {
        let pause = match mode {
            YtSearchMode::Lookup => Some(&self.refusal),
            YtSearchMode::HealthCheck => None,
        };
        let started = Instant::now();
        if let Some(pause) = pause {
            pause.check(started)?;
        }
        let data = with_ipv4_fallback(&self.prefer_ipv4_until, pause, send).await;
        self.refusal.record(started, Instant::now(), &data);
        data
    }
}

async fn yt_search(client: &Client, query: &str, limit: usize) -> anyhow::Result<Vec<YTVideo>> {
    YT_SEARCHES
        .search(
            query,
            limit,
            yt_search_clients(client, query, limit, YtSearchMode::Lookup),
        )
        .await
}

/// Sends a YouTube search, over IPv4 only if `ipv4`.
async fn yt_search_request(
    client: &Client,
    body: &serde_json::Value,
    ipv4: bool,
) -> anyhow::Result<serde_json::Value> {
    let mut request = client
        .post("https://www.youtube.com/youtubei/v1/search")
        .header("User-Agent", "Mozilla/5.0")
        .header("Accept-Language", "en-US,en;q=0.9")
        .query(&[("key", "AIzaSyDummyKey")])
        .json(body);
    if ipv4 {
        request = request.local_address(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }
    let resp = request.send().await?;
    if matches!(resp.status().as_u16(), 403 | 429) {
        return Err(YtSearchRefused(resp.status()).into());
    }
    response_json(resp).await
}

/// Runs `search` with normal address selection and, if YouTube refuses it, over IPv4: YouTube
/// often blocks an IPv6 network while the same machine's IPv4 address works. `prefer_ipv4_until`
/// remembers that it did, so that later searches start there.
async fn with_ipv4_fallback<T, Fut>(
    prefer_ipv4_until: &Mutex<Option<Instant>>,
    pause: Option<&YtRefusal>,
    search: impl Fn(bool) -> Fut,
) -> anyhow::Result<T>
where
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let can_retry = || pause.is_none_or(|p| p.check(Instant::now()).is_ok());
    let preferred = *prefer_ipv4_until.lock().unwrap();
    if preferred.is_some_and(|until| Instant::now() < until) {
        let ipv4_error = match search(true).await {
            Ok(found) => return Ok(found),
            Err(error) => error,
        };
        // A concurrent lookup may already have renewed the preference.
        {
            let mut current = prefer_ipv4_until.lock().unwrap();
            if *current == preferred {
                *current = None;
            }
        }
        if !can_retry() {
            return Err(ipv4_error);
        }
        return match search(false).await {
            // Preserve a refusal in either direction so we don't retry every client.
            Err(_) if ipv4_error.is::<YtSearchRefused>() => Err(ipv4_error),
            result => result,
        };
    }
    let refused = match search(false).await {
        Err(e) if e.is::<YtSearchRefused>() && can_retry() => e,
        result => return result,
    };
    match search(true).await {
        Ok(found) => {
            tracing::info!("YouTube refused a search, but answers over IPv4");
            *prefer_ipv4_until.lock().unwrap() = Some(Instant::now() + YT_IPV4_TTL);
            Ok(found)
        }
        Err(e) => {
            tracing::debug!("YouTube search over IPv4 failed too: {e:#}");
            Err(refused)
        }
    }
}

/// Always asks YouTube, as the health check needs. Other callers use [`yt_search`].
pub async fn yt_search_simple(
    client: &Client,
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<YTVideo>> {
    yt_search_clients(client, query, limit, YtSearchMode::HealthCheck).await
}

/// Searches YouTube with each of `YT_CLIENTS` in turn until one finds videos. Finding none is
/// `Ok` once a client has answered with search results; only when none did (network errors,
/// error statuses, responses without results) is it an error, the last client's.
async fn yt_search_clients(
    client: &Client,
    query: &str,
    limit: usize,
    mode: YtSearchMode,
) -> anyhow::Result<Vec<YTVideo>> {
    let mut answered = false;
    let mut last_error = None;
    for (name, version) in YT_CLIENTS {
        let body = serde_json::json!({
            "context": {"client": {"clientName": name, "clientVersion": version}},
            "query": query,
        });

        let data = YT_SEARCHES
            .request(mode, |ipv4| yt_search_request(client, &body, ipv4))
            .await;
        let data = match data {
            Ok(data) => data,
            // The address is refused, whatever the client.
            Err(error) if error.is::<YtSearchRefused>() => {
                last_error = Some(error);
                break;
            }
            Err(error) => {
                last_error = Some(error.context(format!("{name} client")));
                continue;
            }
        };

        let mut results = vec![];
        let sections = &data["contents"]["twoColumnSearchResultsRenderer"]["primaryContents"]
            ["sectionListRenderer"]["contents"];
        if let Some(sections) = sections.as_array() {
            answered = true;
            'outer: for section in sections {
                if let Some(items) = section["itemSectionRenderer"]["contents"].as_array() {
                    for item in items {
                        if let Some(video) = item.get("videoRenderer") {
                            let length_secs = video["lengthText"]["simpleText"]
                                .as_str()
                                .and_then(parse_duration_secs);
                            if !matches!(length_secs, Some(secs) if secs <= MAX_VIDEO_LENGTH_SECS) {
                                continue;
                            }
                            let id = match video["videoId"].as_str() {
                                Some(id) => id.to_string(),
                                None => continue,
                            };
                            let title = get_text_runs(&video["title"]["runs"]);
                            let channel = {
                                let o = get_text_runs(&video["ownerText"]["runs"]);
                                if o.is_empty() {
                                    get_text_runs(&video["longBylineText"]["runs"])
                                } else {
                                    o
                                }
                            };
                            results.push(YTVideo {
                                title,
                                id,
                                channel,
                                duration_secs: length_secs,
                            });
                            if results.len() >= limit {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }

        if !results.is_empty() {
            return Ok(results);
        }
        if !answered {
            last_error = Some(anyhow::anyhow!(
                "{name} client: no search results in the response"
            ));
        }
    }
    match last_error {
        Some(error) if !answered => Err(error),
        _ => Ok(vec![]),
    }
}

/// How many videos `yt_find_videos` offers for a search.
const YT_FIND_LIMIT: usize = 20;

/// YouTube videos to choose a track's video from: search results for `query`, or just the
/// video a pasted link points to. A linked video YouTube's search doesn't turn up (e.g. one
/// longer than `MAX_VIDEO_LENGTH_SECS`) is still returned, with its id only and no title.
pub async fn yt_find_videos(client: &Client, query: &str) -> anyhow::Result<Vec<YTVideo>> {
    let Some(id) = parse_youtube_video_id(query) else {
        return yt_search(client, query, YT_FIND_LIMIT).await;
    };
    // Searching for a video's id usually finds it, which gives its title and channel.
    let found = yt_search(client, &id, 5)
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|video| video.id == id);
    Ok(vec![found.unwrap_or(YTVideo {
        title: String::new(),
        id,
        channel: String::new(),
        duration_secs: None,
    })])
}

pub async fn yt_create_anon_playlist(
    client: &Client,
    video_ids: &[String],
) -> anyhow::Result<String> {
    let ids = video_ids.join(",");
    let url = format!("http://www.youtube.com/watch_videos?video_ids={ids}");
    let resp = client.get(&url).send().await?;
    let final_url = resp.uri().to_string();

    let parsed = url::Url::parse(&final_url)?;
    let list_id = parsed
        .query_pairs()
        .find(|(k, _)| k == "list")
        .map(|(_, v)| v.to_string())
        .context("no list param in YouTube redirect")?;

    Ok(format!("https://music.youtube.com/watch?list={list_id}"))
}

// ── Search entry points (stream results via channel) ─────────────────────────

/// A track from one of the search backends, before a YouTube match has been resolved.
enum RawTrack {
    Bp(BPTrack),
    Sc(SCTrack),
    Vl(VLTrack),
    Tx(TXTrack),
    Sp(SpTrack),
    Am(AMTrack),
    Sz(ShazamTrack),
}

/// Words that mark a bracketed segment of a title as a mix/edit identifier, as opposed to
/// e.g. a label tag or "Official Video" annotation.
pub(crate) const MIX_KEYWORDS: &[&str] = &[
    "remix", "mix", "edit", "bootleg", "flip", "rework", "vip", "dub", "version", "rmx",
];

/// Extracts a mix/remix tag from a title, e.g. "Artist - Track (Someone Remix)" -> `Some("someone remix")`.
/// Bracketed groups are preferred; separator-delimited suffixes such as "- Extended Mix" are
/// also recognized.
fn extract_mix_tag(title: &str) -> Option<String> {
    let lower = title.to_lowercase();
    let mut result = bracketed_mix_tag(&lower);
    if result.is_none() {
        // A sizeable number of label uploads use an unbracketed suffix, e.g.
        // "Artist - Track - Extended Mix". Only inspect complete separator-delimited
        // segments here; treating any occurrence of "mix" as a version would create false
        // positives for legitimate track names.
        for segment in title_segments(&lower).into_iter().rev() {
            let segment = segment.trim();
            if MIX_KEYWORDS.iter().any(|k| {
                segment
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word == *k)
            }) {
                result = Some(segment.to_string());
                break;
            }
        }
    }
    result
}

/// The last bracketed group of a lowercase title that names a mix, as in "track (someone remix)".
/// Groups may nest, as in "(stein (us) remix)".
fn bracketed_mix_tag(lower: &str) -> Option<String> {
    bracketed_mix_tags(lower).pop()
}

/// The bracketed groups of a lowercase title that name a mix, in order.
fn bracketed_mix_tags(lower: &str) -> Vec<String> {
    let mut result = vec![];
    let mut opened = vec![];
    for (i, c) in lower.char_indices() {
        match c {
            '(' | '[' => opened.push(i),
            ')' | ']' => {
                let Some(start) = opened.pop() else {
                    continue;
                };
                if opened.is_empty() {
                    let inner = lower[start + 1..i].trim();
                    if MIX_KEYWORDS.iter().any(|k| inner.contains(k)) {
                        result.push(inner.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    result
}

impl RawTrack {
    fn yt_query(&self) -> String {
        let artists =
            crate::utils::strip_artist_disambiguators(&self.expected_artists().join(", "));
        let title = crate::utils::strip_feat(self.expected_title());
        match self.expected_mix() {
            Some(mix) if token_recall(&mix, &title) < 0.8 => {
                format!("{artists} {title} {mix}")
            }
            Some(_) | None => format!("{artists} {title}"),
        }
    }

    fn expected_label(&self) -> Option<&str> {
        match self {
            RawTrack::Bp(t) => Some(t.label.as_str()),
            RawTrack::Sc(t) => t.label.as_deref(),
            RawTrack::Vl(t) => Some(t.label.as_str()),
            RawTrack::Tx(t) => Some(t.label.as_str()),
            RawTrack::Sp(_) => None,
            RawTrack::Am(_) => None,
            RawTrack::Sz(_) => None,
        }
        .filter(|label| !label.trim().is_empty())
    }

    fn expected_title(&self) -> &str {
        match self {
            RawTrack::Bp(t) => &t.track_name,
            RawTrack::Sc(t) => &t.track_name,
            RawTrack::Vl(t) => &t.track_name,
            RawTrack::Tx(t) => &t.track_name,
            RawTrack::Sp(t) => &t.track_name,
            RawTrack::Am(t) => &t.track_name,
            RawTrack::Sz(t) => &t.title,
        }
    }

    fn expected_artists(&self) -> &[String] {
        match self {
            RawTrack::Bp(t) => &t.artists,
            RawTrack::Sc(t) => &t.artists,
            RawTrack::Vl(t) => &t.artists,
            RawTrack::Tx(t) => &t.artists,
            RawTrack::Sp(t) => &t.artists,
            RawTrack::Am(t) => &t.artists,
            RawTrack::Sz(t) => &t.artists,
        }
    }

    /// The remix/mix identity this track is expected to match on YouTube, if any.
    /// Beatport, Volumo, and Traxsource expose it as a separate field, and Apple Music's is split
    /// off its title when parsed; SoundCloud and Spotify embed it in the track name.
    fn expected_mix(&self) -> Option<String> {
        match self {
            RawTrack::Bp(t) => (!is_original_mix(&t.mix_name)).then(|| t.mix_name.clone()),
            RawTrack::Sc(t) => extract_mix_tag(&t.track_name),
            RawTrack::Vl(t) => (!is_original_mix(&t.mix_name)).then(|| t.mix_name.clone()),
            RawTrack::Tx(t) => (!is_original_mix(&t.mix_name)).then(|| t.mix_name.clone()),
            RawTrack::Sp(t) => extract_mix_tag(&t.track_name),
            RawTrack::Am(t) => t.mix_name.clone().filter(|m| !is_original_mix(m)),
            RawTrack::Sz(t) => extract_mix_tag(&t.title),
        }
    }

    /// A remix named in the track's name besides its mix field, as in Beatport's "Don't Touch
    /// (STEIN (US) Remix)" with the mix "Extended Mix". A cut there, as in "Song (Extended
    /// Mix)", only repeats the mix field. Sources without a mix field have their tag in
    /// `expected_mix` already.
    fn title_mix(&self) -> Option<String> {
        match self {
            RawTrack::Bp(_) | RawTrack::Vl(_) | RawTrack::Tx(_) | RawTrack::Am(_) => {
                bracketed_mix_tag(&self.expected_title().to_lowercase()).filter(|t| !is_cut(t))
            }
            RawTrack::Sc(_) | RawTrack::Sp(_) | RawTrack::Sz(_) => None,
        }
    }

    /// The expected mix when it is set apart from the track's name: a field of its own, a
    /// bracketed tag, or Spotify's " - Someone Remix" suffix (its names never start with the
    /// artist). Otherwise, as in SoundCloud's "Good Time Extended Mix" or "Artist - Good Time
    /// Extended Mix", the tag may run into the name, whose words would pass for a remixer's.
    fn isolated_mix(&self) -> Option<String> {
        match self {
            RawTrack::Sc(t) => bracketed_mix_tag(&t.track_name.to_lowercase()),
            RawTrack::Sp(t) => {
                let lower = t.track_name.to_lowercase();
                bracketed_mix_tag(&lower).or_else(|| {
                    let segments = title_segments(&lower);
                    let segment = segments.last().filter(|_| segments.len() > 1)?.trim();
                    (extract_mix_tag(segment).as_deref() == Some(segment))
                        .then(|| segment.to_string())
                })
            }
            RawTrack::Sz(t) => bracketed_mix_tag(&t.title.to_lowercase()),
            _ => self.expected_mix(),
        }
    }

    fn source(&self) -> TrackSource {
        match self {
            RawTrack::Bp(_) => TrackSource::Beatport,
            RawTrack::Sc(_) => TrackSource::Soundcloud,
            RawTrack::Vl(_) => TrackSource::Volumo,
            RawTrack::Tx(_) => TrackSource::Traxsource,
            RawTrack::Sp(_) => TrackSource::Spotify,
            RawTrack::Am(_) => TrackSource::AppleMusic,
            RawTrack::Sz(_) => TrackSource::Shazam,
        }
    }

    fn release_date(&self) -> NaiveDate {
        match self {
            RawTrack::Bp(t) => t.release_date,
            RawTrack::Sc(t) => t.release_date,
            RawTrack::Vl(t) => t.release_date,
            RawTrack::Tx(t) => t.release_date,
            RawTrack::Sp(t) => t.release_date,
            RawTrack::Am(t) => t.release_date,
            RawTrack::Sz(_) => NaiveDate::MIN,
        }
    }

    fn into_track(self, yt_id: String) -> crate::models::Track {
        match self {
            RawTrack::Bp(t) => t.into_track(yt_id),
            RawTrack::Sc(t) => t.into_track(yt_id),
            RawTrack::Vl(t) => t.into_track(yt_id),
            RawTrack::Tx(t) => t.into_track(yt_id),
            RawTrack::Sp(t) => t.into_track(yt_id),
            RawTrack::Am(t) => t.into_track(yt_id),
            RawTrack::Sz(t) => Track {
                yt_id,
                title: t.title,
                artists: t.artists,
                ..Default::default()
            },
        }
    }
}

const MIN_MATCH_SCORE: f64 = 0.72;
const MIN_TITLE_SCORE: f64 = 0.68;
const MIN_ARTIST_SCORE: f64 = 0.50;
const YT_CANDIDATE_LIMIT: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VersionMatch {
    Match,
    /// The video doesn't say which version it is.
    Unknown,
    /// The video names another cut of the same mix, such as a "Radio Edit" of an "Extended Mix".
    OtherCut,
    Contradiction,
}

/// Words of a version tag that name a cut rather than a remix or another recording.
const CUT_WORDS: &[&str] = &[
    "extended", "club", "radio", "original", "short", "long", "full", "12", "12inch", "inch",
    "album", "single", "clean", "explicit", "dirty", "mix", "edit", "version",
];

/// Whether a version tag, such as "Extended Mix" or "Radio Edit", names only a cut.
fn is_cut(tag: &str) -> bool {
    let words = match_tokens(tag);
    !words.is_empty() && words.iter().all(|w| CUT_WORDS.contains(&w.as_str()))
}

/// Words of a version tag that say what any version is rather than which one it is.
const VERSION_FILLER_WORDS: &[&str] = &["mix", "version"];

/// The words that tell a version tag's cut apart, as "extended" for "Extended Mix", leaving out
/// "original", which names none.
fn cut_words(tag: &str) -> HashSet<String> {
    match_tokens(tag)
        .into_iter()
        .filter(|w| {
            CUT_WORDS.contains(&w.as_str())
                && !VERSION_FILLER_WORDS.contains(&w.as_str())
                && w != "original"
        })
        .collect()
}

/// A version tag's words without filler, so that "extended mix" and "extended mix version" are
/// the same version.
fn version_key(tag: &str) -> HashSet<String> {
    match_tokens(tag)
        .into_iter()
        .filter(|w| !VERSION_FILLER_WORDS.contains(&w.as_str()))
        .collect()
}

#[derive(Clone, Debug)]
struct MatchScore {
    total: f64,
    title: f64,
    artist: f64,
    version: VersionMatch,
    candidate_mix: Option<String>,
    /// The matched version credits a remixer, which stands in for the artist.
    credited_version_match: bool,
    disqualified: bool,
}

impl MatchScore {
    fn acceptable(&self) -> bool {
        self.version == VersionMatch::Match && self.acceptable_in_another_version()
    }

    /// Whether the video is the track, though perhaps in another cut than the one expected,
    /// for when no video is confirmed to be that cut.
    fn acceptable_in_another_version(&self) -> bool {
        !self.disqualified
            && self.version != VersionMatch::Contradiction
            && self.title >= MIN_TITLE_SCORE
            && (self.artist >= MIN_ARTIST_SCORE
                || (self.credited_version_match && self.title >= 0.80))
            && self.total >= MIN_MATCH_SCORE
    }
}

fn match_tokens(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(String::from)
        .collect()
}

fn compact_match_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn token_recall(expected: &str, actual: &str) -> f64 {
    let expected = match_tokens(expected);
    if expected.is_empty() {
        return 0.0;
    }
    let actual = match_tokens(actual);
    expected.intersection(&actual).count() as f64 / expected.len() as f64
}

fn normalized_similarity(a: &str, b: &str) -> f64 {
    strsim::normalized_levenshtein(
        &crate::utils::normalize_for_match(a),
        &crate::utils::normalize_for_match(b),
    )
}

fn title_segments(title: &str) -> Vec<&str> {
    let mut segments = vec![title];
    for delimiter in [" - ", " – ", " — ", " | "] {
        segments = segments
            .into_iter()
            .flat_map(|segment| segment.split(delimiter))
            .collect();
    }
    segments
}

fn title_similarity(expected: &str, candidate: &str) -> f64 {
    let segment_similarity = title_segments(candidate)
        .into_iter()
        .map(|segment| normalized_similarity(expected, segment))
        .fold(normalized_similarity(expected, candidate), f64::max);
    0.75 * token_recall(expected, candidate) + 0.25 * segment_similarity
}

/// How a video's version tag `candidate` compares with the expected mix and the tag in the
/// track's name, `title_mix`, as in "Don't Touch (STEIN (US) Remix)" with the mix "Extended
/// Mix". The video must name the remix; its cut is compared on its own, so that "(STEIN (US)
/// Extended Remix)" is the version, "(STEIN (US) Remix) [Radio Mix]" another cut, and "(STEIN
/// (US) Remix)" may be either.
fn version_match(
    expected: Option<&str>,
    title_mix: Option<&str>,
    candidate: Option<&str>,
    full_title: &str,
) -> VersionMatch {
    let Some(title_mix) = title_mix else {
        return mix_version_match(expected, candidate, full_title);
    };
    if token_recall(title_mix, full_title) < 0.8 {
        return VersionMatch::Contradiction;
    }
    // The cut may be bracketed apart from the remix, as in "(Someone Remix) [Radio Mix]".
    let mut tags = bracketed_mix_tags(&full_title.to_lowercase());
    tags.extend(candidate.map(String::from));
    let named = tags.join(" ");
    let Some(expected) = expected else {
        // The original cut of the remix.
        return if cut_words(&named).is_subset(&cut_words(title_mix)) {
            VersionMatch::Match
        } else {
            VersionMatch::OtherCut
        };
    };
    if !is_cut(expected) {
        // Another remix besides the one named in the title: both must be named.
        let combined = format!("{title_mix} {expected}");
        return mix_version_match(Some(&combined), candidate, full_title);
    }
    let expected_cut = cut_words(expected);
    let named_cut: HashSet<String> = cut_words(&named)
        .difference(&cut_words(title_mix))
        .cloned()
        .collect();
    if named_cut.is_empty() {
        if expected_cut.is_empty() {
            VersionMatch::Match
        } else {
            VersionMatch::Unknown
        }
    } else if named_cut == expected_cut {
        VersionMatch::Match
    } else {
        VersionMatch::OtherCut
    }
}

fn mix_version_match(
    expected: Option<&str>,
    candidate: Option<&str>,
    full_title: &str,
) -> VersionMatch {
    match expected {
        None => match candidate {
            None => VersionMatch::Match,
            Some(tag) if is_original_mix(tag) => VersionMatch::Match,
            Some(tag) if is_cut(tag) => VersionMatch::OtherCut,
            Some(_) => VersionMatch::Contradiction,
        },
        Some(expected) => {
            let full_contains_mix = token_recall(expected, full_title) >= 0.8;
            match candidate {
                Some(candidate)
                    if token_recall(expected, candidate) >= 0.8 || full_contains_mix =>
                {
                    VersionMatch::Match
                }
                Some(candidate) if is_cut(expected) && is_cut(candidate) => VersionMatch::OtherCut,
                Some(_) => VersionMatch::Contradiction,
                None if full_contains_mix => VersionMatch::Match,
                // An untagged video may be any cut, but of the original, not a remix.
                None if is_cut(expected) => VersionMatch::Unknown,
                None => VersionMatch::Contradiction,
            }
        }
    }
}

fn has_unwanted_format(raw: &RawTrack, candidate: &YTVideo) -> bool {
    const UNWANTED: &[&str] = &[
        "cover",
        "karaoke",
        "tutorial",
        "reaction",
        "slowed",
        "sped up",
        "nightcore",
        "mashup",
        "preview",
        "teaser",
    ];
    let title = candidate.title.to_lowercase();
    let expected = raw.expected_title().to_lowercase();
    UNWANTED
        .iter()
        .any(|marker| token_recall(marker, &title) == 1.0 && token_recall(marker, &expected) < 1.0)
}

/// Scores title, artist, mix identity and upload quality independently. In particular, a
/// matching title can no longer compensate for a completely absent artist.
fn match_score(raw: &RawTrack, candidate: &YTVideo) -> MatchScore {
    let title = title_similarity(raw.expected_title(), &candidate.title);
    let candidate_identity = format!("{} {}", candidate.title, candidate.channel);
    let compact_identity = compact_match_text(&candidate_identity);
    let artist = raw
        .expected_artists()
        .iter()
        .map(|expected| {
            let expected = crate::utils::strip_artist_disambiguators(expected);
            if compact_identity.contains(&compact_match_text(&expected)) {
                1.0
            } else {
                token_recall(&expected, &candidate_identity)
            }
        })
        .fold(0.0, f64::max);
    let candidate_mix = extract_mix_tag(&candidate.title);
    let expected_mix = raw.expected_mix();
    let title_mix = raw.title_mix();
    let specific_version_expected = expected_mix.is_some() || title_mix.is_some();
    let version = version_match(
        expected_mix.as_deref(),
        title_mix.as_deref(),
        candidate_mix.as_deref(),
        &candidate.title,
    );

    let strong_version_match = specific_version_expected && version == VersionMatch::Match;
    // A generic version such as "Extended Mix" says nothing about who made the upload.
    let credited_version_match = strong_version_match
        && raw.isolated_mix().into_iter().chain(title_mix).any(|m| {
            // A year, as in "2024 Remix", names no one either.
            mix_credits(&m)
                .iter()
                .any(|name| name.chars().any(char::is_alphabetic))
        });
    let version_score = match version {
        VersionMatch::Match if strong_version_match => 0.25,
        VersionMatch::Match => 0.15,
        // Only acceptable when no video is confirmed to be the version, so these only rank
        // the guesses, preferring a video that might be the version over one that names
        // another cut.
        VersionMatch::Unknown => 0.0,
        VersionMatch::OtherCut => -0.05,
        VersionMatch::Contradiction => -0.40,
    };
    let topic_bonus = if candidate.channel.to_lowercase().ends_with(" - topic") {
        0.04
    } else {
        0.0
    };
    let duration_score = match candidate.duration_secs {
        Some(secs) if secs < 45 => -0.25,
        Some(_) => 0.02,
        None => 0.0,
    };
    let disqualified = has_unwanted_format(raw, candidate)
        || candidate.duration_secs.is_some_and(|secs| secs < 45);
    let format_score = if disqualified { -0.50 } else { 0.0 };

    MatchScore {
        total: 0.55 * title
            + 0.30 * artist
            + version_score
            + topic_bonus
            + duration_score
            + format_score,
        title,
        artist,
        version,
        candidate_mix,
        credited_version_match,
        disqualified,
    }
}

fn choose_best_match(raw: &RawTrack, candidates: Vec<YTVideo>) -> Option<YTVideo> {
    let mut scored: Vec<(MatchScore, YTVideo)> = candidates
        .into_iter()
        .map(|candidate| {
            let score = match_score(raw, &candidate);
            tracing::debug!(
                title = candidate.title,
                channel = candidate.channel,
                total = score.total,
                title_score = score.title,
                artist_score = score.artist,
                version = ?score.version,
                acceptable = score.acceptable(),
                "YouTube match candidate"
            );
            (score, candidate)
        })
        .filter(|(score, _)| score.acceptable())
        .collect();
    scored.sort_by(|(a, _), (b, _)| b.total.total_cmp(&a.total));

    let (best_score, best) = scored.first()?;
    if let Some((runner_up_score, _)) = scored.get(1) {
        // A close tie between different detected versions is evidence that the version parser
        // could not confidently disambiguate this result set. Multiple uploads of the same
        // version remain safe and are not rejected.
        if best_score.total - runner_up_score.total < 0.03
            && best_score.candidate_mix.as_deref().map(version_key)
                != runner_up_score.candidate_mix.as_deref().map(version_key)
        {
            return None;
        }
    }
    Some(best.clone())
}

/// The best of the videos that are the track, though perhaps not in the expected version, for
/// when none is confirmed to be it. Ties between versions don't matter: either is a guess.
fn choose_match_in_another_version(raw: &RawTrack, candidates: Vec<YTVideo>) -> Option<YTVideo> {
    candidates
        .into_iter()
        .map(|candidate| (match_score(raw, &candidate), candidate))
        .filter(|(score, _)| score.acceptable_in_another_version())
        .max_by(|(a, _), (b, _)| a.total.total_cmp(&b.total))
        .map(|(_, candidate)| candidate)
}

/// A track's YouTube video.
pub(crate) struct YTMatch {
    pub video: YTVideo,
    /// The video may be another version of the track than the expected one, such as the radio
    /// edit of an extended mix: none was found that names it.
    pub version_unconfirmed: bool,
}

/// Fetches a broad candidate set, then retries with the label only when the cleaner
/// artist/title query did not yield a confident match. Failing that, settles for a video that
/// may be another version. Fails if there is no match and a YouTube search failed.
async fn find_best_match(client: &Client, raw: &RawTrack) -> anyhow::Result<Option<YTMatch>> {
    let confirmed = |video| YTMatch {
        video,
        version_unconfirmed: false,
    };
    let q = raw.yt_query();
    let mut error = None;
    let mut candidates = match yt_search(client, &q, YT_CANDIDATE_LIMIT).await {
        Ok(candidates) => candidates,
        Err(e) if e.is::<YtSearchRefused>() => return Err(e),
        Err(e) => {
            error = Some(e);
            vec![]
        }
    };
    if let Some(best) = choose_best_match(raw, candidates.clone()) {
        return Ok(Some(confirmed(best)));
    }

    if let Some(label) = raw.expected_label() {
        let fallback_q = format!("{q} {label}");
        match yt_search(client, &fallback_q, YT_CANDIDATE_LIMIT).await {
            Ok(more) => {
                if let Some(best) = choose_best_match(raw, more.clone()) {
                    return Ok(Some(confirmed(best)));
                }
                candidates.extend(more);
            }
            Err(e) => error = Some(e),
        }
    }
    match (choose_match_in_another_version(raw, candidates), error) {
        (Some(video), _) => Ok(Some(YTMatch {
            video,
            version_unconfirmed: true,
        })),
        (None, Some(e)) => Err(e),
        (None, None) => Ok(None),
    }
}

/// How many YouTube searches in a row may fail before a search gives up on the rest: without
/// YouTube no source's tracks can be shown, and each may take a while to fail.
const YT_MAX_FAILURES: usize = MATCH_CONCURRENCY;

/// The tracks of a search left out because their YouTube search failed, reported once at its end.
#[derive(Default)]
struct MatchFailures {
    count: usize,
    in_a_row: usize,
    last: Option<anyhow::Error>,
}

impl MatchFailures {
    /// Unwraps a track's match, recording a failure.
    fn take<T>(&mut self, result: anyhow::Result<Option<T>>) -> Option<T> {
        match result {
            Ok(found) => {
                self.in_a_row = 0;
                found
            }
            Err(e) => {
                tracing::warn!("YouTube match failed: {e:#}");
                self.count += 1;
                self.in_a_row += 1;
                self.last = Some(e);
                None
            }
        }
    }

    fn give_up(&self) -> bool {
        self.in_a_row >= YT_MAX_FAILURES
    }

    fn message(&self) -> Option<String> {
        let error = self.last.as_ref()?;
        let tracks = if self.count == 1 { "track" } else { "tracks" };
        let stopped = if self.give_up() {
            ", so the search was stopped"
        } else {
            ""
        };
        Some(format!(
            "YouTube: couldn't look up {} {tracks} found by the search sources{stopped} ({error:#})",
            self.count
        ))
    }

    async fn report(&self, tx: &mpsc::Sender<MsgServer>) {
        if let Some(message) = self.message() {
            report_source_failures(tx, &[message]).await;
        }
    }
}

/// Scores how well a raw track matches a title/artists/mix triple, higher is better. Used by
/// `fixup_track` to pick the best candidate for a track that's already in the collection,
/// as opposed to `score_match` which matches a raw track against a YouTube video.
fn score_raw_match(raw: &RawTrack, title: &str, artists: &[String], mix_name: Option<&str>) -> f64 {
    // Unlike the query sent out to search backends, scoring keeps the title's "feat. X" clause
    // (real signal once we're just comparing candidates) but still drops artist-name
    // disambiguator tags like "(US)"/"(ofc)" (Beatport-only noise, present on both sides here
    // only by scraping accident).
    let clean_artists = crate::utils::strip_artist_disambiguators(&artists.join(" "));
    let target = match mix_name.filter(|m| !is_original_mix(m)) {
        Some(mix) => format!("{clean_artists} {title} {mix}"),
        None => format!("{clean_artists} {title}"),
    };
    let expected = format!(
        "{} {}",
        raw.expected_artists().join(" "),
        raw.expected_title()
    );
    let expected = match raw.expected_mix() {
        Some(mix) => format!("{expected} {mix}"),
        None => expected,
    };
    strsim::normalized_levenshtein(
        &crate::utils::normalize_for_match(&target),
        &crate::utils::normalize_for_match(&expected),
    )
}

/// Overwrites `base`'s fields with `found`'s wherever `found` actually has a value, so a
/// confident match also cleans up existing-but-messy fields (e.g. a title/artists lifted
/// from a YouTube video title), not just missing ones. Fields `found` doesn't have (e.g.
/// `bp_id` when the match came from Traxsource/Volumo) are left as-is on `base`.
fn merge_fixup(mut base: Track, found: Track) -> Track {
    if !found.title.trim().is_empty() {
        base.title = found.title;
    }
    if !found.artists.is_empty() {
        base.artists = found.artists;
    }
    if found.mix_name.is_some() {
        base.mix_name = found.mix_name;
    }
    if found.bp_id.is_some() {
        base.bp_id = found.bp_id;
    }
    if found.release_date.is_some() {
        base.release_date = found.release_date;
    }
    if found.label.is_some() {
        base.label = found.label;
    }
    if found.genre.is_some() {
        base.genre = found.genre;
    }
    if found.bpm.is_some() {
        base.bpm = found.bpm;
    }
    if found.key.is_some() {
        base.key = found.key;
    }
    base
}

/// How long a fixup waits for Traxsource, whose requests queue behind each other's (see
/// [`TX_THROTTLE`]): enough for its own share of a bulk fixup's, but a fixup goes on without it
/// rather than wait for a latest-releases search's or after a rate-limit block.
const TX_FIXUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Searches Beatport, Traxsource, and Volumo for a match on `track`'s title/artists and uses
/// it to fill in missing fields and clean up existing ones, if a candidate scores above the
/// similarity threshold. SoundCloud is skipped since its metadata is too sparse to be useful
/// for fixups, and MusicBrainz isn't wired up to any of these backends.
pub async fn fixup_track(client: Arc<Client>, track: Track) -> anyhow::Result<Option<Track>> {
    Ok(find_fixup(client, &track, |_, _| true).await)
}

/// A high overall score alone can hide a missing remix credit or a different
/// song by the same artist. Require agreement on each field for automatic imports.
fn same_recording(track: &Track, raw: &RawTrack) -> bool {
    use crate::similar::words;
    use crate::utils::{normalize_for_match, strip_artist_disambiguators};
    let artists = |names: &[String]| {
        let credits = names
            .iter()
            .flat_map(|name| CREDIT_SEPARATOR.split(name))
            .collect::<Vec<_>>();
        normalize_for_match(&strip_artist_disambiguators(&credits.join(" ")))
    };
    let mix = track.mix_name.as_deref().filter(|m| !is_original_mix(m));
    let mut catalog_artists = raw.expected_artists().to_vec();
    let catalog_title = video_credits(raw.expected_title(), &mut catalog_artists);
    words(&track.title) == words(&catalog_title)
        && artists(&track.artists) == artists(&catalog_artists)
        && mix.map(words) == raw.expected_mix().as_deref().map(words)
}

async fn find_fixup(
    client: Arc<Client>,
    track: &Track,
    accept: impl Fn(&Track, &RawTrack) -> bool,
) -> Option<Track> {
    let clean_title = crate::utils::strip_feat(&track.title);
    let clean_artists = crate::utils::strip_artist_disambiguators(&track.artists.join(" "));
    let mix_name = track.mix_name.as_deref().filter(|m| !is_original_mix(m));
    let query = match mix_name {
        Some(mix) => format!("{clean_artists} {clean_title} {mix}"),
        None => format!("{clean_artists} {clean_title}"),
    }
    .trim()
    .to_string();
    if query.is_empty() {
        return None;
    }

    let (bp_res, vl_res, tx_res) = tokio::join!(
        bp_search_tracks(&client, &query),
        vl_search_tracks(&client, &query, 10),
        async {
            tokio::time::timeout(TX_FIXUP_DEADLINE, tx_search_tracks(&client, &query))
                .await
                .unwrap_or_else(|_| anyhow::bail!("skipped, as other searches are using it"))
        },
    );
    let bp_tracks = bp_res.unwrap_or_else(|e| {
        tracing::warn!("Beatport fixup search failed: {e}");
        vec![]
    });
    let vl_tracks = vl_res.unwrap_or_else(|e| {
        tracing::warn!("Volumo fixup search failed: {e}");
        vec![]
    });
    let tx_tracks = tx_res.unwrap_or_else(|e| {
        tracing::warn!("Traxsource fixup search failed: {e}");
        vec![]
    });

    let candidates = bp_tracks
        .into_iter()
        .map(RawTrack::Bp)
        .chain(vl_tracks.into_iter().map(RawTrack::Vl))
        .chain(tx_tracks.into_iter().map(RawTrack::Tx));

    let best = candidates
        .filter(|raw| accept(track, raw))
        .map(|raw| {
            (
                score_raw_match(
                    &raw,
                    &track.title,
                    &track.artists,
                    track.mix_name.as_deref(),
                ),
                raw,
            )
        })
        .filter(|(score, _)| *score > 0.5)
        .max_by(|(a, _), (b, _)| a.total_cmp(b));

    best.map(|(_, raw)| {
        let found = raw.into_track(track.yt_id.clone());
        merge_fixup(track.clone(), found)
    })
}

// ── Catalogs ─────────────────────────────────────────────────────────────────

/// The page size of label and artist catalogs, which is also all Beatport serves.
const CATALOG_PAGE_SIZE: usize = 100;
/// How many candidates per result a catalog may supply at most. Many candidates come to
/// nothing: about a third have no acceptable YouTube video, and more than one source can list
/// the same track. Some sources list nearly all of a big label's catalog without a video, so
/// paging on until the limit is reached could take thousands of YouTube searches.
const CATALOG_CANDIDATES_PER_RESULT: usize = 3;
/// How many pages a catalog may fetch beyond those its candidates fill: pre-orders, which
/// are left out, can fill whole pages.
const CATALOG_EXTRA_PAGES: usize = 10;
/// A catalog starts fetching its next page once it has no more candidates than this left, so
/// that the page is usually there before they run out.
const CATALOG_REFILL_THRESHOLD: usize = MATCH_CONCURRENCY;

/// A page's tracks and the next page, if the catalog may go on.
type CatalogBatch = (Vec<RawTrack>, Option<CatalogPage>);
type CatalogPageResult = anyhow::Result<CatalogBatch>;

/// The request for a page of a source's catalog of a label or artist.
enum CatalogPage {
    Beatport {
        url: String,
        page: usize,
    },
    Soundcloud {
        user: SCUser,
        is_label: bool,
        cursor: Option<String>,
    },
    Volumo {
        filter: String,
        offset: usize,
    },
    Traxsource {
        url: String,
        page: usize,
    },
    /// A first request that may need to resolve a name before fetching tracks.
    Pending(futures::future::BoxFuture<'static, CatalogPageResult>),
}

impl CatalogPage {
    /// The first page of `source`'s catalog of the label or artist `name`, or none if the source
    /// has no such label or artist or can't list a catalog.
    async fn first(
        client: &Client,
        source: TrackSource,
        credit: Credit,
        name: &str,
        known_bp_tracks: &KnownBpTracks,
    ) -> anyhow::Result<Option<Self>> {
        Ok(match source {
            TrackSource::Beatport => match credit {
                Credit::Label => bp_find_label(client, name, known_bp_tracks)
                    .await?
                    .map(|label| bp_label_tracks_url(&label)),
                Credit::Artist => bp_find_artist(client, name, known_bp_tracks)
                    .await?
                    .map(|artist| bp_artist_tracks_url(&artist)),
            }
            .map(|url| CatalogPage::Beatport { url, page: 1 }),
            TrackSource::Soundcloud => {
                let is_label = credit == Credit::Label;
                sc_find_person(client, name, is_label)
                    .await?
                    .map(|user| CatalogPage::Soundcloud {
                        user,
                        is_label,
                        cursor: None,
                    })
            }
            TrackSource::Volumo => vl_credit_filter(client, credit, name, None)
                .await?
                .map(|filter| CatalogPage::Volumo { filter, offset: 0 }),
            TrackSource::Traxsource => tx_credit_url(client, credit, name)
                .await?
                .map(|url| CatalogPage::Traxsource { url, page: 1 }),
            TrackSource::Spotify | TrackSource::AppleMusic | TrackSource::Shazam => None,
        })
    }

    /// The page's tracks, newest first, and the next page if the catalog may go on.
    async fn fetch(self, client: Arc<Client>) -> CatalogPageResult {
        let client = client.as_ref();
        Ok(match self {
            CatalogPage::Beatport { url, page } => {
                let (tracks, full) = bp_get_releases(client, &url, page, None).await?;
                let next = full.then(|| CatalogPage::Beatport {
                    url,
                    page: page + 1,
                });
                (raw(tracks, RawTrack::Bp), next)
            }
            CatalogPage::Soundcloud {
                user,
                is_label,
                cursor,
            } => {
                let (mut tracks, next) =
                    sc_get_user_tracks(client, user.id, CATALOG_PAGE_SIZE, cursor.as_deref())
                        .await?;
                if is_label {
                    sc_label_tracks(&mut tracks, &user);
                }
                let next = next.map(|cursor| CatalogPage::Soundcloud {
                    user,
                    is_label,
                    cursor: Some(cursor),
                });
                (raw(tracks, RawTrack::Sc), next)
            }
            CatalogPage::Volumo { filter, offset } => {
                let (rows, tracks) =
                    vl_tracks_page(client, &filter, offset, CATALOG_PAGE_SIZE).await?;
                let next = (rows >= CATALOG_PAGE_SIZE).then(|| CatalogPage::Volumo {
                    filter,
                    offset: offset + rows,
                });
                (raw(tracks, RawTrack::Vl), next)
            }
            CatalogPage::Traxsource { url, page } => {
                let (rows, tracks) = tx_credit_page(client, &url, page).await?;
                let next = (rows >= TX_PAGE_SIZE).then(|| CatalogPage::Traxsource {
                    url,
                    page: page + 1,
                });
                (raw(tracks, RawTrack::Tx), next)
            }
            CatalogPage::Pending(page) => page.await?,
        })
    }
}

/// One source's candidates for a search. A label's or artist's catalog is fetched a page at a
/// time, as the search uses up the candidates it has: tracks without a YouTube video and
/// tracks other sources found too don't become results, so a fixed number of candidates can
/// fall short of the limit. Every page, the first included, is fetched in a task of its own
/// (see [`interleave`]), which is aborted with the catalog.
struct Catalog {
    source: &'static str,
    tracks: VecDeque<RawTrack>,
    next: Option<CatalogPage>,
    refill: Option<tokio::task::JoinHandle<CatalogBatch>>,
    /// How many more candidates pages may add.
    candidates_left: usize,
    /// How many more pages may be fetched.
    pages_left: usize,
}

impl Drop for Catalog {
    fn drop(&mut self) {
        if let Some(refill) = &self.refill {
            refill.abort();
        }
    }
}

impl Catalog {
    /// A catalog with a pending first request and a budget for `limit` results (see
    /// [`CATALOG_CANDIDATES_PER_RESULT`] and [`CATALOG_EXTRA_PAGES`]).
    fn start(
        source: &'static str,
        limit: usize,
        first: impl std::future::Future<Output = CatalogPageResult> + Send + 'static,
    ) -> Self {
        let candidates = limit.saturating_mul(CATALOG_CANDIDATES_PER_RESULT).max(1);
        Catalog {
            source,
            tracks: VecDeque::new(),
            next: Some(CatalogPage::Pending(first.boxed())),
            refill: None,
            candidates_left: candidates,
            pages_left: candidates.div_ceil(CATALOG_PAGE_SIZE) + CATALOG_EXTRA_PAGES,
        }
    }

    /// A source's search results, which aren't paged and are all candidates.
    fn search(
        source: TrackSource,
        results: impl std::future::Future<Output = anyhow::Result<Vec<RawTrack>>> + Send + 'static,
    ) -> Self {
        Catalog::start(source_name(source), usize::MAX, async move {
            Ok((results.await?, None))
        })
    }

    /// `source`'s catalog of the label or artist `name`, with a budget for `limit` results.
    fn open(
        client: &Arc<Client>,
        source: TrackSource,
        credit: Credit,
        name: &str,
        known_bp_tracks: &KnownBpTracks,
        limit: usize,
    ) -> Self {
        let client = Arc::clone(client);
        let name = name.to_string();
        let known_bp_tracks = known_bp_tracks.clone();
        Catalog::start(source_name(source), limit, async move {
            match CatalogPage::first(&client, source, credit, &name, &known_bp_tracks).await? {
                Some(page) => page.fetch(client).await,
                None => Ok((vec![], None)),
            }
        })
    }

    /// Adds a page's candidates, within the budget. Tracks released later than tomorrow are
    /// left out and don't count: they can't be on YouTube yet, and a day is left for time
    /// zones.
    fn add_page(&mut self, tracks: Vec<RawTrack>, next: Option<CatalogPage>) {
        let cutoff = chrono::Local::now().date_naive() + chrono::Duration::days(1);
        let before = self.tracks.len();
        self.tracks.extend(
            tracks
                .into_iter()
                .filter(|t| t.release_date() <= cutoff)
                .take(self.candidates_left),
        );
        self.candidates_left -= self.tracks.len() - before;
        self.next = next.filter(|_| self.candidates_left > 0 && self.pages_left > 0);
    }

    /// Starts fetching the next page if the catalog is running out of candidates.
    fn start_refill(&mut self, client: &Arc<Client>, tx: &mpsc::Sender<MsgServer>) {
        if self.refill.is_some() || self.tracks.len() > CATALOG_REFILL_THRESHOLD {
            return;
        }
        if let Some(page) = self.next.take() {
            self.pages_left -= 1;
            let client = Arc::clone(client);
            let source = self.source;
            let tx = tx.clone();
            self.refill = Some(tokio::spawn(async move {
                // Matching can stop polling the catalog indefinitely with a full buffer.
                match page.fetch(client).await {
                    Ok(page) => page,
                    Err(error) => {
                        report_catalog_failure(&tx, source, error).await;
                        (vec![], None)
                    }
                }
            }));
        }
    }

    /// Adds the page a refill fetched. After a failed page the catalog ends with the
    /// candidates it has.
    fn finish_refill(
        &mut self,
        fetched: Result<CatalogBatch, tokio::task::JoinError>,
    ) -> anyhow::Result<()> {
        self.refill = None;
        let (tracks, next) = fetched.context("page fetch failed")?;
        self.add_page(tracks, next);
        Ok(())
    }

    fn is_done(&self) -> bool {
        self.tracks.is_empty() && self.refill.is_none() && self.next.is_none()
    }
}

fn source_name(source: TrackSource) -> &'static str {
    match source {
        TrackSource::Beatport => "Beatport",
        TrackSource::Soundcloud => "SoundCloud",
        TrackSource::Volumo => "Volumo",
        TrackSource::Traxsource => "Traxsource",
        TrackSource::Spotify => "Spotify",
        TrackSource::AppleMusic => "Apple Music",
        TrackSource::Shazam => "Shazam",
    }
}

/// The catalogs of the label or artist `name` on the selected `sources` that can list one.
fn open_catalogs(
    client: &Arc<Client>,
    credit: Credit,
    name: &str,
    sources: &[TrackSource],
    known_bp_tracks: &KnownBpTracks,
    limit: usize,
) -> Vec<Catalog> {
    CATALOG_SOURCES
        .iter()
        .filter(|source| sources.contains(source))
        .map(|&source| Catalog::open(client, source, credit, name, known_bp_tracks, limit))
        .collect()
}

async fn report_catalog_failure(tx: &mpsc::Sender<MsgServer>, source: &str, e: anyhow::Error) {
    tracing::warn!("{source} search failed: {e:#}");
    report_source_failures(tx, &[format!("{source}: {e:#}")]).await;
}

/// Sources with candidates ready take turns. A source still waiting for its first page
/// when the result limit is reached may contribute nothing and is cancelled without warning.
/// A failed page is reported immediately and the source keeps its remaining candidates.
fn interleave<'a>(
    client: &'a Arc<Client>,
    tx: &'a mpsc::Sender<MsgServer>,
    catalogs: Vec<Catalog>,
) -> impl Stream<Item = RawTrack> + 'a {
    stream::unfold((catalogs, 0), move |(mut catalogs, mut i)| async move {
        loop {
            // Take in finished pages, start the pages that are due and drop finished sources.
            let mut j = 0;
            while j < catalogs.len() {
                let catalog = &mut catalogs[j];
                if let Some(refill) = catalog.refill.as_mut().filter(|r| r.is_finished()) {
                    let fetched = refill.await;
                    if let Err(e) = catalog.finish_refill(fetched) {
                        report_catalog_failure(tx, catalog.source, e).await;
                    }
                }
                catalog.start_refill(client, tx);
                if catalog.is_done() {
                    catalogs.remove(j);
                    if j < i {
                        i -= 1;
                    }
                } else {
                    j += 1;
                }
            }
            if catalogs.is_empty() {
                return None;
            }

            let n = catalogs.len();
            for step in 0..n {
                let j = (i + step) % n;
                if let Some(track) = catalogs[j].tracks.pop_front() {
                    return Some((track, (catalogs, j + 1)));
                }
            }

            // Every source is waiting for a page.
            let refills = catalogs.iter_mut().enumerate().filter_map(|(j, catalog)| {
                let refill = catalog.refill.as_mut()?;
                Some(async move { (j, refill.await) }.boxed())
            });
            let ((j, fetched), _, _) = futures::future::select_all(refills).await;
            if let Err(e) = catalogs[j].finish_refill(fetched) {
                report_catalog_failure(tx, catalogs[j].source, e).await;
            }
        }
    })
}

/// Wraps one backend's results for a [`Catalog`].
fn raw<T>(tracks: Vec<T>, wrap: fn(T) -> RawTrack) -> Vec<RawTrack> {
    tracks.into_iter().map(wrap).collect()
}

/// True if `candidate` names the same artist (or label) as `wanted`, ignoring case and
/// punctuation. A Beatport-style disambiguator on the candidate ("Lucho (AR)") is ignored unless
/// `wanted` carries one too, so a search for "Lucho" finds "Lucho (AR)" while "LuchQ" or "Lucho
/// Salari" never match "Luch".
fn is_same_name(candidate: &str, wanted: &str) -> bool {
    let wanted = crate::utils::normalize_for_match(wanted);
    !wanted.is_empty()
        && (crate::utils::normalize_for_match(candidate) == wanted
            || crate::utils::normalize_for_match(&crate::utils::strip_artist_disambiguators(
                candidate,
            )) == wanted)
}

/// Words that labels often append to their name, so "Defected" and "Defected Records" match.
const LABEL_SUFFIXES: &[&str] = &[
    "records",
    "recordings",
    "recordz",
    "recs",
    "music",
    "label",
    "limited",
    "ltd",
    "digital",
    "audio",
];

/// `name` without the generic words a label may end in ("Defected Records" → "Defected"), or
/// `None` if it has none or consists only of them.
fn strip_label_suffixes(name: &str) -> Option<String> {
    let bare = |w: &str| -> String {
        w.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut end = words.len();
    while end > 1 && LABEL_SUFFIXES.contains(&bare(words[end - 1]).as_str()) {
        end -= 1;
    }
    (end < words.len()).then(|| words[..end].join(" "))
}

/// True if `candidate` names the same label as `wanted`, like [`is_same_name`] but ignoring
/// generic trailing words ("Records", "Music"). Sources without a label-catalog endpoint return
/// anything whose text resembles the query, such as track titles, which this filters out.
pub fn is_same_label(candidate: &str, wanted: &str) -> bool {
    fn core(name: &str) -> String {
        let cleaned: String = name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let mut words: Vec<&str> = cleaned.split_whitespace().collect();
        while words.len() > 1 && words.last().is_some_and(|w| LABEL_SUFFIXES.contains(w)) {
            words.pop();
        }
        words.join(" ")
    }
    let wanted_core = core(wanted);
    is_same_name(candidate, wanted) || (!wanted_core.is_empty() && core(candidate) == wanted_core)
}

/// Words that describe a mix rather than name its remixer, as in "Solomun Extended Remix".
const MIX_DESCRIPTORS: &[&str] = &[
    "extended",
    "club",
    "radio",
    "original",
    "instrumental",
    "vocal",
    "short",
    "long",
    "full",
    "12",
    "12inch",
    "album",
    "single",
    "clean",
    "explicit",
    "dirty",
    "acoustic",
    "live",
    "mixed",
];

/// The remixer names credited by a mix tag, e.g. "Luch & Nils Hoffmann Remix" ->
/// ["Luch", "Nils Hoffmann"]. Everything from the first mix keyword on is dropped. Words that
/// may describe the mix rather than name its remixer give a second, shorter reading: "Solomun
/// Extended Remix" credits "Solomun Extended" or "Solomun", "TV On The Radio Remix" "TV On The
/// Radio" or "TV On The". A tag of descriptors only, such as "Extended Mix", credits no one.
fn mix_credits(mix: &str) -> Vec<String> {
    let bare = |word: &str| -> String {
        word.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let mut words = vec![];
    for word in mix.split_whitespace() {
        if MIX_KEYWORDS.contains(&bare(word).as_str()) {
            break;
        }
        words.push(word);
    }
    let mut credited = words.len();
    while credited > 0 && MIX_DESCRIPTORS.contains(&bare(words[credited - 1]).as_str()) {
        credited -= 1;
    }
    if credited == 0 {
        return vec![];
    }
    let split = |words: &[&str]| -> Vec<String> {
        words
            .join(" ")
            .split([',', '&'])
            .flat_map(|s| s.split(" and ").flat_map(|s| s.split(" x ")))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let mut names = split(&words);
    if credited < words.len() {
        names.extend(split(&words[..credited]));
    }
    names
}

/// True if a track found via plain-text search actually credits `wanted`, as an artist or as a
/// remixer. Sources without an artist-catalog endpoint return anything whose text resembles the
/// query (prefix matches, track titles), which this filters out.
pub fn credits_artist(artists: &[String], track_name: &str, mix_name: &str, wanted: &str) -> bool {
    artists.iter().any(|a| is_same_name(a, wanted))
        || [Some(mix_name.to_string()), extract_mix_tag(track_name)]
            .into_iter()
            .flatten()
            .flat_map(|mix| mix_credits(&mix))
            .any(|name| is_same_name(&name, wanted))
}

/// Tells the client which backends failed, so missing results aren't mistaken for "no matches".
async fn report_source_failures(tx: &mpsc::Sender<MsgServer>, failures: &[String]) {
    if failures.is_empty() {
        return;
    }
    let _ = tx
        .send(MsgServer::Notification {
            message: format!(
                "Some sources failed, results may be incomplete — {}",
                failures.join("; ")
            ),
            kind: "warn".into(),
        })
        .await;
}

async fn run_search<F, Fut>(tx: &mpsc::Sender<MsgServer>, query_id: i64, label: &str, f: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    if let Err(e) = f().await {
        tracing::error!("{label} error: {e}");
        let _ = tx
            .send(MsgServer::Notification {
                message: format!("Search failed: {e}"),
                kind: "error".into(),
            })
            .await;
    }
    let _ = tx.send(MsgServer::SearchComplete { query_id }).await;
}

/// Resolves a YouTube match for each of the catalogs' candidates (see [`interleave`]) and
/// streams it, stopping at `limit` results. The same video found via several backends is only
/// sent once.
async fn stream_raw_tracks(
    client: &Arc<Client>,
    tx: &mpsc::Sender<MsgServer>,
    query_id: i64,
    limit: usize,
    catalogs: Vec<Catalog>,
) {
    let ranked = interleave(client, tx, catalogs).map(|raw| (raw, None));
    stream_matched_tracks(client, tx, query_id, &mut HashSet::new(), limit, ranked).await;
}

async fn resolve_shazam_track(
    client: Arc<Client>,
    candidate: ShazamTrack,
) -> anyhow::Result<Option<(Track, bool)>> {
    let raw = RawTrack::Sz(candidate);
    let Some(found) = find_best_match(&client, &raw).await? else {
        return Ok(None);
    };
    let base = raw.into_track(found.video.id);
    let track = match fixup_track(client, base.clone()).await {
        Ok(Some(track)) => track,
        Ok(None) | Err(_) => base,
    };
    Ok(Some((track, found.version_unconfirmed)))
}

/// Fetches Shazam recommendations, resolves each to a playable YouTube video, and enriches the
/// resulting metadata with the same fixup sources used by the edit dialog.
pub async fn search_shazam_similar(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    track: Track,
    query_id: i64,
    limit: usize,
) {
    run_search(&tx, query_id, "search_shazam_similar", || async {
        let candidates = shazam_similar_tracks_for_track(&client, &track, limit).await?;
        let mut resolved = stream::iter(candidates)
            .map(|candidate| resolve_shazam_track(Arc::clone(&client), candidate))
            .buffer_unordered(4);
        let mut count = 0;
        let mut failures = MatchFailures::default();

        while let Some(result) = resolved.next().await {
            let Some((track, version_unconfirmed)) = failures.take(result) else {
                if failures.give_up() {
                    break;
                }
                continue;
            };
            if tx
                .send(MsgServer::SearchResult {
                    query_id,
                    track,
                    source: TrackSource::Shazam,
                    chart_position: None,
                    version_unconfirmed,
                })
                .await
                .is_err()
            {
                break;
            }
            count += 1;
            if count >= limit {
                break;
            }
        }
        failures.report(&tx).await;
        Ok(())
    })
    .await;
}

/// The sources a text search can ask, in the order their results take turns.
const SEARCH_SOURCES: &[TrackSource] = &[
    TrackSource::Beatport,
    TrackSource::Soundcloud,
    TrackSource::Volumo,
    TrackSource::Traxsource,
    TrackSource::Spotify,
    TrackSource::AppleMusic,
];

/// `source`'s results for a text search.
async fn search_source(
    client: Arc<Client>,
    source: TrackSource,
    query: String,
    limit: usize,
) -> anyhow::Result<Vec<RawTrack>> {
    let (client, query) = (client.as_ref(), query.as_str());
    Ok(match source {
        TrackSource::Beatport => raw(bp_search_tracks(client, query).await?, RawTrack::Bp),
        TrackSource::Soundcloud => raw(sc_search_tracks(client, query, limit).await?, RawTrack::Sc),
        TrackSource::Volumo => raw(vl_search_tracks(client, query, limit).await?, RawTrack::Vl),
        TrackSource::Traxsource => raw(tx_search_tracks(client, query).await?, RawTrack::Tx),
        TrackSource::Spotify => raw(
            spotify::search_tracks(client, query, limit).await?,
            RawTrack::Sp,
        ),
        TrackSource::AppleMusic => raw(
            apple_music::search_tracks(client, query, apple_music::SearchField::Any, limit).await?,
            RawTrack::Am,
        ),
        TrackSource::Shazam => vec![],
    })
}

/// Spotify's tracks by the artist `name`. Its search has no artist-catalog endpoint, so its text
/// search results are checked for the artist.
async fn sp_artist_search(
    client: Arc<Client>,
    name: String,
    limit: usize,
) -> anyhow::Result<Vec<RawTrack>> {
    let mut tracks = spotify::search_tracks(&client, &name, limit).await?;
    tracks.retain(|t| credits_artist(&t.artists, &t.track_name, "", &name));
    Ok(raw(tracks, RawTrack::Sp))
}

/// Apple Music's tracks by the artist `name`. It can search artist names only, though by text,
/// so its results are still checked for the artist.
async fn am_artist_search(
    client: Arc<Client>,
    name: String,
    limit: usize,
) -> anyhow::Result<Vec<RawTrack>> {
    let field = apple_music::SearchField::Artist;
    let mut tracks = apple_music::search_tracks(&client, &name, field, limit).await?;
    // Apple joins its artists into one credit, whose separators also occur within names
    // ("Earth, Wind & Fire"), so it is matched as written too.
    tracks.retain_mut(|t| {
        t.regroup_artist(|credited| is_same_name(credited, &name)) || {
            let mix_name = t.mix_name.as_deref().unwrap_or_default();
            credits_artist(&t.artists, &t.track_name, mix_name, &name)
        }
    });
    Ok(raw(tracks, RawTrack::Am))
}

pub async fn search_fuzzy(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    query: String,
    query_id: i64,
    limit: usize,
    sources: Vec<TrackSource>,
) {
    run_search(&tx, query_id, "search_fuzzy", || async {
        let catalogs = SEARCH_SOURCES
            .iter()
            .filter(|source| sources.contains(source))
            .map(|&source| {
                let results = search_source(Arc::clone(&client), source, query.clone(), limit);
                Catalog::search(source, results)
            })
            .collect();
        stream_raw_tracks(&client, &tx, query_id, limit, catalogs).await;
        Ok(())
    })
    .await;
}

pub async fn search_by_label(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    label_name: String,
    query_id: i64,
    limit: usize,
    sources: Vec<TrackSource>,
    known_bp_tracks: KnownBpTracks,
) {
    run_search(&tx, query_id, "search_by_label", || async {
        if !check_catalog_sources(&tx, &sources, "search by label").await {
            return Ok(());
        }
        // Spotify and Apple Music aren't asked: their searches don't find tracks by label and
        // their results don't name one, so a text search would find only unrelated tracks.
        let catalogs = open_catalogs(
            &client,
            Credit::Label,
            &label_name,
            &sources,
            &known_bp_tracks,
            limit,
        );
        stream_raw_tracks(&client, &tx, query_id, limit, catalogs).await;
        Ok(())
    })
    .await;
}

pub async fn search_by_artist(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    artist_name: String,
    query_id: i64,
    limit: usize,
    sources: Vec<TrackSource>,
    known_bp_tracks: KnownBpTracks,
) {
    run_search(&tx, query_id, "search_by_artist", || async {
        let mut catalogs = open_catalogs(
            &client,
            Credit::Artist,
            &artist_name,
            &sources,
            &known_bp_tracks,
            limit,
        );
        if sources.contains(&TrackSource::Spotify) {
            let results = sp_artist_search(Arc::clone(&client), artist_name.clone(), limit);
            catalogs.push(Catalog::search(TrackSource::Spotify, results));
        }
        if sources.contains(&TrackSource::AppleMusic) {
            let results = am_artist_search(Arc::clone(&client), artist_name.clone(), limit);
            catalogs.push(Catalog::search(TrackSource::AppleMusic, results));
        }
        stream_raw_tracks(&client, &tx, query_id, limit, catalogs).await;
        Ok(())
    })
    .await;
}

/// The sources that can list an artist's or label's catalog: label searches and latest
/// releases use only these. Spotify's results name no label, and Apple Music's search doesn't
/// index labels and allows only about 20 searches a minute, too few for latest releases, which
/// searches many names at once.
pub const CATALOG_SOURCES: &[TrackSource] = &[
    TrackSource::Beatport,
    TrackSource::Soundcloud,
    TrackSource::Volumo,
    TrackSource::Traxsource,
];

/// Tells the client when none of the selected `sources` supports `what`, which would
/// otherwise just complete without results. True if some source does.
async fn check_catalog_sources(
    tx: &mpsc::Sender<MsgServer>,
    sources: &[TrackSource],
    what: &str,
) -> bool {
    if sources.iter().any(|s| CATALOG_SOURCES.contains(s)) {
        return true;
    }
    let _ = tx
        .send(MsgServer::Notification {
            message: format!(
                "Spotify and Apple Music can't {what}. Choose Beatport, SoundCloud, Volumo or \
                 Traxsource in Search options."
            ),
            kind: "warn".into(),
        })
        .await;
    false
}

/// A source that failed for one artist or label of a latest-releases search.
struct NewReleaseFailure {
    source: &'static str,
    name: String,
    error: String,
}

/// A catalog `source`'s releases by the artist or label `name` from `cutoff` to today, newest
/// first. Not every source honors a date range, so all are filtered here.
async fn new_release_tracks(
    client: &Client,
    source: TrackSource,
    name: &str,
    is_label: bool,
    cutoff: NaiveDate,
    known_bp_tracks: &KnownBpTracks,
) -> anyhow::Result<Vec<RawTrack>> {
    let per_source_limit = 100;
    let tracks = match source {
        TrackSource::Beatport if is_label => {
            match bp_find_label(client, name, known_bp_tracks).await? {
                Some(label) => raw(
                    bp_get_label_releases(client, &label, Some(cutoff)).await?,
                    RawTrack::Bp,
                ),
                None => vec![],
            }
        }
        TrackSource::Beatport => match bp_find_artist(client, name, known_bp_tracks).await? {
            Some(artist) => raw(
                bp_get_artist_releases(client, &artist, Some(cutoff)).await?,
                RawTrack::Bp,
            ),
            None => vec![],
        },
        TrackSource::Soundcloud => raw(
            sc_tracks_by_person(client, name, 50, is_label).await?,
            RawTrack::Sc,
        ),
        TrackSource::Volumo if is_label => raw(
            vl_get_label_tracks(client, name, per_source_limit, Some(cutoff)).await?,
            RawTrack::Vl,
        ),
        TrackSource::Volumo => raw(
            vl_get_artist_tracks(client, name, per_source_limit, Some(cutoff)).await?,
            RawTrack::Vl,
        ),
        TrackSource::Traxsource if is_label => raw(
            tx_get_label_tracks(client, name, per_source_limit, Some(cutoff)).await?,
            RawTrack::Tx,
        ),
        TrackSource::Traxsource => raw(
            tx_get_artist_tracks(client, name, per_source_limit, Some(cutoff)).await?,
            RawTrack::Tx,
        ),
        TrackSource::Spotify | TrackSource::AppleMusic | TrackSource::Shazam => vec![],
    };

    // Not-yet-released tracks (pre-order pages) sneak past a lower-bound-only filter, and
    // Beatport's own `publish_date` query param isn't reliably honored server-side, so every
    // source gets the same client-side [cutoff, today] range check regardless of backend.
    let today = chrono::Local::now().date_naive();
    let mut tracks: Vec<_> = tracks
        .into_iter()
        .filter(|t| (cutoff..=today).contains(&t.release_date()))
        .collect();
    tracks.sort_by_key(|t| std::cmp::Reverse(t.release_date()));
    Ok(tracks)
}

/// The failures of a latest-releases search's sources, reported once it ends.
type NewReleaseFailures = Arc<std::sync::Mutex<Vec<NewReleaseFailure>>>;

/// One `source`'s releases by `names` (artist or label, flagged true for a label), each name's
/// newest first as soon as they're fetched, `NEW_RELEASES_CONCURRENCY` names at a time. Every
/// source runs at its own pace, so a slow or rate-limited one (Traxsource, see
/// [`TX_THROTTLE`]) doesn't hold up the others' results. Failures are recorded in `failures`.
fn source_new_releases(
    client: Arc<Client>,
    source: TrackSource,
    names: Arc<[(String, bool)]>,
    cutoff: NaiveDate,
    known_bp_tracks: KnownBpTracks,
    failures: NewReleaseFailures,
) -> impl Stream<Item = RawTrack> + Send + 'static {
    stream::iter(0..names.len())
        .map(move |i| {
            let (client, names) = (client.clone(), names.clone());
            let (failures, known_bp_tracks) = (failures.clone(), known_bp_tracks.clone());
            async move {
                let (name, is_label) = &names[i];
                let result =
                    new_release_tracks(&client, source, name, *is_label, cutoff, &known_bp_tracks)
                        .await;
                result.unwrap_or_else(|e| {
                    let source = source_name(source);
                    tracing::warn!("{source} new-releases search for {name:?} failed: {e:#}");
                    failures.lock().unwrap().push(NewReleaseFailure {
                        source,
                        name: name.clone(),
                        error: format!("{e:#}"),
                    });
                    vec![]
                })
            }
        })
        .buffer_unordered(NEW_RELEASES_CONCURRENCY)
        .flat_map(stream::iter)
}

/// One warning for a latest-releases search's failures, grouped by source, so an incomplete
/// search can be told apart from one without matches.
fn summarize_new_release_failures(failures: &[NewReleaseFailure], names: usize) -> Vec<String> {
    let mut by_source: Vec<(&str, Vec<&NewReleaseFailure>)> = vec![];
    for failure in failures {
        match by_source.iter_mut().find(|(s, _)| *s == failure.source) {
            Some((_, group)) => group.push(failure),
            None => by_source.push((failure.source, vec![failure])),
        }
    }
    by_source
        .into_iter()
        .map(|(source, group)| {
            let first = group[0];
            format!(
                "{source} failed for {} of {names} names (e.g. {}: {})",
                group.len(),
                first.name,
                first.error
            )
        })
        .collect()
}

/// Streams raw tracks' YouTube matches, skipping anything whose resolved YouTube id is already in
/// `seen` — for new releases it is seeded with the ids already in the collection, so this both
/// excludes existing tracks and de-duplicates results found via more than one source/artist/label.
/// YouTube-matches are resolved `MATCH_CONCURRENCY`-wide via `buffered`, which preserves
/// `raw_tracks`' order while overlapping the network round-trips — the dominant cost here, since
/// every candidate needs its own YouTube search. The dedup/send loop itself stays sequential
/// since it's cheap and mutates `seen`. Each raw track may carry a chart position, which is passed
/// on to the client as-is. Results of an unconfirmed version are held back a little (see
/// `MatchOrder`).
async fn stream_matched_tracks(
    client: &Client,
    tx: &mpsc::Sender<MsgServer>,
    query_id: i64,
    seen: &mut HashSet<String>,
    limit: usize,
    raw_tracks: impl Stream<Item = (RawTrack, Option<usize>)>,
) {
    let lookups = raw_tracks.map(|(raw, chart_position)| {
        let client = client.clone();
        async move {
            let vid = find_best_match(&client, &raw).await;
            (raw, chart_position, vid)
        }
    });
    send_matches(tx, query_id, seen, limit, lookups).await;
}

type LookupResult = (RawTrack, Option<usize>, anyhow::Result<Option<YTMatch>>);

async fn send_matches<F: std::future::Future<Output = LookupResult>>(
    tx: &mpsc::Sender<MsgServer>,
    query_id: i64,
    seen: &mut HashSet<String>,
    limit: usize,
    lookups: impl Stream<Item = F>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    // Count until delivery, including completed confirmations behind a slow lookup.
    let buffered = AtomicUsize::new(0);
    let matches = lookups
        .inspect(|_| {
            buffered.fetch_add(1, Relaxed);
        })
        .buffered(MATCH_CONCURRENCY);
    let mut matches = std::pin::pin!(matches);

    let mut order = MatchOrder::new(seen);
    let mut failures = MatchFailures::default();
    let mut count = 0;
    let mut send = async |result| {
        count += 1;
        tx.send(result).await.is_ok() && count < limit
    };
    loop {
        let next = tokio::time::timeout(UNCONFIRMED_WAIT, matches.next()).await;
        let Ok(next) = next else {
            if buffered.load(Relaxed) != 0 {
                continue;
            }
            for result in order.finish() {
                if !send(result).await {
                    failures.report(tx).await;
                    return;
                }
            }
            continue;
        };
        let Some((raw, chart_position, vid)) = next else {
            break;
        };
        buffered.fetch_sub(1, Relaxed);
        let ready = order.next(failures.take(vid).map(|found| {
            let source = raw.source();
            let id = found.video.id.clone();
            let result = MsgServer::SearchResult {
                query_id,
                track: raw.into_track(found.video.id),
                source,
                chart_position,
                version_unconfirmed: found.version_unconfirmed,
            };
            (id, found.version_unconfirmed, result)
        }));
        for result in ready {
            if !send(result).await {
                failures.report(tx).await;
                return;
            }
        }
        if failures.give_up() {
            break;
        }
    }
    for result in order.finish() {
        if !send(result).await {
            break;
        }
    }
    failures.report(tx).await;
}

/// How many more raw tracks' matches a result of an unconfirmed version waits for.
const UNCONFIRMED_HOLD: usize = MATCH_CONCURRENCY;
/// How long to wait for more candidates when the ordered lookup buffer is empty.
const UNCONFIRMED_WAIT: Duration = Duration::from_secs(3);

/// The order in which matches are sent: as they come, except that a result whose version is
/// unconfirmed waits for the next `UNCONFIRMED_HOLD` matches, so that one of them confirmed to
/// be the same video's version gets the video instead. A catalog lists a release's cuts
/// together, and an Extended Mix found only as the Radio Edit's video would otherwise take the
/// video from the Radio Edit. Held results left over at the result limit aren't sent.
struct MatchOrder<'a, T> {
    seen: &'a mut HashSet<String>,
    /// Held results with the arrival they came at, and their video.
    held: VecDeque<(usize, String, T)>,
    arrivals: usize,
}

impl<'a, T> MatchOrder<'a, T> {
    fn new(seen: &'a mut HashSet<String>) -> Self {
        Self {
            seen,
            held: VecDeque::new(),
            arrivals: 0,
        }
    }

    /// Takes the next raw track's match, if it has one, as its video, whether its version is
    /// unconfirmed and the result, and returns the results to send now.
    fn next(&mut self, found: Option<(String, bool, T)>) -> Vec<T> {
        let arrival = self.arrivals;
        self.arrivals += 1;
        // The final arrival in the hold window can still confirm a held video.
        if let Some((id, false, _)) = &found {
            self.held.retain(|(_, held, _)| held != id);
        }
        let mut ready = vec![];
        while let Some((at, _, _)) = self.held.front() {
            if arrival - at < UNCONFIRMED_HOLD {
                break;
            }
            let (_, id, result) = self.held.pop_front().expect("front exists");
            self.seen.insert(id);
            ready.push(result);
        }
        let Some((id, unconfirmed, result)) = found else {
            return ready;
        };
        if self.seen.contains(&id) {
            return ready;
        }
        if unconfirmed {
            if !self.held.iter().any(|(_, held, _)| *held == id) {
                self.held.push_back((arrival, id, result));
            }
        } else {
            self.seen.insert(id);
            ready.push(result);
        }
        ready
    }

    /// The held results, once there are no more matches or none has come for a while.
    fn finish(&mut self) -> Vec<T> {
        self.held
            .drain(..)
            .map(|(_, id, result)| {
                self.seen.insert(id);
                result
            })
            .collect()
    }
}

// Beatport's bot detection is the reason `create_client` impersonates Chrome's TLS
// fingerprint at all (see CLAUDE.md); keep the artist/label fan-out modest so we don't turn
// that into a losing battle. YouTube match resolution overlaps more, but `YT_SEARCHES` sets its
// pace.
const NEW_RELEASES_CONCURRENCY: usize = 8;
const MATCH_CONCURRENCY: usize = 12;
/// The most results a search returns, whatever the client asks for, since every result costs
/// a YouTube search. It's the client's largest option.
pub const SEARCH_MAX_LIMIT: usize = 1000;

/// Parameters for [`search_new_releases`], grouped to keep the function signature manageable.
pub struct NewReleasesQuery {
    pub query_id: i64,
    pub days: i64,
    pub limit: usize,
    pub artists: Vec<String>,
    pub labels: Vec<String>,
    pub existing_yt_ids: HashSet<String>,
    pub sources: Vec<TrackSource>,
    pub known_bp_tracks: KnownBpTracks,
}

/// Searches for recent releases by the collection's top artists and labels, streaming matches
/// via the same `SearchResult`/`SearchComplete` messages as a regular search. Tracks already in
/// the collection are excluded, and duplicates found under more than one artist/label are
/// collapsed into a single result.
pub async fn search_new_releases(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    q: NewReleasesQuery,
) {
    let NewReleasesQuery {
        query_id,
        days,
        limit,
        artists,
        labels,
        existing_yt_ids,
        sources,
        known_bp_tracks,
    } = q;
    let limit = limit.min(SEARCH_MAX_LIMIT);
    run_search(&tx, query_id, "search_new_releases", || async {
        let cutoff = chrono::Local::now().date_naive() - chrono::Duration::days(days);
        let names: Arc<[(String, bool)]> = artists
            .into_iter()
            .map(|a| (a, false))
            .chain(labels.into_iter().map(|l| (l, true)))
            .collect();

        if !check_catalog_sources(&tx, &sources, "search for latest releases").await {
            return Ok(());
        }
        // Each source's tracks are matched as they come, so the result limit takes the first
        // found rather than the newest. The results grid sorts them by release date.
        let failures = NewReleaseFailures::default();
        let per_source = CATALOG_SOURCES
            .iter()
            .filter(|source| sources.contains(source))
            .map(|&source| {
                source_new_releases(
                    client.clone(),
                    source,
                    names.clone(),
                    cutoff,
                    known_bp_tracks.clone(),
                    failures.clone(),
                )
                .boxed()
            });
        let ranked = stream::select_all(per_source).map(|raw| (raw, None));
        let mut seen = existing_yt_ids;
        stream_matched_tracks(&client, &tx, query_id, &mut seen, limit, ranked).await;
        // Reported at the end in one warning, including those of sources still under way when
        // the limit was reached.
        let failures = std::mem::take(&mut *failures.lock().unwrap());
        report_source_failures(&tx, &summarize_new_release_failures(&failures, names.len())).await;
        Ok(())
    })
    .await;
}

/// Streams the YouTube matches of a genre's Beatport top-100 chart, in chart order and tagged
/// with their chart position. Unlike a
/// new-releases search, tracks already in the collection are kept — it's the chart as a whole
/// that's of interest, and the results grid marks the ones already collected.
pub async fn search_beatport_top100(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    genre_id: i64,
    query_id: i64,
    limit: usize,
) {
    run_search(&tx, query_id, "search_beatport_top100", || async {
        let chart = bp_get_genre_top100(&client, genre_id).await?;
        let ranked = stream::iter(
            chart
                .into_iter()
                .map(|(position, track)| (RawTrack::Bp(track), Some(position))),
        );
        stream_matched_tracks(&client, &tx, query_id, &mut HashSet::new(), limit, ranked).await;
        Ok(())
    })
    .await;
}

/// Streams the YouTube matches of Traxsource's (cross-genre) top-100 chart, in chart order and
/// tagged with their chart position. Like the Beatport chart, collected tracks are kept.
pub async fn search_traxsource_top100(
    client: Arc<Client>,
    tx: mpsc::Sender<MsgServer>,
    query_id: i64,
    limit: usize,
) {
    run_search(&tx, query_id, "search_traxsource_top100", || async {
        let chart = tx_get_top100(&client).await?;
        let ranked = stream::iter(
            chart
                .into_iter()
                .map(|(position, track)| (RawTrack::Tx(track), Some(position))),
        );
        stream_matched_tracks(&client, &tx, query_id, &mut HashSet::new(), limit, ranked).await;
        Ok(())
    })
    .await;
}

#[cfg(test)]
mod top100_tests {
    use super::*;

    #[test]
    fn test_bp_url_encodes_slugs() {
        assert_eq!(
            bp_url(&["artist", "rbør", "1099363", "tracks"]),
            "https://www.beatport.com/artist/rb%C3%B8r/1099363/tracks"
        );
        assert_eq!(
            bp_url(&["label", "a/b", "1", "tracks"]),
            "https://www.beatport.com/label/a%2Fb/1/tracks"
        );
    }

    #[test]
    fn test_parse_bp_top100() {
        let json = serde_json::json!({"props": {"pageProps": {"dehydratedState": {"queries": [
            {"queryKey": ["genre-6"], "state": {"data": {"id": 6, "name": "Techno"}}},
            {
                "queryKey": ["genre-6-top-100-tracks-per_page=100&hype=false"],
                "state": {"data": {"results": [
                    {
                        "id": 2, "name": "We Come 1", "mix_name": "Adam Beyer Remix",
                        "new_release_date": "2026-09-25", "bpm": 134,
                        "artists": [{"name": "Faithless"}],
                        "key": {"name": "Bb Major"},
                        "genre": {"name": "Techno (Peak Time / Driving)"},
                        "release": {"label": {"name": "Drumcode"}},
                        "isrc": "GBUR62001398"
                    },
                    {"id": 3, "name": "Missing required fields"},
                    {
                        "id": 1, "name": "Second", "mix_name": "Original Mix",
                        "new_release_date": "2026-10-01", "artists": [],
                        "release": {"label": {"name": "Label"}}
                    }
                ]}}
            }
        ]}}}});
        let chart = parse_bp_top100(&json).unwrap();
        assert_eq!(
            chart
                .iter()
                .map(|(pos, t)| (*pos, t.track_id))
                .collect::<Vec<_>>(),
            [(1, 2), (3, 1)],
            "chart order and positions are kept; an unparseable entry leaves a gap"
        );
        let tracks: Vec<BPTrack> = chart.into_iter().map(|(_, t)| t).collect();
        assert_eq!(tracks[0].track_name, "We Come 1");
        assert_eq!(tracks[0].mix_name, "Adam Beyer Remix");
        assert_eq!(tracks[0].artists, ["Faithless"]);
        assert_eq!(tracks[0].label, "Drumcode");
        assert_eq!(tracks[0].key.as_deref(), Some("Bb Major"));
        assert_eq!(tracks[0].genre, ["Techno (Peak Time / Driving)"]);
    }

    #[test]
    fn test_parse_tx_top100() {
        let row = |pos: &str, id: &str, title: &str, date: &str| {
            format!(
                r#"<div data-trid="{id}" class="trk-row play-trk">
                  <div class="trk-cell tnum-pos"><div class="tnum">{pos}</div></div>
                  <div class="trk-cell title"><img src="x.svg"><a href="/track/{id}/x">{title}</a>
                    <span class="version">Extended Remix <span class="duration">(5:51)</span></span>
                  </div>
                  <div class="trk-cell artists">
                    <a href="/artist/1/a" class="com-artists">Lovebirds</a>,
                    <a href="/artist/2/b" class="com-artists">Stee Downes</a>
                    <a href="/artist/3/c" class="com-remixers">Schmoov!</a>
                  </div>
                  <div class="trk-cell label"><a href="/label/847/w">Winding Road</a></div>
                  <div class="trk-cell genre"><a href="/genre/3/s">Soul / Funk / Disco</a></div>
                  <div class="trk-cell r-date">{date}</div>
                </div>"#
            )
        };
        let html = format!(
            r#"<div class="trklist">
              <div class="trk-row hdr"><div class="trk-cell tnum-pos">POS.</div></div>
              {}{}{}
            </div>"#,
            row("1", "15133019", "Want You In My Soul", "2026-11-13"),
            row("2", "15122054", "Missing date", ""),
            row("3", "15004120", "Vibin'", "2026-10-30"),
        );
        let chart = parse_tx_top100(&html);
        assert_eq!(
            chart
                .iter()
                .map(|(pos, t)| (*pos, t.track_id))
                .collect::<Vec<_>>(),
            [(1, 15133019), (3, 15004120)],
            "chart order and positions are kept; an unparseable row leaves a gap"
        );
        let t = &chart[0].1;
        assert_eq!(t.track_name, "Want You In My Soul");
        assert_eq!(t.mix_name, "Extended Remix");
        assert_eq!(t.artists, ["Lovebirds", "Stee Downes"]);
        assert_eq!(t.label, "Winding Road");
        assert_eq!(t.genre.as_deref(), Some("Soul / Funk / Disco"));
    }

    #[test]
    fn test_parse_bp_top100_without_chart() {
        let json = serde_json::json!({"props": {"pageProps": {"dehydratedState": {"queries": [
            {"queryKey": ["genre-6"], "state": {"data": {}}}
        ]}}}});
        assert!(parse_bp_top100(&json).is_none());
    }
}

#[cfg(test)]
mod remix_match_tests {
    use super::*;
    use crate::models::{BPTrack, SCTrack};

    fn bp_track(track_name: &str, mix_name: &str) -> BPTrack {
        BPTrack {
            artists: vec!["Aquarius Heaven".to_string()],
            bpm: None,
            key: None,
            isrc: None,
            label: "Some Label".to_string(),
            release_date: chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            track_id: 1,
            track_name: track_name.to_string(),
            mix_name: mix_name.to_string(),
            genre: vec![],
        }
    }

    fn video(title: &str) -> YTVideo {
        video_from(title, "Channel")
    }

    fn video_from(title: &str, channel: &str) -> YTVideo {
        YTVideo {
            title: title.to_string(),
            id: "id".to_string(),
            channel: channel.to_string(),
            duration_secs: Some(4 * 60),
        }
    }

    #[test]
    fn extracts_remix_tag_from_parens() {
        assert_eq!(
            extract_mix_tag("Aquarius Heaven - Just Like Magic (Someone Remix)"),
            Some("someone remix".to_string())
        );
        assert_eq!(
            extract_mix_tag("Aquarius Heaven - Just Like Magic (Extended Mix)"),
            Some("extended mix".to_string())
        );
        assert_eq!(
            extract_mix_tag("Aquarius Heaven - Just Like Magic [Official Video]"),
            None
        );
        assert_eq!(extract_mix_tag("Aquarius Heaven - Just Like Magic"), None);
        assert_eq!(
            extract_mix_tag("Aquarius Heaven - Just Like Magic - Extended Mix"),
            Some("extended mix".to_string())
        );
    }

    #[test]
    fn original_mix_prefers_video_without_remix_tag() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let original = video("Aquarius Heaven - Just Like Magic (Original Mix)");
        let remix = video("Aquarius Heaven - Just Like Magic (Someone Remix)");
        assert!(match_score(&raw, &original).total > match_score(&raw, &remix).total);
    }

    #[test]
    fn remix_prefers_video_with_matching_remix_tag() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Someone Remix"));
        let original = video("Aquarius Heaven - Just Like Magic (Original Mix)");
        let matching_remix = video("Aquarius Heaven - Just Like Magic (Someone Remix)");
        let other_remix = video("Aquarius Heaven - Just Like Magic (Other Artist Remix)");
        assert!(match_score(&raw, &matching_remix).total > match_score(&raw, &original).total);
        assert!(match_score(&raw, &matching_remix).total > match_score(&raw, &other_remix).total);
    }

    #[test]
    fn apple_music_remix_matches_its_video_with_a_featured_credit_after_the_version() {
        // Apple's song 499472452.
        let song = crate::apple_music::parse_track(&serde_json::json!({
            "kind": "song",
            "trackId": 499472452_i64,
            "artistName": "Above & Beyond",
            "artistViewUrl": "https://music.apple.com/us/artist/above-beyond/20318188?uo=4",
            "trackName": "You Got To Go (Seven Lions Remix) [feat. Zoë Johnston]",
            "releaseDate": "2012-02-06T12:00:00Z",
        }))
        .unwrap();
        let raw = RawTrack::Am(song);
        let score = match_score(
            &raw,
            &video("Above & Beyond - You Got To Go (Seven Lions Remix)"),
        );
        assert_eq!(score.version, VersionMatch::Match);
        assert!(score.acceptable(), "{score:?}");
    }

    #[test]
    fn parses_track_page_credits() {
        let track = serde_json::json!({
            "artists": [
                { "id": 6223, "name": "Riton", "type": "Artist", "slug": "riton" },
                { "id": 168391, "name": "Kid Enigma", "slug": "kid-enigma" },
                { "name": "no id" },
            ],
            "label": { "id": 59027, "name": "Ministry of Sound Recordings" },
        });
        let (artists, label) = parse_bp_track_credits(&track);
        let artists: Vec<_> = artists
            .iter()
            .map(|a| (a.id, a.display_name.as_str(), a.name.as_str()))
            .collect();
        assert_eq!(
            artists,
            [
                (6223, "Riton", "riton"),
                (168391, "Kid Enigma", "kid-enigma")
            ]
        );
        let label = label.unwrap();
        assert_eq!(label.id, 59027);
        assert_eq!(label.name, "ministry-of-sound-recordings");
    }

    #[test]
    fn known_bp_tracks_match_names_like_searches() {
        let known = KnownBpTracks::new(vec![
            (1, vec!["LuchQ".into()], Some("Defected".into())),
            (
                2,
                vec!["Bedouin".into(), "Luch".into()],
                Some("Crosstown Rebels".into()),
            ),
            (3, vec!["luch".into()], None),
        ]);
        assert_eq!(known.by_artist("Luch"), [2, 3]);
        assert_eq!(known.on_label("crosstown rebels"), [2]);
        assert!(known.on_label("Defected Records").is_empty());
    }

    #[test]
    fn same_artist_requires_the_whole_name() {
        assert!(is_same_name("Luch", "luch"));
        assert!(is_same_name("LUCH", "Luch"));
        assert!(!is_same_name("LuchQ", "Luch"));
        assert!(!is_same_name("LUCH!Q", "Luch"));
        assert!(!is_same_name("Lucho Salari", "Luch"));
        assert!(!is_same_name("Lucho (AR)", "Luch"));
    }

    #[test]
    fn same_artist_ignores_disambiguator_unless_searched_for() {
        assert!(is_same_name("Lucho (AR)", "Lucho"));
        assert!(is_same_name("Lucho (AR)", "Lucho (AR)"));
        assert!(!is_same_name("Lucho (VE)", "Lucho (AR)"));
    }

    fn pick_label(wanted: &str, doc: &str) -> Option<String> {
        let candidates = tx_credit_candidates(&Html::parse_document(doc), Credit::Label);
        pick_credit(Credit::Label, wanted, candidates)
    }

    #[test]
    fn tx_label_candidates_skip_other_links() {
        let doc = r#"<a href="/label/34118/traxsource-weekend-weapons" class="flt">Weekend Weapons</a>
            <div class="trk-row"><div class="trk-cell label"><a href="/label/57/ith">ITH</a></div></div>
            <div class="label-grid"><a href="/label/51/defected?x=1" class="title">Defected</a></div>"#;
        assert_eq!(pick_label("ITH", doc).as_deref(), Some("/label/57/ith"));
        assert_eq!(
            pick_label("Defected", doc).as_deref(),
            Some("/label/51/defected")
        );
        assert_eq!(pick_label("Weekend Weapons", doc), None);
    }

    #[test]
    fn exact_name_beats_an_alias_listed_first() {
        // Volumo ranks "Solid Grooves Records" above the unrelated "Solid Grooves".
        let candidates = [
            ("Solid Grooves Records".to_string(), 319168),
            ("Solid Grooves".to_string(), 906659),
        ];
        assert_eq!(
            pick_credit(Credit::Label, "Solid Grooves", candidates.clone()),
            Some(906659)
        );
        assert_eq!(
            pick_credit(Credit::Label, "Solid Grooves Records", candidates),
            Some(319168)
        );
        // Without an exact name, the source's top-ranked alias.
        let aliases = [
            ("Defected Records".to_string(), 827022),
            ("Defected Records Limited".to_string(), 318532),
        ];
        assert_eq!(
            pick_credit(Credit::Label, "Defected", aliases),
            Some(827022)
        );
        // Artists match by name only, preferring one without a disambiguator, which Volumo
        // lists after "Lucho (VE)" and "Lucho (AR)".
        let artists = [
            ("Lucho Salari".to_string(), 1),
            ("Lucho (VE)".to_string(), 2),
            ("Lucho (AR)".to_string(), 3),
            ("Lucho".to_string(), 4),
        ];
        assert_eq!(
            pick_credit(Credit::Artist, "Lucho", artists.clone()),
            Some(4)
        );
        assert_eq!(
            pick_credit(Credit::Artist, "Lucho (AR)", artists.clone()),
            Some(3)
        );
        assert_eq!(
            pick_credit(Credit::Artist, "Lucho", artists[..3].to_vec()),
            Some(2)
        );
    }

    #[test]
    fn missing_traxsource_credits_are_looked_up_again_sooner() {
        let ago = |secs| std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        let found = Some("/label/1/x".to_string());
        assert!(tx_credit_path_is_fresh(ago(2 * 60 * 60), &found));
        assert!(!tx_credit_path_is_fresh(ago(25 * 60 * 60), &found));
        assert!(tx_credit_path_is_fresh(ago(30 * 60), &None));
        assert!(!tx_credit_path_is_fresh(ago(2 * 60 * 60), &None));
    }

    /// Starts `n` waits on `throttle` and returns when each returned, in order.
    async fn throttle_grants(throttle: &Arc<Throttle>, n: usize) -> Vec<tokio::time::Instant> {
        let waits = (0..n).map(|_| {
            let throttle = throttle.clone();
            tokio::spawn(async move {
                throttle.wait().await;
                tokio::time::Instant::now()
            })
        });
        let mut grants: Vec<_> = join_all(waits)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        grants.sort();
        grants
    }

    #[tokio::test]
    async fn throttle_spaces_requests() {
        let interval = std::time::Duration::from_millis(30);
        let throttle = Arc::new(Throttle::new(interval));
        let grants = throttle_grants(&throttle, 4).await;
        for pair in grants.windows(2) {
            assert!(pair[1] - pair[0] >= interval, "grants {pair:?}");
        }
    }

    #[tokio::test]
    async fn throttle_spaces_waits_that_return_late() {
        // Waits queued while the runtime is busy return no closer together than the interval
        // once it gets to them.
        let interval = std::time::Duration::from_millis(20);
        let throttle = Arc::new(Throttle::new(interval));
        let waits: Vec<_> = (0..3)
            .map(|_| {
                let throttle = throttle.clone();
                tokio::spawn(async move {
                    throttle.wait().await;
                    tokio::time::Instant::now()
                })
            })
            .collect();
        // Let each start waiting, then block the runtime past their turns.
        tokio::task::yield_now().await;
        std::thread::sleep(interval * 4);
        let mut grants: Vec<_> = join_all(waits)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        grants.sort();
        for pair in grants.windows(2) {
            assert!(pair[1] - pair[0] >= interval, "grants {pair:?}");
        }
    }

    #[tokio::test]
    async fn canceled_throttle_waits_hold_up_nothing() {
        let interval = std::time::Duration::from_millis(50);
        let throttle = Arc::new(Throttle::new(interval));
        throttle.wait().await;
        let canceled: Vec<_> = (0..8)
            .map(|_| {
                let throttle = throttle.clone();
                tokio::spawn(async move { throttle.wait().await })
            })
            .collect();
        tokio::task::yield_now().await;
        canceled.iter().for_each(|wait| wait.abort());
        let start = tokio::time::Instant::now();
        throttle.wait().await;
        assert!(
            start.elapsed() < interval * 2,
            "waited {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn throttle_pause_holds_back_waiting_requests() {
        let throttle = Arc::new(Throttle::new(std::time::Duration::from_millis(10)));
        throttle.wait().await;
        let waiting = tokio::spawn({
            let throttle = throttle.clone();
            async move {
                throttle.wait().await;
                tokio::time::Instant::now()
            }
        });
        tokio::task::yield_now().await;
        let pause = std::time::Duration::from_millis(100);
        let paused_at = tokio::time::Instant::now();
        throttle.pause(pause);
        assert!(waiting.await.unwrap() >= paused_at + pause);
    }

    #[tokio::test]
    async fn a_label_search_without_catalog_sources_says_so() {
        let (tx, mut rx) = mpsc::channel(8);
        let client = Arc::new(create_client().unwrap());
        let sources = vec![TrackSource::Spotify, TrackSource::AppleMusic];
        search_by_label(
            client,
            tx,
            "Defected".into(),
            1,
            10,
            sources,
            Default::default(),
        )
        .await;
        let Some(MsgServer::Notification { message, kind }) = rx.recv().await else {
            panic!("expected a notification");
        };
        assert_eq!(kind, "warn");
        assert!(message.starts_with("Spotify and Apple Music can't search by label"));
        assert!(matches!(
            rx.recv().await,
            Some(MsgServer::SearchComplete { query_id: 1 })
        ));
    }

    #[test]
    fn new_release_failures_are_grouped_by_source() {
        let failure = |source, name: &str| NewReleaseFailure {
            source,
            name: name.to_string(),
            error: "HTTP 500".to_string(),
        };
        let failures = [
            failure("Volumo", "Defected"),
            failure("Traxsource", "Solomun"),
            failure("Volumo", "Solomun"),
        ];
        assert_eq!(
            summarize_new_release_failures(&failures, 40),
            [
                "Volumo failed for 2 of 40 names (e.g. Defected: HTTP 500)",
                "Traxsource failed for 1 of 40 names (e.g. Solomun: HTTP 500)",
            ]
        );
    }

    #[test]
    fn label_searches_retry_without_the_suffix() {
        assert_eq!(
            Credit::Label.queries("Defected Records"),
            ["Defected Records", "Defected"]
        );
        assert_eq!(Credit::Label.queries("RADIANT."), ["RADIANT."]);
        assert_eq!(Credit::Label.queries("Records"), ["Records"]);
        assert_eq!(Credit::Artist.queries("Solid Records"), ["Solid Records"]);
        // Traxsource's search for "Defected" lists the label by its short name.
        let short_name_results = r#"<div class="search-grid label-grid">
            <a href="/label/51/defected" class="title">Defected</a></div>"#;
        assert_eq!(
            pick_label("Defected Records", short_name_results).as_deref(),
            Some("/label/51/defected")
        );
    }

    #[test]
    fn tx_pages_count_pre_orders_but_skip_them() {
        let row = |id: u32, date: &str| {
            format!(
                r#"<div data-trid="{id}" class="trk-row play-trk">
                <div class="trk-cell title"><a href="/track/{id}/x">Track {id}</a></div>
                <div class="trk-cell artists"><a class="com-artists" href="/artist/1/a">A</a></div>
                <div class="trk-cell label"><a href="/label/51/defected">Defected</a></div>
                <div class="trk-cell r-date">{date}</div></div>"#
            )
        };
        let html = format!(
            r#"<div class="trk-row hdr"></div>{}{}"#,
            row(
                1,
                r#"<span class="pre-ord-txt">Pre-order for 2099-01-01</span>"#
            ),
            row(2, "2024-05-01"),
        );
        let (rows, tracks) = parse_tx_page(&Html::parse_document(&html));
        assert_eq!(rows, 2);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].track_id, 2);
    }

    #[test]
    fn is_same_label_ignores_generic_suffixes() {
        assert!(is_same_label("RADIANT.", "RADIANT."));
        assert!(is_same_label("Radiant", "RADIANT."));
        assert!(is_same_label("Defected Records", "Defected"));
        assert!(is_same_label("Defected", "Defected Records"));
        assert!(!is_same_label("Tactician Sound", "RADIANT."));
        assert!(!is_same_label("Elliptical Sun Recordings", "Radiant"));
        assert!(!is_same_label("Radiant Sun Recordings", "Radiant"));
        assert!(!is_same_label("Records", ""));
    }

    #[test]
    fn credits_artist_as_artist_or_remixer() {
        let artists = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(credits_artist(
            &artists(&["Bedouin", "Luch"]),
            "The Only One",
            "",
            "Luch"
        ));
        assert!(credits_artist(
            &artists(&["Nils Hoffmann"]),
            "Everlight (Luch Remix)",
            "",
            "Luch"
        ));
        assert!(credits_artist(
            &artists(&["Nils Hoffmann"]),
            "Everlight",
            "Luch & Someone Else Extended Remix",
            "Luch"
        ));
        assert!(!credits_artist(
            &artists(&["Gol'man"]),
            "Luch",
            "Original Mix",
            "Luch"
        ));
        assert!(!credits_artist(&artists(&["LuchQ"]), "Energy", "", "Luch"));
        assert!(credits_artist(
            &artists(&["Joe Smooth"]),
            "Promised Land",
            "Solomun Extended Remix",
            "Solomun"
        ));
        assert!(credits_artist(
            &artists(&["Gang Gang Dance"]),
            "First Communion (TV On The Radio Remix)",
            "",
            "TV On The Radio"
        ));
        assert!(credits_artist(
            &artists(&["Gang Gang Dance"]),
            "First Communion",
            "TV On The Radio Remix",
            "TV On The Radio"
        ));
        assert!(!credits_artist(
            &artists(&["Joe Smooth"]),
            "Promised Land",
            "Extended Mix",
            "Extended"
        ));
        assert!(!credits_artist(
            &artists(&["St.Ego", "Lucho (AR)"]),
            "Choice (Lucho AR Remix)",
            "",
            "Luch"
        ));
    }

    #[test]
    fn rejects_matching_title_when_artist_is_absent() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let wrong = video_from("Wrong Artist - Just Like Magic", "Wrong Artist");
        assert!(choose_best_match(&raw, vec![wrong]).is_none());
    }

    #[test]
    fn rejects_generic_version_by_another_artist() {
        // Naarly's "BORDERLINE (Extended Mix)" and "good time.. (Extended Mix)" matched these.
        let raw = RawTrack::Bp(bp_track("BORDERLINE", "Extended Mix"));
        let wrong = video_from("Borderline (Extended Mix)", "Brooke Lee - Topic");
        assert!(choose_best_match(&raw, vec![wrong]).is_none());
        let raw = RawTrack::Bp(bp_track("good time..", "Extended Mix"));
        let wrong = video_from("Good Time (Extended Mix)", "Release - Topic");
        assert!(choose_best_match(&raw, vec![wrong]).is_none());
    }

    #[test]
    fn rejects_generic_version_labels_by_another_artist() {
        for mix in [
            "Album Version",
            "Single Version",
            "Clean Version",
            "Mixed",
            "2024 Remix",
        ] {
            let raw = RawTrack::Bp(bp_track("Borderline", mix));
            let wrong = video_from(&format!("Borderline ({mix})"), "Brooke Lee - Topic");
            assert!(choose_best_match(&raw, vec![wrong]).is_none(), "{mix}");
        }
    }

    fn sc_track(track_name: &str) -> RawTrack {
        RawTrack::Sc(SCTrack {
            artists: vec!["Naarly".to_string()],
            label: None,
            release_date: chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap(),
            track_name: track_name.to_string(),
            genre: vec![],
        })
    }

    #[test]
    fn unbracketed_mix_in_a_title_does_not_credit_the_title() {
        for title in ["Good Time Extended Mix", "Good Time (Extended Mix)"] {
            let raw = sc_track(title);
            let wrong = video_from(title, "Release - Topic");
            assert!(choose_best_match(&raw, vec![wrong]).is_none(), "{title}");
            let right = video_from(title, "Naarly - Topic");
            assert!(choose_best_match(&raw, vec![right]).is_some(), "{title}");
        }
    }

    fn sp_track(track_name: &str) -> RawTrack {
        RawTrack::Sp(crate::spotify::SpTrack {
            artists: vec!["Aquarius Heaven".to_string()],
            track_name: track_name.to_string(),
            album: None,
            release_date: chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            uri: "spotify:track:id".to_string(),
        })
    }

    #[test]
    fn spotify_version_suffix_credits_its_remixer() {
        let raw = sp_track("Just Like Magic - Someone Remix");
        let label_upload = video_from("Just Like Magic (Someone Remix)", "Some Label");
        assert!(choose_best_match(&raw, vec![label_upload]).is_some());
        let raw = sp_track("Just Like Magic - Extended Mix");
        let wrong = video_from("Just Like Magic (Extended Mix)", "Brooke Lee - Topic");
        assert!(choose_best_match(&raw, vec![wrong]).is_none());
    }

    #[test]
    fn accepts_remix_credit_without_the_artist() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Someone Remix"));
        let label_upload = video_from("Just Like Magic (Someone Remix)", "Some Label");
        assert!(choose_best_match(&raw, vec![label_upload]).is_some());
    }

    #[test]
    fn accepts_artist_from_topic_channel() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let topic_upload = video_from("Just Like Magic", "Aquarius Heaven - Topic");
        assert!(choose_best_match(&raw, vec![topic_upload]).is_some());
    }

    #[test]
    fn matches_a_version_of_a_remix_named_in_the_title() {
        let mut track = bp_track("Don't Touch (STEIN (US) Remix)", "Extended Mix");
        track.artists = vec!["Berin".to_string(), "STEIN (US)".to_string()];
        let raw = RawTrack::Bp(track);
        let extended = video_from(
            "BERIN – Don't Touch (STEIN (US) Extended Remix) [Klub Record]",
            "Power Station",
        );
        assert!(choose_best_match(&raw, vec![extended]).is_some());
        // The remix in another version, perhaps its radio edit.
        let remix = video_from("BERIN - DON'T TOUCH (STEIN (US) REMIX)", "KLUB RECORD");
        assert_eq!(match_score(&raw, &remix).version, VersionMatch::Unknown);
        assert!(choose_best_match(&raw, vec![remix]).is_none());
        let other = video_from("Berin - Don't Touch (Someone Remix)", "Berin - Topic");
        assert_eq!(
            match_score(&raw, &other).version,
            VersionMatch::Contradiction
        );

        let raw = RawTrack::Bp(bp_track("Just Like Magic (Someone Remix)", "Original Mix"));
        let remix = video("Aquarius Heaven - Just Like Magic (Someone Remix)");
        assert!(choose_best_match(&raw, vec![remix]).is_some());
        let original = video("Aquarius Heaven - Just Like Magic");
        assert!(choose_best_match(&raw, vec![original]).is_none());
    }

    #[test]
    fn settles_for_another_cut_of_the_expected_mix() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Extended Mix"));
        for title in [
            "Aquarius Heaven - Just Like Magic",
            "Aquarius Heaven - Just Like Magic (Radio Edit)",
        ] {
            let candidates = vec![video(title)];
            assert!(
                choose_best_match(&raw, candidates.clone()).is_none(),
                "{title}"
            );
            assert!(
                choose_match_in_another_version(&raw, candidates).is_some(),
                "{title}"
            );
        }
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let extended = vec![video("Aquarius Heaven - Just Like Magic (Extended Mix)")];
        assert!(choose_best_match(&raw, extended.clone()).is_none());
        assert!(choose_match_in_another_version(&raw, extended).is_some());
    }

    fn dont_touch_remix() -> RawTrack {
        let mut track = bp_track("Don't Touch (STEIN (US) Remix)", "Extended Mix");
        track.artists = vec!["Berin".to_string(), "STEIN (US)".to_string()];
        RawTrack::Bp(track)
    }

    #[test]
    fn another_cut_of_a_remix_named_in_the_title_is_unconfirmed() {
        let raw = dont_touch_remix();
        for (title, version) in [
            (
                "Berin - Don't Touch (STEIN (US) Remix) [Radio Mix]",
                VersionMatch::OtherCut,
            ),
            (
                "Berin - Don't Touch (STEIN (US) Remix) [Extended Mix]",
                VersionMatch::Match,
            ),
            // The original, not the remix.
            ("Berin - Don't Touch", VersionMatch::Contradiction),
        ] {
            let candidate = video_from(title, "Berin - Topic");
            assert_eq!(match_score(&raw, &candidate).version, version, "{title}");
        }
        let radio = video_from(
            "Berin - Don't Touch (STEIN (US) Remix) [Radio Mix]",
            "Berin - Topic",
        );
        assert!(choose_best_match(&raw, vec![radio.clone()]).is_none());
        assert!(choose_match_in_another_version(&raw, vec![radio]).is_some());
    }

    #[test]
    fn uploads_naming_the_same_cut_differently_are_no_tie() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Extended Mix"));
        let candidates = vec![
            video("Aquarius Heaven - Just Like Magic (Extended Mix)"),
            video("Aquarius Heaven - Just Like Magic (Extended Mix Version)"),
        ];
        assert!(choose_best_match(&raw, candidates).is_some());
    }

    #[test]
    fn a_confirmed_result_takes_the_video_from_an_unconfirmed_one() {
        let mut seen = HashSet::new();
        let mut order = MatchOrder::new(&mut seen);
        let found = |id: &str, unconfirmed, result| Some((id.to_string(), unconfirmed, result));
        // The Extended Mix, found only as the Radio Edit's video, waits.
        assert!(order.next(found("radio", true, "extended")).is_empty());
        assert_eq!(order.next(found("other", false, "other")), ["other"]);
        assert_eq!(
            order.next(found("radio", false, "radio edit")),
            ["radio edit"]
        );
        // Another unconfirmed result waits its turn, then comes out in order.
        assert!(order.next(found("dub", true, "dub")).is_empty());
        for _ in 1..UNCONFIRMED_HOLD {
            assert!(order.next(None).is_empty());
        }
        assert_eq!(order.next(None), ["dub"]);
        assert!(order.next(found("dub", false, "dub again")).is_empty());
        assert!(order.next(found("late", true, "late")).is_empty());
        assert_eq!(order.finish(), ["late"]);
        assert_eq!(seen.len(), 4);
    }

    async fn lookup_after(delay: Duration, unconfirmed: Option<bool>) -> LookupResult {
        tokio::time::sleep(delay).await;
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let found = unconfirmed.map(|version_unconfirmed| YTMatch {
            video: video("Just Like Magic"),
            version_unconfirmed,
        });
        (raw, None, Ok(found))
    }

    #[tokio::test(start_paused = true)]
    async fn slow_lookup_does_not_hide_a_buffered_confirmation() {
        let lookups = stream::iter([
            lookup_after(Duration::ZERO, Some(true)),
            lookup_after(UNCONFIRMED_WAIT + Duration::from_secs(1), None),
            lookup_after(Duration::from_millis(100), Some(false)),
        ]);
        let (tx, mut rx) = mpsc::channel(3);
        send_matches(&tx, 1, &mut HashSet::new(), 3, lookups).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(MsgServer::SearchResult {
                version_unconfirmed: false,
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_source_releases_held_match_after_timeout() {
        let lookups =
            stream::iter([lookup_after(Duration::ZERO, Some(true))]).chain(stream::pending());
        let (tx, mut rx) = mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let mut seen = HashSet::new();
        tokio::time::timeout(
            UNCONFIRMED_WAIT + Duration::from_secs(1),
            send_matches(&tx, 1, &mut seen, 1, lookups),
        )
        .await
        .unwrap();
        assert!(start.elapsed() >= UNCONFIRMED_WAIT);
        assert!(matches!(
            rx.try_recv(),
            Ok(MsgServer::SearchResult {
                version_unconfirmed: true,
                ..
            })
        ));
    }

    #[test]
    fn last_match_in_hold_window_can_confirm_a_video() {
        let mut seen = HashSet::new();
        let mut order = MatchOrder::new(&mut seen);
        assert!(order.next(Some(("id".into(), true, "extended"))).is_empty());
        for _ in 1..UNCONFIRMED_HOLD {
            assert!(order.next(None).is_empty());
        }
        assert_eq!(order.next(Some(("id".into(), false, "radio"))), ["radio"]);
        assert!(order.finish().is_empty());
    }

    #[test]
    fn never_settles_for_another_remix_or_artist() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Extended Mix"));
        for wrong in [
            video("Aquarius Heaven - Just Like Magic (Someone Remix)"),
            video_from("Just Like Magic", "Other Artist - Topic"),
        ] {
            let title = wrong.title.clone();
            assert!(
                choose_match_in_another_version(&raw, vec![wrong]).is_none(),
                "{title}"
            );
        }
        // The original is another recording than a remix.
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Someone Remix"));
        for wrong in [
            video("Aquarius Heaven - Just Like Magic"),
            video("Aquarius Heaven - Just Like Magic (Radio Edit)"),
        ] {
            let title = wrong.title.clone();
            assert!(
                choose_match_in_another_version(&raw, vec![wrong]).is_none(),
                "{title}"
            );
        }
    }

    #[test]
    fn a_cut_in_the_name_only_repeats_the_mix_field() {
        for (name, mix) in [
            ("Just Like Magic (Extended Mix)", "Extended Mix"),
            ("Just Like Magic (Original Mix)", "Original Mix"),
        ] {
            let raw = RawTrack::Bp(bp_track(name, mix));
            assert_eq!(raw.title_mix(), None, "{name}");
        }
    }

    #[test]
    fn rejects_wrong_version_even_when_title_and_artist_match() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Someone Remix"));
        let wrong_version = video("Aquarius Heaven - Just Like Magic (Other Artist Remix)");
        assert!(choose_best_match(&raw, vec![wrong_version]).is_none());
    }

    #[test]
    fn rejects_covers_and_short_clips() {
        let raw = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let cover = video("Aquarius Heaven - Just Like Magic (Piano Cover)");
        let mut clip = video("Aquarius Heaven - Just Like Magic");
        clip.duration_secs = Some(30);
        assert!(choose_best_match(&raw, vec![cover]).is_none());
        assert!(choose_best_match(&raw, vec![clip]).is_none());
    }

    /// Regression test for the "Just Like Magic" case that motivated this change: Beatport
    /// lists the original plus multiple remixes, and picking YouTube's #1 hit for each
    /// query used to return the original video every time regardless of which mix was
    /// being searched for.
    #[tokio::test]
    #[ignore = "hits real YouTube API"]
    async fn real_youtube_disambiguates_remixes() {
        let client = create_client().unwrap();

        let original = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        let original_match = find_best_match(&client, &original)
            .await
            .unwrap()
            .unwrap()
            .video;
        assert!(
            extract_mix_tag(&original_match.title).is_none(),
            "expected the plain original, got {:?}",
            original_match.title
        );

        let luciano = RawTrack::Bp(bp_track("Just Like Magic", "Luciano Remix"));
        let luciano_match = find_best_match(&client, &luciano)
            .await
            .unwrap()
            .unwrap()
            .video;
        assert!(
            luciano_match.title.to_lowercase().contains("luciano"),
            "expected the Luciano remix, got {:?}",
            luciano_match.title
        );

        let roman = RawTrack::Bp(bp_track("Just Like Magic", "Roman Flügel Extended Remix"));
        let roman_match = find_best_match(&client, &roman)
            .await
            .unwrap()
            .unwrap()
            .video;
        assert!(
            roman_match.title.to_lowercase().contains("flügel"),
            "expected a Roman Flügel remix, got {:?}",
            roman_match.title
        );
    }

    #[test]
    fn yt_query_includes_mix_name_for_remixes_but_not_originals() {
        let original = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        assert!(!original.yt_query().contains("Original Mix"));

        let remix = RawTrack::Bp(bp_track("Just Like Magic", "Someone Remix"));
        assert!(remix.yt_query().contains("Someone Remix"));
    }

    #[test]
    fn youtube_import_accepts_video_ids_and_prefers_video_over_playlist() {
        for input in [
            "  a1B-cD_eFgh ",
            "https://youtu.be/a1B-cD_eFgh",
            "https://music.youtube.com/watch?list=PL123&v=a1B-cD_eFgh",
        ] {
            assert_eq!(youtube_import_id(input).unwrap(), "a1B-cD_eFgh");
        }
        for input in [
            "",
            "abcdefghij",
            "abcdefghijkl",
            "abcdefghij!",
            "https://other.com/watch?v=a1B-cD_eFgh",
        ] {
            assert!(youtube_import_id(input).is_err(), "{input}");
        }
        assert!(youtube_import_id("https://youtube.com/playlist?list=PL123")
            .unwrap_err()
            .contains("YouTube playlist"));
    }

    #[test]
    fn youtube_uploads_keep_the_version_and_drop_video_annotations() {
        for (upload, channel, artists, title, mix) in [
            (
                "K-Lone – Yelli (STEIN (US) Remix) [Official Video] [4K]",
                "Club Records",
                vec!["K-Lone"],
                "Yelli",
                Some("STEIN (US) Remix"),
            ),
            (
                "HUGEL & SOLTO — Jamaican (Bam Bam) [Extended Mix] (Official Music Video)",
                "Dance TV",
                vec!["HUGEL & SOLTO"],
                "Jamaican (Bam Bam)",
                Some("Extended Mix"),
            ),
            (
                "Artist - Track - Club Edit | Lyrics",
                "Label",
                vec!["Artist"],
                "Track",
                Some("Club Edit"),
            ),
            (
                "One - Two (Radio Edit)",
                "Artist - Topic",
                vec!["Artist"],
                "One - Two",
                Some("Radio Edit"),
            ),
            (
                "Day - Night",
                "Above & Beyond – Topic",
                vec!["Above & Beyond"],
                "Day - Night",
                None,
            ),
            (
                "Yelli - Extended Mix",
                "K-Lone",
                vec!["K-Lone"],
                "Yelli",
                Some("Extended Mix"),
            ),
            (
                "Madonna - Music [Official Video] (Club Edit)",
                "Label",
                vec!["Madonna"],
                "Music",
                Some("Club Edit"),
            ),
            (
                "Underwater (Lyrics)",
                "Ocean",
                vec!["Ocean"],
                "Underwater",
                None,
            ),
            (
                "B-Side [DJ Nu Bootleg]",
                "Artist",
                vec!["Artist"],
                "B-Side",
                Some("DJ Nu Bootleg"),
            ),
        ] {
            let track = youtube_track(&video_from(upload, channel));
            assert_eq!(track.artists, artists, "{upload}");
            assert_eq!(track.title, title, "{upload}");
            assert_eq!(track.mix_name.as_deref(), mix, "{upload}");
        }
    }

    #[test]
    fn youtube_mix_words_and_label_suffixes_do_not_replace_the_artist() {
        for (upload, title, mix) in [
            (
                "Artist - Track (Extended Mix) [Great Label]",
                "Track",
                Some("Extended Mix"),
            ),
            (
                "Artist - Track (Extended Mix) | Great Label",
                "Track",
                Some("Extended Mix"),
            ),
            (
                "Artist - Track (Someone Remix) (Free Download)",
                "Track",
                Some("Someone Remix"),
            ),
            (
                "Artist - Track (Someone Remix) HQ",
                "Track",
                Some("Someone Remix"),
            ),
            ("Artist - Track Extended Mix", "Track", Some("Extended Mix")),
            ("Artist - Track - Club Edit", "Track", Some("Club Edit")),
            ("Artist - Track - Luna Remix", "Track", Some("Luna Remix")),
            (
                "Beats International - Dub Be Good To Me",
                "Dub Be Good To Me",
                None,
            ),
            ("Dead Prez - Mix It Up (Official Video)", "Mix It Up", None),
            ("Above & Beyond - Sun & Moon", "Sun & Moon", None),
        ] {
            let track = youtube_track(&video_from(upload, "Great Label"));
            assert_eq!(
                track.artists,
                [upload.split_once(" - ").unwrap().0],
                "{upload}"
            );
            assert_eq!(track.title, title, "{upload}");
            assert_eq!(track.mix_name.as_deref(), mix, "{upload}");
        }
        let topic = youtube_track(&video_from(
            "One - Two (Radio Edit) [Remastered]",
            "Artist - Topic",
        ));
        assert_eq!(topic.artists, ["Artist"]);
        assert_eq!(topic.title, "One - Two [Remastered]");
        assert_eq!(topic.mix_name.as_deref(), Some("Radio Edit"));
    }

    #[test]
    fn youtube_presentation_tags_do_not_block_catalog_matches() {
        for suffix in [
            "(Official Video) (4K Remaster)",
            "(Official Video) HD",
            "Official Video",
            "Official Music Video",
            "Official Music Video [HQ]",
            "Official Audio",
            "4K",
            "(with lyrics)",
            "[Explicit]",
            "(Free Download)",
        ] {
            let upload = format!("Rick Astley - Never Gonna Give You Up {suffix}");
            let track = youtube_track(&video_from(&upload, "Label"));
            assert_eq!(track.title, "Never Gonna Give You Up", "{upload}");
            assert_eq!(track.artists, ["Rick Astley"]);
        }
    }

    #[tokio::test]
    async fn youtube_import_falls_back_only_when_oembed_fails() {
        let mut direct = video("Long video");
        direct.duration_secs = None;
        let hit = import_video(Ok(direct), async { panic!("unexpected search") })
            .await
            .unwrap();
        assert_eq!(youtube_track(&hit).length, None);

        let refused = || Err(anyhow::anyhow!("HTTP 401"));
        let hit = import_video(refused(), async {
            let mut result = video_from("Track", "Artist");
            result.duration_secs = Some(211);
            Ok(vec![result])
        })
        .await
        .unwrap();
        let track = youtube_track(&hit);
        assert_eq!(track.length, Some(211));
        assert_eq!(track.title, "Track");
        assert_eq!(track.artists, ["Artist"]);
        assert!(import_video(refused(), async { Ok(vec![video("")]) })
            .await
            .is_err());
        assert!(import_video(refused(), async { anyhow::bail!("offline") })
            .await
            .is_err());
    }

    #[test]
    fn youtube_credits_match_separate_catalog_artists() {
        for (upload, catalog_title, mix) in [
            (
                "Artist feat. Singer - Track (Club Mix)",
                "Track",
                "Club Mix",
            ),
            ("Artist ft. Singer - Track", "Track", "Original Mix"),
            ("Artist - Track feat. Singer", "Track", "Original Mix"),
            ("Artist - Track ft. Singer - Club Mix", "Track", "Club Mix"),
            (
                "Artist - Track ft. Singer (Club Mix)",
                "Track (feat. Singer)",
                "Club Mix",
            ),
            ("Artist featuring Singer - Track", "Track", "Original Mix"),
            ("Artist x Singer - Track", "Track", "Original Mix"),
            ("Artist vs. Singer - Track", "Track", "Original Mix"),
            (
                "Artist - Track (feat. Singer) [Club Mix]",
                "Track feat. Singer",
                "Club Mix",
            ),
        ] {
            let track = youtube_track(&video_from(upload, "Label"));
            assert_eq!(track.artists, ["Artist", "Singer"], "{upload}");
            assert_eq!(track.title, "Track", "{upload}");
            let mut candidate = bp_track(catalog_title, mix);
            candidate.artists = vec!["Artist".into(), "Singer".into()];
            assert!(same_recording(&track, &RawTrack::Bp(candidate)), "{upload}");
        }
        let track = youtube_track(&video_from("Artist & Singer - Track", "Label"));
        let mut candidate = bp_track("Track", "Original Mix");
        candidate.artists = vec!["Artist x Singer".into()];
        assert!(same_recording(&track, &RawTrack::Bp(candidate)));
        let mut remix = bp_track("Track feat. Singer (Luna Remix)", "Original Mix");
        remix.artists = vec!["Artist".into(), "Singer".into()];
        assert!(!same_recording(&track, &RawTrack::Bp(remix)));
    }

    #[test]
    fn video_import_preserves_versions_after_a_pipe() {
        for suffix in ["Luna Bootleg", "Luna Remix", "Luna Edit"] {
            let track = youtube_track(&video_from(
                &format!("Aquarius Heaven - Just Like Magic (Original Mix) | {suffix}"),
                "Label",
            ));
            assert_eq!(track.title, "Just Like Magic");
            assert_eq!(track.mix_name.as_deref(), Some(suffix));
            assert!(!same_recording(
                &track,
                &RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"))
            ));
        }
        let track = youtube_track(&video_from("Artist - Track | [Luna Edit] | Label", "Label"));
        assert_eq!(track.title, "Track");
        assert_eq!(track.mix_name.as_deref(), Some("Luna Edit"));
    }

    #[test]
    fn video_import_compares_titles_in_order() {
        let track = youtube_track(&video_from("Aquarius Heaven - Love Me", "Label"));
        assert!(!same_recording(
            &track,
            &RawTrack::Bp(bp_track("Me Love", "Original Mix"))
        ));
        assert!(same_recording(
            &track,
            &RawTrack::Bp(bp_track("Love Me!", "Original Mix"))
        ));
        let remix = youtube_track(&video_from(
            "Aquarius Heaven - Love Me (Blue Moon Remix)",
            "Label",
        ));
        assert!(!same_recording(
            &remix,
            &RawTrack::Bp(bp_track("Love Me", "Moon Blue Remix"))
        ));
    }

    #[test]
    fn video_import_does_not_erase_an_inline_feature_or_version() {
        let original = RawTrack::Bp(bp_track("Just Like Magic", "Original Mix"));
        for upload in [
            "Aquarius Heaven - Just Like Magic feat. Singer",
            "Aquarius Heaven - Just Like Magic ft. Singer Luna Bootleg",
        ] {
            let track = youtube_track(&video_from(upload, "Label"));
            assert!(!same_recording(&track, &original), "{upload}");
        }
    }

    #[test]
    fn automatic_video_fixup_requires_the_same_recording() {
        let track = youtube_track(&video_from(
            "Aquarius Heaven - Just Like Magic (Luna Remix)",
            "Label",
        ));
        let candidate = |mix| RawTrack::Bp(bp_track("Just Like Magic", mix));
        assert!(same_recording(&track, &candidate("LUNA Remix")));
        assert!(!same_recording(&track, &candidate("Other Remix")));
        assert!(!same_recording(&track, &candidate("Original Mix")));
        let original = youtube_track(&video_from("Just Like Magic", "Aquarius Heaven - Topic"));
        assert!(same_recording(&original, &candidate("Original Mix")));
        assert!(!same_recording(&original, &candidate("Luna Remix")));
        let bootleg = youtube_track(&video_from(
            "Just Like Magic [Bootleg]",
            "Aquarius Heaven - Topic",
        ));
        assert!(!same_recording(&bootleg, &candidate("Original Mix")));
    }

    #[test]
    fn parses_youtube_video_urls() {
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?list=PLabc&v=dQw4w9WgXcQ&si=x",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ&t=42",
            "https://youtu.be/dQw4w9WgXcQ?si=ignored",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            " https://youtube.com/live/dQw4w9WgXcQ ",
        ] {
            assert_eq!(
                parse_youtube_video_id(url),
                Some("dQw4w9WgXcQ".to_string()),
                "{url}"
            );
        }
        for input in [
            "dQw4w9WgXcQ",
            "artist title",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?v=short",
            "https://youtube.com/playlist?list=PLabc123",
            "https://youtube.com/@channel",
        ] {
            assert_eq!(parse_youtube_video_id(input), None, "{input}");
        }
    }

    #[test]
    fn parses_youtube_playlist_urls() {
        assert_eq!(
            parse_youtube_playlist_id(
                "https://music.youtube.com/playlist?list=PLabc_123&si=ignored"
            ),
            Some("PLabc_123".to_string())
        );
        assert_eq!(
            parse_youtube_playlist_id("https://youtube.com/playlist?si=ignored&list=PLabc-123"),
            Some("PLabc-123".to_string())
        );
        assert_eq!(
            parse_youtube_playlist_id("https://example.com/playlist?list=PLabc123"),
            None
        );
        assert_eq!(
            parse_youtube_playlist_id("https://youtube.com/watch?v=abc123"),
            None
        );
    }

    #[test]
    fn parses_embedded_youtube_playlist_tracks() {
        let data = serde_json::json!({
            "metadata": { "playlistMetadataRenderer": { "title": "Indie" } },
            "contents": [{
                "lockupViewModel": {
                    "contentImage": {
                        "thumbnailViewModel": {
                            "image": { "sources": [{ "url": "https://i.ytimg.com/vi/video123/hq.jpg" }] }
                        }
                    },
                    "metadata": {
                        "lockupMetadataViewModel": {
                            "title": { "content": "A song" },
                            "metadata": {
                                "contentMetadataViewModel": {
                                    "metadataRows": [{ "metadataParts": [{ "text": { "content": "An Artist - Topic" } }] }]
                                }
                            }
                        }
                    }
                }
            }]
        });
        let mut tracks = Vec::new();
        collect_playlist_tracks(&data, &mut tracks);
        let tracks = unique_tracks(tracks);

        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].yt_id, "video123");
        assert_eq!(tracks[0].title, "A song");
        assert_eq!(tracks[0].artists, vec!["An Artist"]);
    }
}

#[cfg(test)]
mod shazam_tests {
    use super::*;

    #[test]
    fn parses_similar_song_cards_and_skips_duplicates() {
        let html = r#"
            <section data-test-id="track_impression_similarTracks">
              <div data-test-id="songItem">
                <a data-test-id="track_userevent_similar-songs_songTitle"
                   href="/song/101/first-song"></a>
                <a data-test-id="track_userevent_similar-songs_songTitle"
                   href="/song/101/first-song">First &amp; Song</a>
                <a data-test-id="track_userevent_similar-songs_artistName"
                   aria-label="An Artist &amp; Friends">An Artist &amp; Friends</a>
              </div>
              <div data-test-id="songItem">
                <a data-test-id="track_userevent_similar-songs_songTitle"
                   href="https://www.shazam.com/song/202/second-song">Second Song</a>
                <a data-test-id="track_userevent_similar-songs_artistName">Another Artist</a>
              </div>
              <div data-test-id="songItem">
                <a data-test-id="track_userevent_similar-songs_songTitle"
                   href="/song/101/first-song">Duplicate</a>
                <a data-test-id="track_userevent_similar-songs_artistName">Ignored Artist</a>
              </div>
              <div data-test-id="songItem">
                <a data-test-id="track_userevent_top-tracks_songTitle"
                   href="/song/303/not-similar">Not Similar</a>
              </div>
            </section>
        "#;

        let tracks = parse_shazam_similar_tracks(html, 10);

        assert_eq!(
            tracks,
            vec![
                ShazamTrack {
                    id: 101,
                    title: "First & Song".to_string(),
                    artists: vec!["An Artist & Friends".to_string()],
                    url: "https://www.shazam.com/song/101/first-song".to_string(),
                },
                ShazamTrack {
                    id: 202,
                    title: "Second Song".to_string(),
                    artists: vec!["Another Artist".to_string()],
                    url: "https://www.shazam.com/song/202/second-song".to_string(),
                },
            ]
        );
    }

    #[test]
    fn parses_limit_zero_without_html_work() {
        assert!(parse_shazam_similar_tracks("<div>", 0).is_empty());
    }
}

#[cfg(test)]
mod catalog_tests {
    use std::{
        ops::Range,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    fn track(id: i64, release_date: NaiveDate) -> RawTrack {
        RawTrack::Tx(TXTrack {
            artists: vec!["Artist".into()],
            label: "Label".into(),
            release_date,
            track_id: id,
            track_name: format!("Track {id}"),
            mix_name: String::new(),
            bpm: None,
            key: None,
            genre: None,
        })
    }

    fn released(ids: Range<i64>) -> Vec<RawTrack> {
        let date = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        ids.map(|id| track(id, date)).collect()
    }

    fn pre_orders(ids: Range<i64>) -> Vec<RawTrack> {
        let date = chrono::Local::now().date_naive() + chrono::Duration::days(30);
        ids.map(|id| track(id, date)).collect()
    }

    fn page(tracks: Vec<RawTrack>, next: Option<CatalogPage>) -> CatalogPage {
        CatalogPage::Pending(async move { Ok((tracks, next)) }.boxed())
    }

    /// Pages of `size` tracks without end, counting the pages fetched in `fetched`.
    fn endless(
        n: i64,
        size: i64,
        tracks: fn(Range<i64>) -> Vec<RawTrack>,
        fetched: Arc<AtomicUsize>,
    ) -> CatalogPage {
        CatalogPage::Pending(
            async move {
                fetched.fetch_add(1, Ordering::SeqCst);
                let next = endless(n + 1, size, tracks, Arc::clone(&fetched));
                Ok((tracks(n * size..(n + 1) * size), Some(next)))
            }
            .boxed(),
        )
    }

    fn client() -> Arc<Client> {
        Arc::new(create_client().unwrap())
    }

    fn start(client: &Arc<Client>, first: CatalogPage, limit: usize) -> Catalog {
        Catalog::start("Traxsource", limit, first.fetch(Arc::clone(client)))
    }

    fn id(track: RawTrack) -> i64 {
        match track {
            RawTrack::Tx(t) => t.track_id,
            _ => unreachable!(),
        }
    }

    async fn collect(client: &Arc<Client>, catalogs: Vec<Catalog>) -> Vec<i64> {
        let (tx, _rx) = mpsc::channel(10);
        interleave(client, &tx, catalogs).map(id).collect().await
    }

    #[tokio::test]
    async fn pages_past_pre_orders() {
        let client = client();
        let second = page(released(100..130), None);
        let catalog = start(&client, page(pre_orders(0..100), Some(second)), 10);
        assert_eq!(
            collect(&client, vec![catalog]).await,
            (100..130).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn stops_at_candidate_budget() {
        let client = client();
        let fetched = Arc::new(AtomicUsize::new(0));
        let catalog = start(&client, endless(0, 20, released, fetched), 10);
        assert_eq!(
            collect(&client, vec![catalog]).await,
            (0..30).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn stops_at_page_cap() {
        let client = client();
        let fetched = Arc::new(AtomicUsize::new(0));
        let catalog = start(
            &client,
            endless(0, 100, pre_orders, Arc::clone(&fetched)),
            10,
        );
        assert!(collect(&client, vec![catalog]).await.is_empty());
        assert_eq!(fetched.load(Ordering::SeqCst), 1 + CATALOG_EXTRA_PAGES);
    }

    #[tokio::test]
    async fn passes_over_a_source_waiting_for_a_page() {
        let client = client();
        let stalled = CatalogPage::Pending(futures::future::pending().boxed());
        // One source never answers at all, another stalls on its second page.
        let silent = CatalogPage::Pending(futures::future::pending().boxed());
        let silent = start(&client, silent, 10);
        let waiting = start(&client, page(vec![], Some(stalled)), 10);
        let ready = Catalog::search(TrackSource::Traxsource, async { Ok(released(0..5)) });
        let (tx, _rx) = mpsc::channel(10);
        let tracks = interleave(&client, &tx, vec![silent, waiting, ready])
            .map(id)
            .take(5);
        let ids: Vec<i64> =
            tokio::time::timeout(std::time::Duration::from_secs(5), tracks.collect())
                .await
                .expect("waited for the stalled page");
        assert_eq!(ids, (0..5).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn reports_a_failed_source_while_another_is_waiting() {
        let client = client();
        let silent = CatalogPage::Pending(futures::future::pending().boxed());
        let silent = start(&client, silent, 10);
        let failing = Catalog::search(TrackSource::Beatport, async { anyhow::bail!("HTTP 500") });
        let (tx, mut rx) = mpsc::channel(10);
        let mut tracks = std::pin::pin!(interleave(&client, &tx, vec![silent, failing]));
        let message = tokio::select! {
            _ = tracks.next() => panic!("no source has tracks"),
            message = rx.recv() => message,
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("failure not reported"),
        };
        assert!(matches!(
            message,
            Some(MsgServer::Notification { message, .. }) if message.contains("Beatport: HTTP 500")
        ));
    }

    #[tokio::test]
    async fn reports_failure_even_when_matching_stops_polling_candidates() {
        let client = client();
        let (release, wait) = tokio::sync::oneshot::channel();
        let failing = Catalog::search(TrackSource::Beatport, async move {
            wait.await.unwrap();
            anyhow::bail!("HTTP 500")
        });
        let ready = Catalog::search(TrackSource::Traxsource, async { Ok(released(0..20)) });
        let (tx, mut rx) = mpsc::channel(10);
        let mut tracks = std::pin::pin!(interleave(&client, &tx, vec![ready, failing]));
        for _ in 0..MATCH_CONCURRENCY {
            assert!(tracks.next().await.is_some());
        }
        release.send(()).unwrap();
        let warning = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        assert!(
            matches!(warning, Some(MsgServer::Notification { message, .. })
            if message.contains("Beatport: HTTP 500"))
        );
        while tracks.next().await.is_some() {}
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn keeps_candidates_after_a_failed_page() {
        let client = client();
        let failing = CatalogPage::Pending(async { Err(anyhow::anyhow!("HTTP 500")) }.boxed());
        let catalog = start(&client, page(released(0..5), Some(failing)), 10);
        let (tx, mut rx) = mpsc::channel(10);
        let ids: Vec<i64> = interleave(&client, &tx, vec![catalog])
            .map(id)
            .collect()
            .await;
        assert_eq!(ids, (0..5).collect::<Vec<_>>());
        assert!(matches!(
            rx.try_recv(),
            Ok(MsgServer::Notification { message, .. }) if message.contains("HTTP 500")
        ));
    }
}

#[cfg(test)]
mod youtube_failure_tests {
    use super::*;

    fn refused() -> anyhow::Error {
        YtSearchRefused(wreq::StatusCode::FORBIDDEN).into()
    }

    #[tokio::test]
    async fn refused_searches_move_to_ipv4() {
        let prefer = Mutex::new(None);
        let tried = Mutex::new(vec![]);
        let search = |ipv4: bool| {
            tried.lock().unwrap().push(ipv4);
            async move {
                if ipv4 {
                    Ok(1)
                } else {
                    Err(refused())
                }
            }
        };
        assert_eq!(with_ipv4_fallback(&prefer, None, search).await.unwrap(), 1);
        // The next search starts there.
        assert_eq!(with_ipv4_fallback(&prefer, None, search).await.unwrap(), 1);
        assert_eq!(*tried.lock().unwrap(), [false, true, true]);
    }

    #[tokio::test]
    async fn keeps_the_refusal_when_ipv4_fails_too() {
        let prefer = Mutex::new(None);
        let result: anyhow::Result<()> = with_ipv4_fallback(&prefer, None, |ipv4| async move {
            Err(if ipv4 {
                anyhow::anyhow!("no route")
            } else {
                refused()
            })
        })
        .await;
        assert!(result.unwrap_err().is::<YtSearchRefused>());
        assert!(prefer.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn returns_to_normal_when_preferred_ipv4_fails() {
        let prefer = Mutex::new(Some(Instant::now() + YT_IPV4_TTL));
        let result = with_ipv4_fallback(&prefer, None, |ipv4| async move {
            if ipv4 {
                Err(refused())
            } else {
                Ok(1)
            }
        })
        .await;
        assert_eq!(result.unwrap(), 1);
        assert!(prefer.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn stale_ipv4_failure_preserves_a_renewed_preference() {
        let original = Instant::now() + Duration::from_secs(60);
        let renewed = original + YT_IPV4_TTL;
        let prefer = Mutex::new(Some(original));
        let preference = &prefer;
        with_ipv4_fallback(&prefer, None, |ipv4| async move {
            if ipv4 {
                *preference.lock().unwrap() = Some(renewed);
                return Err(refused());
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(*prefer.lock().unwrap(), Some(renewed));
    }

    #[tokio::test]
    async fn preferred_ipv4_refusal_survives_a_failed_normal_retry() {
        let prefer = Mutex::new(Some(Instant::now() + YT_IPV4_TTL));
        let result: anyhow::Result<()> = with_ipv4_fallback(&prefer, None, |ipv4| async move {
            Err(if ipv4 {
                refused()
            } else {
                anyhow::anyhow!("no route")
            })
        })
        .await;
        assert!(result.unwrap_err().is::<YtSearchRefused>());
    }

    #[test]
    fn a_refusal_pauses_searches_from_the_time_it_arrives() {
        let refusal = YtRefusal(Mutex::new(None));
        let now = Instant::now();
        assert!(refusal.check(now).is_ok());
        refusal.record::<()>(now, now, &Err(anyhow::anyhow!("no route")));
        assert!(refusal.check(now).is_ok());

        let received = now + Duration::from_secs(1);
        refusal.record::<()>(now, received, &Err(refused()));
        assert!(refusal.check(received).is_err());
        // Other failures say nothing about the refusal.
        refusal.record::<()>(received, received, &Err(anyhow::anyhow!("no route")));
        assert!(refusal.check(now + YT_REFUSAL_PAUSE).is_err());
        assert!(refusal.check(received + YT_REFUSAL_PAUSE).is_ok());
    }

    #[test]
    fn only_a_request_started_after_a_refusal_can_end_the_pause() {
        let refusal = YtRefusal(Mutex::new(None));
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        refusal.record::<()>(at(300), at(500), &Err(refused()));
        refusal.record(at(0), at(900), &Ok(()));
        assert!(refusal.check(at(900)).unwrap_err().is::<YtSearchRefused>());

        // A health check started during the pause can confirm recovery.
        refusal.record(at(1000), at(1200), &Ok(()));
        assert!(refusal.check(at(1200)).is_ok());
    }

    #[tokio::test]
    async fn a_concurrent_pause_stops_address_and_client_retries() {
        for prefer_ipv4 in [false, true] {
            let searches = YtSearches::new();
            if prefer_ipv4 {
                *searches.prefer_ipv4_until.lock().unwrap() = Some(Instant::now() + YT_IPV4_TTL);
            }
            let result = searches
                .request(YtSearchMode::Lookup, |ipv4| {
                    assert_eq!(ipv4, prefer_ipv4, "retried on the other address");
                    async {
                        let now = Instant::now();
                        searches.refusal.record::<()>(now, now, &Err(refused()));
                        Err(refused())
                    }
                })
                .await;
            assert!(result.unwrap_err().is::<YtSearchRefused>());
            let before = *searches.refusal.0.lock().unwrap();
            let retry = searches
                .request(YtSearchMode::Lookup, |_| async {
                    panic!("retried with the next client")
                })
                .await;
            assert!(retry.unwrap_err().is::<YtSearchRefused>());
            assert_eq!(*searches.refusal.0.lock().unwrap(), before);
        }
    }

    #[tokio::test]
    async fn health_check_can_still_retry_and_end_a_pause() {
        let searches = YtSearches::new();
        let earlier = Instant::now() - Duration::from_secs(1);
        searches
            .refusal
            .record::<()>(earlier, earlier, &Err(refused()));
        searches
            .request(YtSearchMode::HealthCheck, |ipv4| async move {
                if ipv4 {
                    Ok(serde_json::json!({}))
                } else {
                    Err(refused())
                }
            })
            .await
            .unwrap();
        assert!(searches.refusal.check(Instant::now()).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn overlapping_searches_share_results_even_during_a_later_pause() {
        let searches = YtSearches::new();
        let first = searches.search("track", 5, async {
            tokio::time::sleep(YT_SEARCH_INTERVAL * 2).await;
            Ok(vec![YTVideo {
                id: "first".into(),
                title: "Track".into(),
                channel: "Artist".into(),
                duration_secs: Some(180),
            }])
        });
        let repeat = || searches.search("track", 5, async { panic!("duplicate lookup") });
        let (one, two) = tokio::join!(biased; first, repeat());
        assert_eq!(one.unwrap()[0].id, two.unwrap()[0].id);
        let now = Instant::now();
        searches.refusal.record::<()>(now, now, &Err(refused()));
        assert_eq!(repeat().await.unwrap()[0].id, "first");
        let miss = searches
            .search("track", 20, async { panic!("paused") })
            .await;
        assert!(miss.unwrap_err().is::<YtSearchRefused>());
    }

    #[tokio::test(start_paused = true)]
    async fn canceling_a_lookup_releases_its_duplicate() {
        let searches = YtSearches::new();
        let start = tokio::time::Instant::now();
        let mut first = Box::pin(searches.search("track", 5, std::future::pending()));
        let mut second = Box::pin(searches.search("track", 5, async { Ok(vec![]) }));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        assert!(second.await.unwrap().is_empty());
        // The first request was already sent, so its replacement still has to wait.
        assert!(start.elapsed() >= YT_SEARCH_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_drains_queued_searches_in_one_interval() {
        let searches = YtSearches::new();
        let start = tokio::time::Instant::now();
        let first = searches.search("first", 5, async {
            let started = Instant::now();
            tokio::task::yield_now().await;
            let error = Err(refused());
            searches.refusal.record(started, Instant::now(), &error);
            error
        });
        let queued = |q| searches.search(q, 5, async { panic!("queued request escaped") });
        let (a, b, c) = tokio::join!(biased; first, queued("second"), queued("third"));
        for result in [a, b, c] {
            assert!(result.unwrap_err().is::<YtSearchRefused>());
        }
        assert!(start.elapsed() < YT_SEARCH_INTERVAL * 2);
    }

    #[test]
    fn keeps_found_videos_for_a_while() {
        let video = YTVideo {
            title: "One More Time".into(),
            id: "FGBhQbmPwH8".into(),
            channel: "Daft Punk".into(),
            duration_secs: Some(321),
        };
        let mut results = YtResults::default();
        let now = Instant::now();
        results.insert(now, "nothing", 5, &[]);
        assert!(results.get(now, "nothing", 5).is_none());

        results.insert(now, "found", 5, std::slice::from_ref(&video));
        assert_eq!(results.get(now, "found", 5).unwrap()[0].id, video.id);
        assert!(results.get(now, "found", 20).is_none());
        assert!(results.get(now + YT_RESULTS_TTL, "found", 5).is_none());

        let later = now + Duration::from_secs(1);
        for i in 0..YT_RESULTS_MAX {
            results.insert(later, &i.to_string(), 5, std::slice::from_ref(&video));
        }
        assert_eq!(results.0.len(), YT_RESULTS_MAX);
        assert!(results.get(later, "found", 5).is_none());
    }

    #[test]
    fn gives_up_only_after_failures_in_a_row() {
        let mut failures = MatchFailures::default();
        assert!(failures.message().is_none());
        for _ in 1..YT_MAX_FAILURES {
            failures.take::<()>(Err(refused()));
        }
        assert_eq!(failures.take(Ok(Some(1))), Some(1));
        failures.take::<()>(Err(refused()));
        assert!(!failures.give_up());
        for _ in 1..YT_MAX_FAILURES {
            failures.take::<()>(Err(refused()));
        }
        assert!(failures.give_up());
        let message = failures.message().unwrap();
        assert!(message.contains("HTTP 403"));
        assert!(message.contains("try again in 5 minutes"));
        assert!(message.contains("run “Health check”"));
    }
}
