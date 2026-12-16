//! Audio downloads for client-side `<audio>` playback.
//!
//! `GET /audio/{yt_id}?key=…` downloads the track's audio stream with yt-dlp on first request,
//! caches it on disk and serves it with Range support (seeking). `HEAD` does the same without
//! the body. Each WebSocket session can also send `set-audio-queue` to keep its current and
//! next two tracks downloaded. Eviction skips tracks wanted by any session.
//!
//! The route requires a random key generated per process and handed out only to authenticated
//! WebSocket clients (`MsgServer::BackendInfo`), since `<audio>` can't send the WebSocket token
//! as a header. This also stops other websites from making the backend download things.
//!
//! The cache is size-limited; least recently played files are evicted first (a file's mtime is
//! bumped whenever it is served).
//!
//! Download progress is broadcast to every WebSocket session (`subscribe`), since the request
//! that triggered a download has no way to report it, as are evictions, so clients can show which
//! tracks are downloaded.
//!
//! Waveforms and beats of cached tracks (`waveform.rs`, `beats.rs`) are computed on first request
//! and cached in [`WAVEFORM_DIR`], deleted along with their audio.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Context;
use axum::{
    body::Body,
    extract::{Path as UrlPath, Query, Request},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use futures::{
    future::{BoxFuture, Shared},
    FutureExt,
};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{broadcast, Mutex as AsyncMutex, Notify, Semaphore},
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_http::services::ServeFile;

#[cfg(windows)]
use crate::job_object::{JobObject, CREATION_FLAGS};
use crate::{message::AudioDownloadStatus, settings::Settings, waveform};

/// Extensions yt-dlp may produce for the requested formats, with their Content-Type.
const AUDIO_TYPES: &[(&str, &str)] = &[
    ("m4a", "audio/mp4"),
    ("mp4", "audio/mp4"),
    ("webm", "audio/webm"),
    ("opus", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("mp3", "audio/mpeg"),
];

/// Prefer AAC in MP4: it plays in every browser, including Safari. Neither needs ffmpeg.
const FORMAT: &str = "bestaudio[ext=m4a]/bestaudio";
const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const IPV4_TTL: Duration = Duration::from_secs(3600);
/// Bound the whole IPv4 startup, since yt-dlp can time out once per address.
const IPV4_START_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_secs(45)
};
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// A failed download is not retried for this long, so prefetch + play don't run it twice.
const FAILURE_TTL: Duration = Duration::from_secs(300);
/// The same for a failure that may well go away (see [`is_transient`]), once it was retried.
const TRANSIENT_FAILURE_TTL: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(30)
};
/// Waits before retrying a download that failed transiently, one per retry.
const RETRY_DELAYS: [Duration; 2] = if cfg!(test) {
    [Duration::from_millis(200), Duration::from_millis(200)]
} else {
    [Duration::from_secs(2), Duration::from_secs(5)]
};
/// Serving a file bumps its mtime (its recency for eviction) at most this often.
const TOUCH_INTERVAL: Duration = Duration::from_secs(3600);
/// Download progress is reported at most this often per download.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Prefix of the progress lines yt-dlp prints for us (`--progress-template`).
const PROGRESS_PREFIX: &str = "stereo-progress ";
/// Locked (shared) by every process using the cache dir, which several backends may share (e.g.
/// an installed service and a development backend).
const LOCK_FILE: &str = ".lock";
/// Subdirectory of the cache dir holding the waveform of a cached track as `{id}.peaks` and its
/// beats as `{id}.beats` (each a little-endian `u32` of milliseconds and a `u8` strength).
const WAVEFORM_DIR: &str = "waveforms";
/// Bytes per beat in a `.beats` file.
const BEAT_LEN: usize = 5;
/// Waveforms computed at once; decoding a track keeps a core busy for a fraction of a second.
const MAX_CONCURRENT_WAVEFORMS: usize = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadUpdate {
    pub yt_id: String,
    pub status: AudioDownloadStatus,
    /// Fraction downloaded, while downloading and if the size is known.
    pub progress: Option<f64>,
    /// Why the download failed, for `Failed`.
    pub error: Option<Arc<str>>,
}

/// A change to the cache, broadcast to every session.
#[derive(Debug, Clone, PartialEq)]
pub enum CacheEvent {
    Download(DownloadUpdate),
    /// These tracks are no longer cached.
    Evicted(Vec<String>),
    /// The cache's size changed, after a download and any evictions it caused.
    Usage(Usage),
}

/// How much of its limit the cache's audio files take up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub used_bytes: u64,
    pub limit_bytes: u64,
}

/// The cache's state when a session subscribed.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// Ids of the cached tracks.
    pub cached: Vec<String>,
    /// The latest update of every download that hasn't finished.
    pub downloads: Vec<DownloadUpdate>,
    /// `None` if the cache couldn't be measured.
    pub usage: Option<Usage>,
}

type Download = Shared<BoxFuture<'static, Option<Result<PathBuf, Failure>>>>;

#[derive(Clone, Debug)]
struct Failure {
    expires: Instant,
    transient: bool,
    error: Arc<str>,
}

struct WantedTrack {
    positions: [usize; 3],
    checking: bool,
    recovered: Arc<Notify>,
    watcher: tokio::task::JoinHandle<()>,
}

impl WantedTrack {
    fn priority(&self) -> Priority {
        Priority::Wanted(self.positions.iter().position(|&n| n > 0).unwrap())
    }
}

/// Owned by a WebSocket session. Overlapping queues share one watcher per video.
pub struct AudioQueue {
    cache: Arc<AudioCache>,
    ids: Vec<String>,
}

pub fn queue() -> Option<AudioQueue> {
    Some(AudioQueue {
        cache: CACHE.get()?.clone(),
        ids: Vec::new(),
    })
}

impl AudioQueue {
    pub fn replace(&mut self, ids: Vec<String>) -> anyhow::Result<()> {
        anyhow::ensure!(ids.len() <= 3, "Audio queue too long");
        let mut unique = Vec::new();
        for id in ids {
            if !is_valid_id(&id) {
                tracing::debug!("Ignoring invalid YouTube id in audio queue");
            } else if !unique.contains(&id) {
                unique.push(id);
            }
        }
        self.update(unique);
        Ok(())
    }

    fn update(&mut self, ids: Vec<String>) {
        let mut scheduler = self.cache.scheduler.lock().unwrap();
        let wanted = &mut scheduler.wanted;
        for (position, id) in self.ids.iter().enumerate() {
            let track = wanted.get_mut(id).unwrap();
            track.positions[position] -= 1;
            if !ids.contains(id) && track.positions == [0; 3] {
                wanted.remove(id).unwrap().watcher.abort();
            }
        }
        for (position, id) in ids.iter().enumerate() {
            let track = wanted.entry(id.clone()).or_insert_with(|| {
                let recovered = Arc::new(Notify::new());
                let watcher = tokio::spawn(
                    self.cache
                        .clone()
                        .keep_downloaded(id.clone(), recovered.clone()),
                );
                WantedTrack {
                    positions: [0; 3],
                    checking: true,
                    watcher,
                    recovered,
                }
            });
            track.positions[position] += 1;
        }
        self.ids = ids;
        scheduler.schedule();
    }
}

impl Drop for AudioQueue {
    fn drop(&mut self) {
        self.update(Vec::new());
    }
}

#[derive(PartialEq)]
enum Phase {
    Waiting,
    Running,
    Backoff,
    // yt-dlp finished. Don't interrupt publishing the file or evicting.
    Finishing,
}

struct Job {
    result: Download,
    phase: Phase,
    order: u64,
    queue_only: bool,
    start: Arc<Notify>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Scheduler {
    wanted: HashMap<String, WantedTrack>,
    requests: HashMap<String, usize>,
    jobs: HashMap<String, Job>,
    next_order: u64,
    stopping: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Wanted(usize),
    Requested,
    Stale,
}

impl Scheduler {
    // No job will be registered for a cache hit or a remembered failure.
    fn checked(&mut self, id: &str) {
        if let Some(track) = self.wanted.get_mut(id).filter(|track| track.checking) {
            track.checking = false;
            self.schedule();
        }
    }

    // Reserve slots under the same lock as queue changes and request registration.
    // A cancelled job keeps its slot until the worker has cleaned up.
    fn schedule(&mut self) {
        let mut free = MAX_CONCURRENT_DOWNLOADS;
        let mut releasing = 0;
        let mut waiting = Vec::new();
        let mut interruptible = Vec::new();
        for (id, job) in &mut self.jobs {
            let priority = if let Some(track) = self.wanted.get_mut(id) {
                if !job.cancel.is_cancelled() {
                    track.checking = false;
                }
                track.priority()
            } else if self.requests.contains_key(id) {
                Priority::Requested
            } else {
                Priority::Stale
            };
            let stale_prefetch = job.queue_only && priority == Priority::Stale;
            match job.phase {
                Phase::Running | Phase::Finishing => {
                    free -= 1;
                    if job.cancel.is_cancelled() || job.phase == Phase::Finishing {
                        releasing += 1;
                    } else if stale_prefetch {
                        interruptible.push(&job.cancel);
                    }
                }
                Phase::Waiting | Phase::Backoff if stale_prefetch => job.cancel.cancel(),
                Phase::Waiting if !job.cancel.is_cancelled() => waiting.push((priority, job)),
                _ => {}
            }
        }
        // The watchers check disk concurrently. A later track can finish its check
        // first, but mustn't take the last slot ahead of an unresolved current track.
        let checking = self
            .wanted
            .values()
            .filter(|track| track.checking)
            .map(WantedTrack::priority)
            .min();
        waiting.sort_unstable_by_key(|(priority, job)| (*priority, job.order));
        for (priority, job) in waiting {
            if checking.is_some_and(|pending| pending < priority) {
                break;
            }
            if free > 0 {
                free -= 1;
                job.phase = Phase::Running;
                job.start.notify_one();
            } else if !matches!(priority, Priority::Wanted(_)) {
                break;
            } else if releasing > 0 {
                // Don't interrupt another transfer for the same waiter.
                releasing -= 1;
            } else if let Some(cancel) = interruptible.pop() {
                cancel.cancel();
            }
        }
    }
}

// Held for the lifetime of an HTTP request or a detached DownloadAudio task.
struct Demand {
    cache: Arc<AudioCache>,
    id: String,
}

impl Drop for Demand {
    fn drop(&mut self) {
        let mut scheduler = self.cache.scheduler.lock().unwrap();
        let count = scheduler.requests.get_mut(&self.id).unwrap();
        *count -= 1;
        if *count == 0 {
            scheduler.requests.remove(&self.id);
            scheduler.schedule();
        }
    }
}

pub struct AudioCache {
    scheduler: Mutex<Scheduler>,
    prefer_ipv4_until: Mutex<Option<Instant>>,
    dir: PathBuf,
    limit_bytes: u64,
    yt_dlp: String,
    key: String,
    waveforms: Semaphore,
    /// Held while evicting, so that downloads finishing together don't evict the same files and
    /// report the cache's size in order.
    scan: AsyncMutex<()>,
    /// Recent failures, with when they expire.
    failures: Mutex<HashMap<String, Failure>>,
    /// The latest update of every download that hasn't finished, for sessions that connect later.
    active: Mutex<HashMap<String, DownloadUpdate>>,
    updates: broadcast::Sender<CacheEvent>,
    /// Holds a shared lock on [`LOCK_FILE`] for as long as the cache is in use.
    _lock: Option<std::fs::File>,
}

static CACHE: OnceLock<Arc<AudioCache>> = OnceLock::new();

/// Enables audio downloads, which all playback relies on, unless yt-dlp can't be run.
pub async fn init(settings: &Settings) {
    let version = match yt_dlp_version(&settings.yt_dlp).await {
        Ok(version) => version,
        Err(e) => {
            tracing::warn!("Playback is unavailable: {e:#}. Install yt-dlp or pass --yt-dlp.");
            return;
        }
    };
    let dir = settings.audio_cache_dir();
    match AudioCache::new(
        dir.clone(),
        settings.audio_cache_limit_gb.saturating_mul(1_000_000_000),
        settings.yt_dlp.clone(),
    )
    .await
    {
        Ok(cache) => {
            tracing::info!(
                "Audio downloads enabled (yt-dlp {version}), cache {}",
                dir.display()
            );
            let _ = CACHE.set(Arc::new(cache));
        }
        Err(e) => tracing::warn!("Audio downloads disabled: {e:#}"),
    }
}

/// Downloads have their own process groups. Stop them before the backend exits,
/// including when the desktop launcher closes stdin.
pub async fn shutdown() {
    if let Some(cache) = CACHE.get() {
        cache.stop_downloads().await;
    }
}

/// The key clients must pass to `/audio`, or `None` if audio downloads are disabled.
pub fn key() -> Option<String> {
    CACHE.get().map(|cache| cache.key.clone())
}

/// The cache's current state and a receiver of all further changes, or `None` if audio downloads
/// are disabled.
pub async fn subscribe() -> Option<(Snapshot, broadcast::Receiver<CacheEvent>)> {
    Some(CACHE.get()?.subscribe().await)
}

/// Starts downloading a track in the background, even if its download failed recently.
pub fn download_in_background(id: &str) -> anyhow::Result<()> {
    let cache = CACHE.get().context("Audio downloads are disabled")?;
    anyhow::ensure!(is_valid_id(id), "Invalid YouTube id");
    cache.download_in_background(id);
    Ok(())
}

/// The waveform and beats of a cached track, or `None` if it isn't cached or can't be decoded.
pub async fn waveform(id: &str) -> Option<waveform::Analysis> {
    let cache = CACHE.get()?;
    if !is_valid_id(id) {
        return None;
    }
    cache.waveform(id).await
}

/// Parses a line printed by yt-dlp for `--progress-template` into the fraction downloaded,
/// `None` if the size isn't known. Fields yt-dlp doesn't know are printed as `NA`.
fn parse_progress(line: &str) -> Option<Option<f64>> {
    let mut fields = line.strip_prefix(PROGRESS_PREFIX)?.split_whitespace();
    if fields.next()? != "downloading" {
        return None;
    }
    let mut number = || fields.next().and_then(|f| f.parse::<f64>().ok());
    let (downloaded, total, estimate) = (number(), number(), number());
    let fraction = match (downloaded, total.or(estimate)) {
        (Some(done), Some(total)) if total > 0.0 => Some((done / total).clamp(0.0, 1.0)),
        _ => None,
    };
    Some(fraction)
}

async fn yt_dlp_version(yt_dlp: &str) -> anyhow::Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(yt_dlp)
            .args(["--ignore-config", "--version"])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .with_context(|| format!("`{yt_dlp} --version` timed out"))?
    .with_context(|| format!("can't run `{yt_dlp}`"))?;
    anyhow::ensure!(output.status.success(), "`{yt_dlp} --version` failed");
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Debug)]
struct YouTubeRefused;

impl std::fmt::Display for YouTubeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("YouTube refused the download (403). Try again later, or update yt-dlp.")
    }
}

impl std::error::Error for YouTubeRefused {}

fn download_error(stderr: &str) -> anyhow::Error {
    let mut lines = stderr.lines().map(str::trim).filter(|l| !l.is_empty());
    let message = lines
        .clone()
        .rfind(|l| l.starts_with("ERROR:"))
        .or_else(|| lines.next_back())
        .unwrap_or("no error output");
    // With --quiet player API failures can still appear only as warnings.
    let no_player = message.contains("Failed to extract any player response");
    if message.contains("unable to download video data: HTTP Error 403")
        || ((message.contains("Requested format is not available") || no_player)
            && stderr.contains("Unable to download API page: HTTP Error 403"))
    {
        return YouTubeRefused.into();
    }
    if no_player {
        if let Some(reason) = stderr.lines().rev().find_map(|line| {
            let (_, reason) = line.split_once("Unable to download API page: ")?;
            is_connection_message(reason).then_some(reason)
        }) {
            return anyhow::anyhow!("yt-dlp failed: {reason}");
        }
    }
    anyhow::anyhow!("yt-dlp failed: {message}")
}

fn connection_failed(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.starts_with("yt-dlp failed:") && is_connection_message(&message)
}

fn is_connection_message(message: &str) -> bool {
    [
        "Failed to resolve",
        "Temporary failure in name resolution",
        "Name or service not known",
        "nodename nor servname provided",
        "No address associated with hostname",
        "Failed to establish a new connection",
        "Network is unreachable",
        "No route to host",
        "Cannot assign requested address",
        "Can't assign requested address",
        "Connection refused",
        "Connection timed out",
        "(connect timeout=",
        "No remote IPv4 addresses available",
        "IPv4 download timed out",
        "Unable to connect",
        "Failed to connect",
    ]
    .iter()
    .any(|t| message.contains(t))
}

/// Retry short-lived failures within the original deadline.
fn is_transient(error: &anyhow::Error) -> bool {
    if error.is::<YouTubeRefused>() || connection_failed(error) {
        return true;
    }
    const TRANSIENT: &[&str] = &[
        "HTTP Error 403",
        "HTTP Error 5",
        "Connection reset",
        "Read timed out",
        "IncompleteRead",
        // A truncated transfer, e.g. "6 bytes read, 4090 more expected".
        "more expected",
        "Remote end closed connection",
    ];
    let message = format!("{error:#}");
    message.starts_with("yt-dlp failed:") && TRANSIENT.iter().any(|t| message.contains(t))
}

/// YouTube video ids are 11 characters of URL-safe base64. Checking this keeps ids out of
/// paths and yt-dlp's option parsing (an id may start with `-`).
pub fn is_valid_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn content_type(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    AUDIO_TYPES
        .iter()
        .find(|(e, _)| *e == ext)
        .map_or("application/octet-stream", |(_, t)| *t)
}

fn keys_match(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl AudioCache {
    pub async fn new(dir: PathBuf, limit_bytes: u64, yt_dlp: String) -> anyhow::Result<Self> {
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("can't create {}", dir.display()))?;
        let lock = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || lock_and_clean(&dir)).await??
        };
        Ok(Self {
            dir,
            limit_bytes,
            yt_dlp,
            key: uuid::Uuid::new_v4().simple().to_string(),
            waveforms: Semaphore::new(MAX_CONCURRENT_WAVEFORMS),
            scheduler: Mutex::default(),
            prefer_ipv4_until: Mutex::default(),
            scan: AsyncMutex::new(()),
            failures: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            updates: broadcast::channel(1024).0,
            _lock: lock,
        })
    }

    pub async fn subscribe(&self) -> (Snapshot, broadcast::Receiver<CacheEvent>) {
        // Subscribe first so no change falls between the snapshot and the receiver.
        let receiver = self.updates.subscribe();
        let downloads = self.active.lock().unwrap().values().cloned().collect();
        // Without the scan lock, which an eviction holds through its deletes: a connecting
        // session shouldn't wait for it. A file it deletes meanwhile is skipped or counted, and
        // the eviction's own report follows.
        let files = self.files().await.inspect_err(|e| {
            tracing::warn!("Can't list the audio cache: {e:#}");
        });
        let (cached, usage) = match files {
            Ok((files, used_bytes)) => (
                files
                    .iter()
                    .filter_map(|(_, _, path)| cached_id(path))
                    .map(str::to_string)
                    .collect(),
                Some(Usage {
                    used_bytes,
                    limit_bytes: self.limit_bytes,
                }),
            ),
            // Not reported as empty, which it may well not be.
            Err(_) => (Vec::new(), None),
        };
        (
            Snapshot {
                cached,
                downloads,
                usage,
            },
            receiver,
        )
    }

    fn report(
        &self,
        id: &str,
        status: AudioDownloadStatus,
        progress: Option<f64>,
        error: Option<Arc<str>>,
    ) {
        let update = DownloadUpdate {
            yt_id: id.to_string(),
            status,
            progress,
            error,
        };
        {
            let mut active = self.active.lock().unwrap();
            match status {
                AudioDownloadStatus::Done | AudioDownloadStatus::Failed => active.remove(id),
                _ => active.insert(id.to_string(), update.clone()),
            };
        }
        // No receivers just means no session is connected.
        let _ = self.updates.send(CacheEvent::Download(update));
    }

    async fn cached(&self, id: &str) -> Option<PathBuf> {
        for (ext, _) in AUDIO_TYPES {
            let path = self.dir.join(format!("{id}.{ext}"));
            if tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
                return Some(path);
            }
        }
        None
    }

    /// Another process can remove a file even while this cache protects it.
    async fn keep_downloaded(self: Arc<Self>, id: String, recovered: Arc<Notify>) {
        let check_interval = if cfg!(test) {
            Duration::from_millis(50)
        } else {
            Duration::from_secs(5)
        };
        'watch: loop {
            if let Err(failure) = self.get_or_download(&id, true).await {
                if failure.transient {
                    tokio::time::sleep_until(failure.expires.into()).await;
                    continue;
                }
                // A later manual or on-demand download can succeed and lose
                // its file between polls. Also check for another process's file.
                while self.cached(&id).await.is_none() {
                    tokio::select! {
                        _ = recovered.notified() => continue 'watch,
                        _ = tokio::time::sleep(check_interval) => {}
                    }
                }
            }
            tokio::time::sleep(check_interval).await;
        }
    }

    async fn stop_downloads(&self) {
        let downloads = {
            let mut scheduler = self.scheduler.lock().unwrap();
            scheduler.stopping = true;
            scheduler
                .jobs
                .values()
                .map(|job| {
                    job.cancel.cancel();
                    job.result.clone()
                })
                .collect::<Vec<_>>()
        };
        if tokio::time::timeout(Duration::from_secs(3), futures::future::join_all(downloads))
            .await
            .is_err()
        {
            tracing::warn!("Timed out stopping audio downloads");
        }
    }

    fn download_in_background(self: &Arc<Self>, id: &str) {
        let demand = self.demand(id);
        self.failures.lock().unwrap().remove(id);
        tokio::spawn(async move {
            let Demand { cache, id } = &demand;
            // Also report a cache hit if another process downloaded it.
            if cache.get_or_download(id, false).await.is_ok() {
                cache.report(id, AudioDownloadStatus::Done, None, None);
            }
        });
    }

    /// Concurrent requests share one download. Keep it protected while we wait.
    pub async fn get(self: &Arc<Self>, id: &str) -> Result<PathBuf, Arc<str>> {
        let _demand = self.demand(id);
        self.get_or_download(id, false)
            .await
            .map_err(|failure| failure.error)
    }

    fn demand(self: &Arc<Self>, id: &str) -> Demand {
        let mut scheduler = self.scheduler.lock().unwrap();
        *scheduler.requests.entry(id.into()).or_default() += 1;
        Demand {
            cache: self.clone(),
            id: id.into(),
        }
    }

    async fn get_or_download(
        self: &Arc<Self>,
        id: &str,
        prefetch: bool,
    ) -> Result<PathBuf, Failure> {
        loop {
            let existing = self
                .scheduler
                .lock()
                .unwrap()
                .jobs
                .get(id)
                .map(|job| job.result.clone());
            // Another backend may have published the file while our job was queued.
            if let Some(path) = self.cached(id).await {
                self.scheduler.lock().unwrap().checked(id);
                return Ok(path);
            }
            let download = match existing {
                Some(download) => download,
                None => self.enqueue(id, prefetch)?,
            };
            // A new requester may join a job already committed to cancellation.
            // Wait for cleanup and the progress reset before starting its replacement.
            if let Some(result) = download.await {
                return result;
            }
        }
    }

    fn enqueue(self: &Arc<Self>, id: &str, prefetch: bool) -> Result<Download, Failure> {
        let mut scheduler = self.scheduler.lock().unwrap();
        let mut failures = self.failures.lock().unwrap();
        let now = Instant::now();
        failures.retain(|_, failure| failure.expires > now);
        if scheduler.stopping {
            return Err(Failure {
                error: "Server shutting down".into(),
                transient: false,
                expires: now,
            });
        }
        if let Some(failure) = failures.get(id) {
            scheduler.checked(id);
            return Err(failure.clone());
        }
        if let Some(job) = scheduler.jobs.get(id) {
            return Ok(job.result.clone());
        }
        let start = Arc::new(Notify::new());
        let cancel = CancellationToken::new();
        self.report(id, AudioDownloadStatus::Queued, None, None);
        let task = tokio::spawn(
            self.clone()
                .run_job(id.into(), start.clone(), cancel.clone()),
        );
        let result = async move {
            task.await.unwrap_or_else(|e| {
                Some(Err(Failure {
                    error: Arc::from(format!("download task failed: {e}")),
                    transient: false,
                    expires: Instant::now(),
                }))
            })
        }
        .boxed()
        .shared();
        let order = scheduler.next_order;
        scheduler.next_order += 1;
        scheduler.jobs.insert(
            id.into(),
            Job {
                result: result.clone(),
                phase: Phase::Waiting,
                order,
                queue_only: prefetch,
                start,
                cancel,
            },
        );
        scheduler.schedule();
        Ok(result)
    }

    async fn run_job(
        self: Arc<Self>,
        id: String,
        start: Arc<Notify>,
        cancel: CancellationToken,
    ) -> Option<Result<PathBuf, Failure>> {
        let result = self.download(&id, &start, &cancel).await;
        let mut scheduler = self.scheduler.lock().unwrap();
        scheduler.jobs.remove(&id);
        scheduler.schedule();
        if cancel.is_cancelled() {
            self.active.lock().unwrap().remove(&id);
            let _ = self.updates.send(CacheEvent::Evicted(vec![id]));
            return None;
        }
        let result = result.map_err(|error| {
            let transient = is_transient(&error);
            let ttl = if transient {
                TRANSIENT_FAILURE_TTL
            } else {
                FAILURE_TTL
            };
            Failure {
                expires: Instant::now() + ttl,
                transient,
                error: Arc::from(format!("{error:#}")),
            }
        });
        match &result {
            Ok(_) => self.report(&id, AudioDownloadStatus::Done, None, None),
            Err(failure) => {
                tracing::warn!("Audio download of {id} failed: {}", failure.error);
                self.failures
                    .lock()
                    .unwrap()
                    .insert(id.clone(), failure.clone());
                self.report(
                    &id,
                    AudioDownloadStatus::Failed,
                    None,
                    Some(failure.error.clone()),
                );
            }
        }
        // A success or a retryable error supersedes a permanent failure.
        if result.as_ref().err().is_none_or(|f| f.transient) {
            if let Some(track) = scheduler.wanted.get(&id) {
                track.recovered.notify_one();
            }
        }
        Some(result)
    }

    /// Downloads a track, retrying failures that may well go away. The attempts and the waits
    /// between them share one [`DOWNLOAD_TIMEOUT`], and each attempt takes a download slot of its
    /// own, so a track waiting to retry doesn't hold one up for others.
    async fn download(
        &self,
        id: &str,
        start: &Notify,
        cancel: &CancellationToken,
    ) -> anyhow::Result<PathBuf> {
        let mut deadline = None;
        let mut delays = RETRY_DELAYS.into_iter();
        // A job can override the shared preference for its remaining attempts.
        enum Route {
            Automatic,
            RetryIpv4,
            Ipv4Unreachable,
        }
        let mut route = Route::Automatic;
        // The failure being retried, which stands if the retry can't start in time.
        let mut retrying = None;
        let (error, preferred) = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => anyhow::bail!("cancelled"),
                _ = start.notified() => {},
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() =>
                    break retrying.take().unwrap(),
            }
            // A download that finished just before this one was registered, or by another process.
            if let Some(path) = self.cached(id).await {
                return Ok(path);
            }
            let deadline =
                *deadline.get_or_insert_with(|| tokio::time::Instant::now() + DOWNLOAD_TIMEOUT);
            let ipv4 = match route {
                Route::Automatic => self
                    .prefer_ipv4_until
                    .lock()
                    .unwrap()
                    .is_some_and(|until| Instant::now() < until),
                Route::RetryIpv4 => true,
                Route::Ipv4Unreachable => false,
            };
            let preferred = ipv4 && matches!(route, Route::Automatic);
            let result = self
                .download_once(id, ipv4, tokio::time::sleep_until(deadline), cancel)
                .await;
            match result {
                Ok(path) if matches!(route, Route::RetryIpv4) => {
                    *self.prefer_ipv4_until.lock().unwrap() = Some(Instant::now() + IPV4_TTL);
                    return Ok(path);
                }
                Err(mut e) if is_transient(&e) => {
                    let switch =
                        !ipv4 && matches!(route, Route::Automatic) && e.is::<YouTubeRefused>();
                    if switch {
                        route = Route::RetryIpv4;
                    } else if ipv4 && connection_failed(&e) {
                        *self.prefer_ipv4_until.lock().unwrap() = None;
                        // If the fallback couldn't connect, retain the original refusal
                        // in case there's no time or attempt left for normal mode.
                        if matches!(route, Route::RetryIpv4) {
                            e = YouTubeRefused.into();
                        }
                        route = Route::Ipv4Unreachable;
                    }
                    let Some(delay) = delays
                        .next()
                        .map(|delay| if switch { Duration::ZERO } else { delay })
                        .filter(|d| tokio::time::Instant::now() + *d < deadline)
                    else {
                        break (e, preferred);
                    };
                    tracing::info!("Audio download of {id} failed, retrying: {e:#}");
                    self.report(id, AudioDownloadStatus::Queued, None, None);
                    if !delay.is_zero() {
                        {
                            let mut scheduler = self.scheduler.lock().unwrap();
                            scheduler.jobs.get_mut(id).unwrap().phase = Phase::Backoff;
                            scheduler.schedule();
                        }
                        tokio::select! {
                            _ = cancel.cancelled() => return Err(e),
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    let mut scheduler = self.scheduler.lock().unwrap();
                    let order = scheduler.next_order;
                    scheduler.next_order += 1;
                    let job = scheduler.jobs.get_mut(id).unwrap();
                    job.order = order;
                    job.phase = Phase::Waiting;
                    scheduler.schedule();
                    retrying = Some((e, preferred));
                }
                result => return result,
            }
        };
        // Exhausting the budget on a previously working IPv4 address should
        // let the next download try normal address selection again.
        if preferred && error.is::<YouTubeRefused>() {
            *self.prefer_ipv4_until.lock().unwrap() = None;
        }
        Err(error)
    }

    /// Runs yt-dlp once, until `deadline` at the latest.
    async fn download_once(
        &self,
        id: &str,
        ipv4: bool,
        deadline: impl std::future::Future<Output = ()>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<PathBuf> {
        // Before the transfer starts, yt-dlp spends a few seconds extracting the stream URL.
        self.report(id, AudioDownloadStatus::Preparing, None, None);
        let started = Instant::now();
        let tmp = tempfile::Builder::new()
            .prefix(".dl-")
            .tempdir_in(&self.dir)
            .context("can't create download directory")?;
        anyhow::ensure!(!cancel.is_cancelled(), "cancelled");
        let mut command = tokio::process::Command::new(&self.yt_dlp);
        #[cfg(unix)]
        command.process_group(0);
        // The standalone yt-dlp extracts itself (30 MB) into the temporary directory and leaves
        // that behind when killed. Here it's deleted along with the download.
        #[cfg(windows)]
        command
            .creation_flags(CREATION_FLAGS)
            .env("TMP", tmp.path())
            .env("TEMP", tmp.path());
        if ipv4 {
            command.arg("--force-ipv4");
        }
        let mut child = command
            .arg("--ignore-config")
            .args(["--no-playlist", "--no-mtime", "--quiet"])
            // `--progress` overrides `--quiet` for progress, which then goes to stdout.
            .args(["--progress", "--newline", "--progress-template"])
            .arg(format!(
                "download:{PROGRESS_PREFIX}%(progress.status)s %(progress.downloaded_bytes)s \
                 %(progress.total_bytes)s %(progress.total_bytes_estimate)s"
            ))
            .args(["--format", FORMAT])
            .arg("--output")
            .arg(tmp.path().join("audio.%(ext)s"))
            .arg("--")
            .arg(format!("https://www.youtube.com/watch?v={id}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("can't run yt-dlp")?;
        // Keep the group id or job even if the wrapper exits before its pipes close.
        #[cfg(unix)]
        let group = child.id().context("no yt-dlp process id")?;
        #[cfg(windows)]
        let group = JobObject::start(&child).context("can't run yt-dlp in a job")?;
        let result: anyhow::Result<PathBuf> = async {
            let stdout = child.stdout.take().context("no yt-dlp stdout")?;
            let mut stderr_pipe = child.stderr.take().context("no yt-dlp stderr")?;

        let first_progress = Notify::new();
        let progress = async {
            let mut lines = BufReader::new(stdout).lines();
            let mut last_report: Option<Instant> = None;
            while let Ok(Some(line)) = lines.next_line().await {
                let Some(fraction) = parse_progress(&line) else {
                    continue;
                };
                if last_report.is_none() {
                    first_progress.notify_one();
                }
                if last_report.is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL) {
                    last_report = Some(Instant::now());
                    self.report(id, AudioDownloadStatus::Downloading, fraction, None);
                }
            }
        };
        let mut stderr = Vec::new();
        let timeout = async {
            tokio::pin!(deadline);
            if ipv4 {
                tokio::select! {
                    _ = &mut deadline => return,
                    _ = tokio::time::sleep(IPV4_START_TIMEOUT) => return,
                    _ = first_progress.notified() => {}
                }
            }
            deadline.await;
        };
        let (_, _, status) = tokio::select! {
            result = async { tokio::join!(progress, stderr_pipe.read_to_end(&mut stderr), child.wait()) } => result,
            _ = cancel.cancelled() => {
                #[cfg(unix)]
                stop_transfer(&mut child, &group).await;
                anyhow::bail!("cancelled");
            }
            _ = timeout => {
                #[cfg(unix)]
                stop_transfer(&mut child, &group).await;
                tracing::warn!("yt-dlp timed out for {id} (force IPv4: {ipv4}): {}", String::from_utf8_lossy(&stderr));
                if ipv4 {
                    anyhow::bail!("yt-dlp failed: IPv4 download timed out");
                }
                anyhow::bail!("yt-dlp timed out");
            }
        };
        let status = status.context("can't run yt-dlp")?;

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr);
            tracing::warn!("yt-dlp failed for {id} (force IPv4: {ipv4}): {stderr}");
            return Err(download_error(&stderr));
        }

            {
                let mut scheduler = self.scheduler.lock().unwrap();
                anyhow::ensure!(!cancel.is_cancelled(), "cancelled");
                scheduler.jobs.get_mut(id).unwrap().phase = Phase::Finishing;
            }
            let mut file = None;
            let mut entries = tokio::fs::read_dir(tmp.path()).await?;
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if AUDIO_TYPES.iter().any(|(e, _)| *e == ext) {
                    file = Some((path.clone(), ext.to_string()));
                }
            }
            let (file, ext) = file.context("yt-dlp produced no audio file")?;
            let dest = self.dir.join(format!("{id}.{ext}"));
            tokio::fs::rename(&file, &dest).await?;
            Ok(dest)
        }
        .await;
        // However it ended, a helper may still run and keep files in the directory open.
        #[cfg(windows)]
        {
            stop_transfer(&mut child, &group).await;
            remove_download_dir(tmp.path()).await;
        }
        let dest = result?;
        tracing::info!("Downloaded audio of {id} in {:.1?}", started.elapsed());

        if let Err(e) = self.evict(&dest).await {
            tracing::warn!("Audio cache eviction failed: {e:#}");
        }
        Ok(dest)
    }

    fn waveform_path(&self, id: &str) -> PathBuf {
        self.dir.join(WAVEFORM_DIR).join(format!("{id}.peaks"))
    }

    fn beats_path(&self, id: &str) -> PathBuf {
        self.dir.join(WAVEFORM_DIR).join(format!("{id}.beats"))
    }

    /// The cached analysis of `id`. A waveform without beats is from an older version, whose
    /// waveforms are also less accurate: it's computed again.
    async fn cached_analysis(&self, id: &str) -> Option<waveform::Analysis> {
        let peaks = tokio::fs::read(self.waveform_path(id)).await.ok()?;
        let beats = tokio::fs::read(self.beats_path(id)).await.ok()?;
        if peaks.len() != waveform::BUCKETS || beats.len() % BEAT_LEN != 0 {
            return None;
        }
        let beats = beats
            .as_chunks::<BEAT_LEN>()
            .0
            .iter()
            .map(|&[a, b, c, d, strength]| (u32::from_le_bytes([a, b, c, d]), strength))
            .collect();
        Some(waveform::Analysis { peaks, beats })
    }

    async fn waveform(&self, id: &str) -> Option<waveform::Analysis> {
        if let Some(analysis) = self.cached_analysis(id).await {
            return Some(analysis);
        }
        let path = self.waveform_path(id);
        let beats_path = self.beats_path(id);
        let audio = self.cached(id).await?;
        let _permit = self.waveforms.acquire().await.ok()?;
        let dir = self.dir.join(WAVEFORM_DIR);
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<waveform::Analysis> {
            let started = Instant::now();
            let analysis = waveform::compute(&audio)?;
            tracing::debug!(
                "Computed the waveform and {} beats of {} in {:.1?}",
                analysis.beats.len(),
                audio.display(),
                started.elapsed()
            );
            // Written whole and renamed, so a concurrent request never reads half a file.
            std::fs::create_dir_all(&dir)?;
            let beats: Vec<u8> = analysis
                .beats
                .iter()
                .flat_map(|&(ms, strength)| {
                    let [a, b, c, d] = ms.to_le_bytes();
                    [a, b, c, d, strength]
                })
                .collect();
            for (bytes, path) in [(&beats, &beats_path), (&analysis.peaks, &path)] {
                let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
                std::io::Write::write_all(&mut tmp, bytes)?;
                tmp.persist(path)?;
            }
            Ok(analysis)
        })
        .await;
        match result {
            Ok(Ok(analysis)) => Some(analysis),
            Ok(Err(e)) => {
                tracing::debug!("No waveform for {id}: {e:#}");
                None
            }
            Err(e) => {
                tracing::warn!("Waveform task for {id} failed: {e}");
                None
            }
        }
    }

    /// The cache's files with when they were last played and their sizes, and their total size.
    /// Waveforms and unfinished downloads don't count.
    async fn files(&self) -> anyhow::Result<(Vec<(SystemTime, u64, PathBuf)>, u64)> {
        let mut files = Vec::new();
        let mut total = 0u64;
        let mut entries = tokio::fs::read_dir(&self.dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let meta = match entry.metadata().await {
                Ok(meta) => meta,
                // Evicted meanwhile, by another process sharing the cache.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                // One odd entry shouldn't hide every other file.
                Err(e) => {
                    tracing::warn!("Can't read {}: {e}", entry.path().display());
                    continue;
                }
            };
            if !meta.is_file() {
                continue;
            }
            total += meta.len();
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((modified, meta.len(), entry.path()));
        }
        Ok((files, total))
    }

    /// Deletes the least recently played files until the cache fits its limit, keeping `keep`,
    /// and reports its size.
    async fn evict(&self, keep: &Path) -> anyhow::Result<()> {
        let _scan = self.scan.lock().await;
        let (mut files, mut total) = self.files().await?;
        files.sort();
        let mut evicted = Vec::new();
        let mut result = Ok(());
        for (_, len, path) in files {
            if total <= self.limit_bytes {
                break;
            }
            if path == keep
                || cached_id(&path)
                    .is_some_and(|id| self.scheduler.lock().unwrap().wanted.contains_key(id))
            {
                continue;
            }
            // A file that is being served stays readable until it is closed.
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                // Another process sharing the cache evicted it first.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            }
            total -= len;
            tracing::debug!("Evicted {} from the audio cache", path.display());
            if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                let _ = tokio::fs::remove_file(self.waveform_path(id)).await;
                let _ = tokio::fs::remove_file(self.beats_path(id)).await;
                evicted.push(id.to_string());
            }
        }
        if !evicted.is_empty() {
            let _ = self.updates.send(CacheEvent::Evicted(evicted));
        }
        // Not after a failure, which leaves the size unknown.
        if result.is_ok() {
            let _ = self.updates.send(CacheEvent::Usage(Usage {
                used_bytes: total,
                limit_bytes: self.limit_bytes,
            }));
        }
        result
    }
}

/// A standalone yt-dlp can be a bootloader waiting for the actual downloader.
/// Allow it to clean up its extracted files, then stop any remaining helpers.
#[cfg(unix)]
async fn stop_transfer(child: &mut tokio::process::Child, pid: &u32) {
    let group = *pid as libc::pid_t;
    let signal = |sig| unsafe { libc::killpg(group, sig) };
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        signal(sig);
        for _ in 0..25 {
            let _ = child.try_wait();
            if signal(0) != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    // Orphaned zombies may remain visible until the system reaps them.
    let _ = child.wait().await;
}

#[cfg(windows)]
async fn stop_transfer(child: &mut tokio::process::Child, job: &JobObject) {
    let _ = job.terminate();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !job.is_empty().unwrap_or(true) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.kill().await;
}

/// Deletes the temporary directory of a download. Windows closes the files of a killed
/// process a little after it leaves the job, and can't delete them before.
#[cfg(windows)]
async fn remove_download_dir(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Err(e) = tokio::fs::remove_dir_all(dir).await {
        if e.kind() == std::io::ErrorKind::NotFound {
            return;
        }
        if Instant::now() >= deadline {
            tracing::warn!("Can't delete {}: {e}", dir.display());
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The id of the track whose audio is at `path`, if it's a cached audio file.
fn cached_id(path: &Path) -> Option<&str> {
    let ext = path.extension()?.to_str()?;
    let id = path.file_stem()?.to_str()?;
    (is_valid_id(id) && AUDIO_TYPES.iter().any(|(e, _)| *e == ext)).then_some(id)
}

/// Takes a shared lock on the cache dir, first deleting the leftovers of downloads interrupted by
/// a shutdown if no other process uses the cache: otherwise they may be its live downloads. The
/// lock is `None` if the file system doesn't support locking, and then nothing is deleted.
fn lock_and_clean(dir: &Path) -> anyhow::Result<Option<std::fs::File>> {
    let path = dir.join(LOCK_FILE);
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("can't open {}", path.display()))?;
    match lock.try_lock() {
        Ok(()) => {
            for entry in std::fs::read_dir(dir)?.flatten() {
                if entry.file_name().to_string_lossy().starts_with(".dl-") {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
            lock.unlock()?;
        }
        // Another process uses the cache; its leftovers wait until a process has it to itself.
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(e)) => {
            tracing::warn!("Can't lock {}: {e}", path.display());
            return Ok(None);
        }
    }
    // Waits only while another process that just started cleans up.
    lock.lock_shared()
        .with_context(|| format!("can't lock {}", path.display()))?;
    Ok(Some(lock))
}

/// Marks a file as recently played, for eviction.
fn touch(path: &Path) {
    let recent = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < TOUCH_INTERVAL));
    if !recent {
        if let Err(e) = std::fs::File::options()
            .append(true)
            .open(path)
            .and_then(|f| f.set_modified(SystemTime::now()))
        {
            tracing::debug!("Can't update mtime of {}: {e}", path.display());
        }
    }
}

#[derive(Deserialize)]
pub struct AudioQuery {
    key: Option<String>,
}

pub async fn handler(
    UrlPath(id): UrlPath<String>,
    Query(query): Query<AudioQuery>,
    request: Request,
) -> Response {
    match CACHE.get() {
        Some(cache) => serve(cache, &id, query.key.as_deref(), request).await,
        None => (StatusCode::NOT_FOUND, "Audio downloads are disabled").into_response(),
    }
}

async fn serve(cache: &Arc<AudioCache>, id: &str, key: Option<&str>, request: Request) -> Response {
    if !key.is_some_and(|key| keys_match(key, &cache.key)) {
        return (StatusCode::FORBIDDEN, "Invalid audio key").into_response();
    }
    if !is_valid_id(id) {
        return (StatusCode::BAD_REQUEST, "Invalid YouTube id").into_response();
    }
    let path = match cache.get(id).await {
        Ok(path) => path,
        Err(error) => return (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
    };
    touch(&path);

    let mut response = match ServeFile::new(&path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(never) => match never {},
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&path)),
    );
    // The key changes on restart, so URLs (and thus cache entries) don't outlive the process.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    #[test]
    fn validates_youtube_ids() {
        assert!(is_valid_id("dQw4w9WgXcQ"));
        assert!(is_valid_id("-abc_DEF123"));
        assert!(!is_valid_id("dQw4w9WgXc"));
        assert!(!is_valid_id("../../etc/p"));
        assert!(!is_valid_id("dQw4w9WgXcQQ"));
        assert!(!is_valid_id("dQw4w9 gXcQ"));
    }

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress("stereo-progress downloading 25 100 NA"),
            Some(Some(0.25))
        );
        assert_eq!(
            parse_progress("stereo-progress downloading 25 NA 50.0"),
            Some(Some(0.5))
        );
        assert_eq!(
            parse_progress("stereo-progress downloading 25 NA NA"),
            Some(None)
        );
        assert_eq!(parse_progress("stereo-progress finished 100 100 NA"), None);
        assert_eq!(parse_progress("[download] 25%"), None);
    }

    #[test]
    fn compares_keys() {
        assert!(keys_match("abc", "abc"));
        assert!(!keys_match("abc", "abd"));
        assert!(!keys_match("abc", "abcd"));
    }

    #[cfg(unix)]
    /// A stand-in for yt-dlp that writes `content` to the requested output and counts its runs.
    fn fake_yt_dlp(dir: &Path, script_body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("yt-dlp");
        std::fs::write(&path, format!("#!/bin/sh\n{script_body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    #[cfg(unix)]
    const WRITE_OUTPUT: &str = r#"
echo run >> "$(dirname "$0")/runs"
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--output" ]; then out="$2"; fi
  shift
done
sleep 0.2
echo "stereo-progress downloading 5 10 NA"
echo "stereo-progress finished 10 10 NA"
printf '0123456789' > "$(echo "$out" | sed 's/%(ext)s/m4a/')"
"#;

    fn request(method: Method, range: Option<&str>) -> Request {
        let mut builder = Request::builder().method(method).uri("/audio/x");
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_once_and_serves_ranges() {
        let tools = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(
            AudioCache::new(
                cache_dir.path().to_path_buf(),
                u64::MAX,
                fake_yt_dlp(tools.path(), WRITE_OUTPUT),
            )
            .await
            .unwrap(),
        );
        let key = cache.key.clone();
        let (snapshot, mut updates) = cache.subscribe().await;
        assert!(snapshot.downloads.is_empty());
        assert!(snapshot.cached.is_empty());

        let (a, b) = tokio::join!(
            serve(
                &cache,
                "dQw4w9WgXcQ",
                Some(&key),
                request(Method::HEAD, None)
            ),
            serve(
                &cache,
                "dQw4w9WgXcQ",
                Some(&key),
                request(Method::GET, None)
            ),
        );
        assert_eq!(a.status(), StatusCode::OK);
        assert_eq!(b.status(), StatusCode::OK);
        assert_eq!(b.headers()[header::CONTENT_TYPE], "audio/mp4");
        let runs = std::fs::read_to_string(tools.path().join("runs")).unwrap();
        assert_eq!(
            runs.lines().count(),
            1,
            "concurrent requests share one download"
        );

        let mut seen = Vec::new();
        let mut usage = None;
        while let Ok(event) = updates.try_recv() {
            match event {
                CacheEvent::Download(update) => {
                    assert_eq!(update.yt_id, "dQw4w9WgXcQ");
                    seen.push((update.status, update.progress));
                }
                CacheEvent::Usage(u) => usage = Some(u.used_bytes),
                CacheEvent::Evicted(_) => panic!("unexpected {event:?}"),
            }
        }
        assert_eq!(usage, Some(10), "the download's size is reported");
        assert_eq!(
            seen,
            [
                (AudioDownloadStatus::Queued, None),
                (AudioDownloadStatus::Preparing, None),
                (AudioDownloadStatus::Downloading, Some(0.5)),
                (AudioDownloadStatus::Done, None),
            ]
        );
        let (snapshot, _) = cache.subscribe().await;
        assert!(
            snapshot.downloads.is_empty(),
            "finished downloads aren't active"
        );
        assert_eq!(snapshot.cached, ["dQw4w9WgXcQ"]);
        assert_eq!(
            cache.waveform("dQw4w9WgXcQ").await,
            None,
            "the fake audio can't be decoded"
        );

        let partial = serve(
            &cache,
            "dQw4w9WgXcQ",
            Some(&key),
            request(Method::GET, Some("bytes=2-4")),
        )
        .await;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        let body = axum::body::to_bytes(partial.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"234");
        assert!(cache_dir.path().join("dQw4w9WgXcQ.m4a").is_file());
    }

    #[tokio::test]
    async fn rejects_bad_keys_and_ids() {
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(
            AudioCache::new(cache_dir.path().to_path_buf(), u64::MAX, "false".into())
                .await
                .unwrap(),
        );
        let key = cache.key.clone();
        let res = serve(&cache, "dQw4w9WgXcQ", None, request(Method::GET, None)).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = serve(
            &cache,
            "dQw4w9WgXcQ",
            Some("nope"),
            request(Method::GET, None),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = serve(
            &cache,
            "--exec=evil",
            Some(&key),
            request(Method::GET, None),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_and_remembers_failures() {
        let tools = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            r#"echo run >> "$(dirname "$0")/runs"
echo "WARNING: something" >&2
echo "ERROR: [youtube] dQw4w9WgXcQ: Video unavailable" >&2
exit 1"#,
        );
        let cache = Arc::new(
            AudioCache::new(cache_dir.path().to_path_buf(), u64::MAX, yt_dlp)
                .await
                .unwrap(),
        );
        let (_, mut updates) = cache.subscribe().await;
        for _ in 0..2 {
            let error = cache.get("dQw4w9WgXcQ").await.unwrap_err();
            assert_eq!(
                &*error,
                "yt-dlp failed: ERROR: [youtube] dQw4w9WgXcQ: Video unavailable"
            );
        }
        let runs = std::fs::read_to_string(tools.path().join("runs")).unwrap();
        assert_eq!(
            runs.lines().count(),
            1,
            "failures are not retried right away"
        );
        let mut failure = None;
        while let Ok(event) = updates.try_recv() {
            if let CacheEvent::Download(update) = event {
                if update.status == AudioDownloadStatus::Failed {
                    failure = update.error;
                }
            }
        }
        assert_eq!(
            failure.as_deref(),
            Some("yt-dlp failed: ERROR: [youtube] dQw4w9WgXcQ: Video unavailable"),
            "the failure is reported with its error"
        );
        let (snapshot, _) = cache.subscribe().await;
        assert!(
            snapshot.downloads.is_empty(),
            "failed downloads aren't active"
        );
        let leftovers = std::fs::read_dir(cache_dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name() != LOCK_FILE)
            .count();
        assert_eq!(leftovers, 0, "the download directory is cleaned up");
    }

    #[cfg(unix)]
    async fn ipv4_test_cache(dir: &Path) -> Arc<AudioCache> {
        let tool = fake_yt_dlp(
            dir,
            r#"
mode=normal
while [ "$#" -gt 0 ]; do
  case "$1" in
    --force-ipv4) mode=ipv4;;
    --output) out="$2";;
  esac
  url="$1"
  shift
done
echo "$mode" >> "${0%/*}/modes"
case "$mode:${url##*=}" in
  normal:refused*)
    echo "WARNING: [youtube] Unable to download API page: HTTP Error 403: Forbidden" >&2
    echo "WARNING: Only images are available for download" >&2
    echo "ERROR: [youtube] Requested format is not available. Use --list-formats" >&2
    exit 1;;
  ipv4:offline*)
    echo "ERROR: [youtube] Unable to download webpage: [Errno 51] Network is unreachable" >&2
    exit 1;;
  ipv4:warning*)
    echo "WARNING: [youtube] Unable to download API page: Failed to establish a new connection: [Errno 51] Network is unreachable" >&2
    echo "ERROR: [youtube] Failed to extract any player response; please report this issue" >&2
    exit 1;;
  ipv4:timeout*)
    echo "ERROR: [youtube] Unable to download API page: (<HTTPSConnection(...)>, 'Connection to www.youtube.com timed out. (connect timeout=20.0)')" >&2
    exit 1;;
  ipv4:missing*)
    echo "ERROR: No remote IPv4 addresses available for connect" >&2
    exit 1;;
  ipv4:hang*) exec sleep 15;;
  ipv4:slow*)
    echo "stereo-progress downloading 1 10 NA"
    sleep 3.2;;
esac
printf audio > "${out%/*}/audio.m4a"
"#,
        );
        Arc::new(AudioCache::new(dir.into(), u64::MAX, tool).await.unwrap())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retries_api_refusal_and_remembers_ipv4_until_expiry_or_connection_failure() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ipv4_test_cache(dir.path()).await;
        let modes = || std::fs::read_to_string(dir.path().join("modes")).unwrap();
        cache.get("refused0001").await.unwrap();
        cache.get("healthy0001").await.unwrap();
        assert_eq!(modes(), "normal\nipv4\nipv4\n");

        *cache.prefer_ipv4_until.lock().unwrap() = Some(Instant::now());
        cache.get("refused0002").await.unwrap();
        assert_eq!(modes(), "normal\nipv4\nipv4\nnormal\nipv4\n");

        cache.get("offline0001").await.unwrap();
        cache.get("healthy0002").await.unwrap();
        assert!(modes().ends_with("ipv4\nnormal\nnormal\n"));
        assert!(cache.prefer_ipv4_until.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preferred_ipv4_falls_back_on_connect_errors_and_stalled_startup() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ipv4_test_cache(dir.path()).await;
        let modes = dir.path().join("modes");
        for id in [
            "warning0001",
            "timeout0001",
            "missing0001",
            "hang0000001",
            "slow0000001",
        ] {
            std::fs::write(&modes, []).unwrap();
            *cache.prefer_ipv4_until.lock().unwrap() = Some(Instant::now() + IPV4_TTL);
            tokio::time::timeout(Duration::from_secs(10), cache.get(id))
                .await
                .unwrap()
                .unwrap();
            let started = id == "slow0000001";
            assert_eq!(
                std::fs::read_to_string(&modes).unwrap(),
                if started { "ipv4\n" } else { "ipv4\nnormal\n" },
                "{id}"
            );
            assert_eq!(
                cache.prefer_ipv4_until.lock().unwrap().is_some(),
                started,
                "{id}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_ipv4_fallback_returns_to_normal_and_preserves_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let tool = fake_yt_dlp(
            dir.path(),
            r#"
case "$*" in
  *--force-ipv4*) echo ipv4 >> "${0%/*}/modes"; exec sleep 15;;
esac
echo normal >> "${0%/*}/modes"
case "$*" in *late403*)
  if [ ! -f "${0%/*}/retried" ]; then
    touch "${0%/*}/retried"
    echo "ERROR: HTTP Error 503" >&2
    exit 1
  fi;;
esac
echo "WARNING: [youtube] Unable to download API page: HTTP Error 403: Forbidden" >&2
echo "ERROR: [youtube] Failed to extract any player response; please report this issue" >&2
exit 1
"#,
        );
        let cache = Arc::new(
            AudioCache::new(dir.path().into(), u64::MAX, tool)
                .await
                .unwrap(),
        );
        let error = tokio::time::timeout(Duration::from_secs(10), cache.get("refused0001"))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("YouTube refused the download (403)"));
        assert!(cache.failures.lock().unwrap()["refused0001"].transient);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("modes")).unwrap(),
            "normal\nipv4\nnormal\n"
        );
        // A 403 on the second attempt leaves no attempt after the IPv4 timeout.
        let error = cache.get("late4030001").await.unwrap_err();
        assert!(error.contains("YouTube refused the download (403)"));
        assert!(cache.failures.lock().unwrap()["late4030001"].transient);
        assert!(!is_transient(&download_error(
            "ERROR: [youtube] Failed to extract any player response"
        )));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn format_error_requires_an_api_refusal_to_retry() {
        let dir = tempfile::tempdir().unwrap();
        let tool = fake_yt_dlp(
            dir.path(),
            r#"
echo run >> "${0%/*}/runs"
case "$*" in *refused*)
  echo "WARNING: [youtube] Unable to download API page: HTTP Error 403: Forbidden" >&2;;
esac
echo "ERROR: [youtube] Requested format is not available" >&2
exit 1
"#,
        );
        let cache = Arc::new(
            AudioCache::new(dir.path().into(), u64::MAX, tool)
                .await
                .unwrap(),
        );
        let runs = || {
            std::fs::read_to_string(dir.path().join("runs"))
                .unwrap()
                .lines()
                .count()
        };
        let error = cache.get("missing0001").await.unwrap_err();
        assert!(error.contains("Requested format is not available"));
        assert!(!cache.failures.lock().unwrap()["missing0001"].transient);
        assert_eq!(runs(), 1);

        let error = cache.get("refused0001").await.unwrap_err();
        assert_eq!(
            &*error,
            "YouTube refused the download (403). Try again later, or update yt-dlp."
        );
        assert!(cache.failures.lock().unwrap()["refused0001"].transient);
        assert_eq!(runs(), 4);
        assert!(cache.prefer_ipv4_until.lock().unwrap().is_none());

        *cache.prefer_ipv4_until.lock().unwrap() = Some(Instant::now() + IPV4_TTL);
        cache.get("refused0002").await.unwrap_err();
        assert_eq!(runs(), 7);
        assert!(cache.prefer_ipv4_until.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retries_transient_failures() {
        let tools = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        // Refused twice, then succeeds.
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            &format!(
                r#"if [ "$(wc -l < "$(dirname "$0")/runs" 2>/dev/null || echo 0)" -lt 2 ]; then
  echo run >> "$(dirname "$0")/runs"
  echo "ERROR: unable to download video data: HTTP Error 403: Forbidden" >&2
  exit 1
fi
{WRITE_OUTPUT}"#
            ),
        );
        let cache = Arc::new(
            AudioCache::new(cache_dir.path().to_path_buf(), u64::MAX, yt_dlp)
                .await
                .unwrap(),
        );
        cache.get("dQw4w9WgXcQ").await.unwrap();
        let runs = std::fs::read_to_string(tools.path().join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 3, "two retries");

        // Refused every time: gives up after the retries, and remembers it only briefly.
        let tools = tempfile::tempdir().unwrap();
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            r#"case "$*" in *--force-ipv4*) echo ipv4;; *) echo normal;; esac >> "$(dirname "$0")/runs"
echo "ERROR: unable to download video data: HTTP Error 403: Forbidden" >&2
exit 1"#,
        );
        let cache = Arc::new(
            AudioCache::new(cache_dir.path().to_path_buf(), u64::MAX, yt_dlp)
                .await
                .unwrap(),
        );
        cache.get("xxxxxxxxxxx").await.unwrap_err();
        let runs = std::fs::read_to_string(tools.path().join("runs")).unwrap();
        assert_eq!(runs, "normal\nipv4\nipv4\n");
        let expires = cache.failures.lock().unwrap()["xxxxxxxxxxx"].expires;
        assert!(expires <= Instant::now() + TRANSIENT_FAILURE_TTL);
    }

    #[test]
    fn recognizes_transient_failures() {
        let failed = |m: &str| anyhow::anyhow!("yt-dlp failed: {m}");
        // As printed by yt-dlp 2026.10.26.
        for message in [
            "ERROR: unable to download video data: HTTP Error 403: Forbidden",
            "ERROR: 6 bytes read, 4090 more expected. Giving up after 10 retries",
            "ERROR: unable to download video data: Remote end closed connection without response",
        ] {
            assert!(is_transient(&failed(message)), "{message}");
        }
        for message in [
            "ERROR: [youtube] dQw4w9WgXcQ: Video unavailable. This video is not available",
            "ERROR: [youtube] dQw4w9WgXcQ: Sign in to confirm your age.",
        ] {
            assert!(!is_transient(&failed(message)), "{message}");
        }
        assert!(!is_transient(&anyhow::anyhow!("yt-dlp timed out")));
        assert!(!is_transient(&download_error(
            "WARNING: Unable to download API page: Network is unreachable\nERROR: Requested format is not available"
        )));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retries_wait_without_a_download_slot() {
        let tools = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            &format!(
                r#"case "$*" in *failfail*)
  echo "ERROR: HTTP Error 503: Service Unavailable" >&2
  exit 1;;
esac
{WRITE_OUTPUT}"#
            ),
        );
        let cache = Arc::new(
            AudioCache::new(cache_dir.path().to_path_buf(), u64::MAX, yt_dlp)
                .await
                .unwrap(),
        );
        let failing: Vec<_> = (0..MAX_CONCURRENT_DOWNLOADS)
            .map(|i| {
                let cache = cache.clone();
                tokio::spawn(async move { cache.get(&format!("failfail{i:03}")).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        cache.get("goodgoodgoo").await.unwrap();
        assert!(
            failing.iter().all(|t| !t.is_finished()),
            "a healthy download doesn't wait for the retries of failing ones"
        );
        for task in failing {
            task.await.unwrap().unwrap_err();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keeps_downloads_of_other_processes_sharing_the_cache() {
        let tools = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let leftover = cache_dir.path().join(".dl-leftover");
        std::fs::create_dir(&leftover).unwrap();
        // Signals that it started, then waits to be released before writing its output.
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            &format!(
                "touch \"$(dirname \"$0\")/started\"\n\
                 while [ ! -e \"$(dirname \"$0\")/release\" ]; do sleep 0.05; done\n{WRITE_OUTPUT}"
            ),
        );
        let new_cache =
            || AudioCache::new(cache_dir.path().to_path_buf(), u64::MAX, yt_dlp.clone());
        // A process spawned by another test briefly shares every open file, the lock included
        // (macOS closes the spawned process's copies only once it starts running), so a sole
        // process may take another start to clean up.
        let sole_cache = || async {
            for _ in 0..100 {
                let cache = new_cache().await.unwrap();
                if !leftover.exists() {
                    return cache;
                }
                drop(cache);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("a sole process cleans up leftovers");
        };

        let first = Arc::new(sole_cache().await);
        std::fs::create_dir(&leftover).unwrap();

        let download = tokio::spawn({
            let first = first.clone();
            async move { first.get("dQw4w9WgXcQ").await }
        });
        while !tools.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let second = new_cache().await.unwrap();
        std::fs::write(tools.path().join("release"), "").unwrap();
        let path = download.await.unwrap().unwrap();
        assert!(path.is_file(), "the first process's download survives");
        assert!(
            leftover.exists(),
            "leftovers stay while the cache is shared"
        );

        drop(first);
        drop(second);
        sole_cache().await;
    }

    #[tokio::test]
    async fn downloads_finishing_together_evict_once_and_report_sizes_in_order() {
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(cache_dir.path().to_path_buf(), 25, "false".into())
            .await
            .unwrap();
        let (_, mut updates) = cache.subscribe().await;
        let now = SystemTime::now();
        for (i, id) in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"]
            .iter()
            .enumerate()
        {
            let path = cache_dir.path().join(format!("{id}.m4a"));
            std::fs::write(&path, [0u8; 10]).unwrap();
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(100 - 10 * i as u64))
                .unwrap();
        }
        let (c, d) = (
            cache_dir.path().join("ccccccccccc.m4a"),
            cache_dir.path().join("ddddddddddd.m4a"),
        );
        let (a, b) = tokio::join!(cache.evict(&c), cache.evict(&d));
        a.unwrap();
        b.unwrap();
        let mut evicted = Vec::new();
        let mut sizes = Vec::new();
        while let Ok(event) = updates.try_recv() {
            match event {
                CacheEvent::Evicted(ids) => evicted.extend(ids),
                CacheEvent::Usage(usage) => sizes.push(usage.used_bytes),
                CacheEvent::Download(_) => panic!("unexpected {event:?}"),
            }
        }
        evicted.sort();
        assert_eq!(evicted, ["aaaaaaaaaaa", "bbbbbbbbbbb"]);
        assert_eq!(sizes, [20, 20], "each eviction saw the other's result");
    }

    fn session(cache: &Arc<AudioCache>) -> AudioQueue {
        AudioQueue {
            cache: cache.clone(),
            ids: Vec::new(),
        }
    }

    #[tokio::test]
    async fn queues_replace_and_protect_files_until_the_last_session_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(
            AudioCache::new(dir.path().into(), 0, "false".into())
                .await
                .unwrap(),
        );
        let a = "aaaaaaaaaaa";
        let b = "bbbbbbbbbbb";
        let c = "ccccccccccc";
        let path = |id| dir.path().join(format!("{id}.m4a"));
        for id in [a, b, c] {
            std::fs::write(path(id), [0; 10]).unwrap();
        }
        let mut first = session(&cache);
        let mut second = session(&cache);
        first.replace(vec![a.into(), b.into()]).unwrap();
        second.replace(vec![b.into(), c.into()]).unwrap();
        first.replace(vec!["../bad".into()]).unwrap();
        assert!(first.ids.is_empty());
        first
            .replace(vec![c.into(), "bad".into(), b.into()])
            .unwrap();
        assert_eq!(first.ids, [c, b]);
        first.replace(vec![c.into(), c.into()]).unwrap();
        assert!(first.replace(vec![a.into(); 4]).is_err());
        assert_eq!(first.ids, [c]);
        let keep = dir.path().join("other.m4a");
        cache.evict(&keep).await.unwrap();
        assert!(!path(a).exists());
        assert!(path(b).exists() && path(c).exists());
        drop(second);
        cache.evict(&keep).await.unwrap();
        assert!(!path(b).exists() && path(c).exists());
        drop(first);
        cache.evict(&keep).await.unwrap();
        assert!(!path(c).exists());
        assert!(cache.scheduler.lock().unwrap().wanted.is_empty());
    }

    mod scheduling {
        use super::*;

        fn id(n: usize) -> String {
            format!("{n:011}")
        }

        fn want(queue: &mut AudioQueue, tracks: &[usize]) {
            queue
                .replace(tracks.iter().copied().map(id).collect())
                .unwrap();
        }

        // Each process announces itself and waits for its own release file.
        struct SlowDownloads {
            cache: Arc<AudioCache>,
            dir: tempfile::TempDir,
        }

        #[cfg(unix)]
        fn slow_yt_dlp(dir: &Path) -> String {
            fake_yt_dlp(
                dir,
                r#"
if [ -f "${0%/*}/refuse" ]; then
  case "$*" in *--force-ipv4*) ;; *)
    echo "ERROR: unable to download video data: HTTP Error 403: Forbidden" >&2
    exit 1;;
  esac
fi
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--output" ]; then out="$2"; fi
  url="$1"
  shift
done
id="${url##*=}"
cd "${0%/*}"
if [ -f "$id.wrapper" ]; then
  # A helper that outlives a TERM sent to the wrapper.
  (trap '' TERM; echo ready > "$id.ready"; exec sleep 15) &
  helper=$!
  echo "$helper" > "$id.child"
  while [ ! -f "$id.ready" ]; do sleep 0.01; done
  echo "$$" >> "$id.started"
  wait "$helper"
  exit 1
fi
echo "$$" >> "$id.started"
while [ ! -f "$id.go" ] && [ -d "${out%/*}" ]; do sleep 0.02; done
printf audio > "${out%/*}/audio.m4a"
"#,
            )
        }

        /// The batch file is a wrapper as well, so a download with a helper is a
        /// tree of three. The helper keeps a file in the download directory open.
        #[cfg(windows)]
        fn slow_yt_dlp(dir: &Path) -> String {
            std::fs::write(
                dir.join("slow.ps1"),
                r#"
$out = Split-Path $args[[array]::IndexOf($args, '--output') + 1]
$id = "$PSScriptRoot\$(($args[-1] -split '=')[-1])"
# Where the standalone yt-dlp would extract itself.
if ($env:TMP -ne $out -or $env:TEMP -ne $out) { exit 1 }
if ((Test-Path "$PSScriptRoot\refuse") -and $args -notcontains '--force-ipv4') {
  [Console]::Error.WriteLine('ERROR: unable to download video data: HTTP Error 403: Forbidden')
  exit 1
}
if (Test-Path "$id.wrapper") {
  # With a window of its own (hidden), the helper doesn't inherit our output pipes.
  $window = if (Test-Path "$id.detach") { @{ WindowStyle = 'Hidden' } } else { @{ NoNewWindow = $true } }
  Start-Process powershell @window -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSScriptRoot\helper.ps1`" `"$id`" `"$out\audio.m4a.part`""
  while (-not (Test-Path "$id.ready")) { Start-Sleep -Milliseconds 10 }
  [IO.File]::AppendAllText("$id.started", "$PID`n")
  if (Test-Path "$id.go") { [IO.File]::WriteAllText("$out\audio.m4a", 'audio'); exit 0 }
  if (Test-Path "$id.detach") { exit 1 }
  if (Test-Path "$id.orphan") { exit 0 }
  Start-Sleep 60
  exit 1
}
[IO.File]::AppendAllText("$id.started", "$PID`n")
while (-not (Test-Path "$id.go") -and (Test-Path $out)) { Start-Sleep -Milliseconds 20 }
[IO.File]::WriteAllText("$out\audio.m4a", 'audio')
"#,
            )
            .unwrap();
            std::fs::write(
                dir.join("helper.ps1"),
                r#"
$file = [IO.File]::Create($args[1])
[IO.File]::WriteAllText("$($args[0]).child", "$PID")
[IO.File]::WriteAllText("$($args[0]).ready", '')
Start-Sleep 60
$file.Close()
"#,
            )
            .unwrap();
            let path = dir.join("yt-dlp.cmd");
            std::fs::write(
                &path,
                "@powershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0slow.ps1\" %*\r\n",
            )
            .unwrap();
            path.display().to_string()
        }

        #[cfg(unix)]
        fn is_running(pid: u32) -> bool {
            unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
        }

        #[cfg(windows)]
        fn is_running(pid: u32) -> bool {
            let filter = format!("PID eq {pid}");
            let output = std::process::Command::new("tasklist")
                .args(["/NH", "/FO", "CSV", "/FI", &filter])
                .output()
                .unwrap();
            // Also succeeds if there is no such process.
            assert!(
                output.status.success(),
                "tasklist failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
        }

        impl SlowDownloads {
            async fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let tool = slow_yt_dlp(dir.path());
                let cache = Arc::new(
                    AudioCache::new(dir.path().into(), u64::MAX, tool)
                        .await
                        .unwrap(),
                );
                Self { cache, dir }
            }

            async fn until(&self, mut condition: impl FnMut() -> bool) {
                tokio::time::timeout(Duration::from_secs(30), async {
                    while !condition() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }

            /// Waits for the whole line with the process id, not just for the file, since the
            /// process may be stopped right after this.
            async fn started(&self, tracks: &[usize]) {
                self.until(|| {
                    tracks.iter().all(|&n| {
                        std::fs::read_to_string(self.dir.path().join(format!("{}.started", id(n))))
                            .is_ok_and(|pid| pid.ends_with('\n'))
                    })
                })
                .await;
            }

            async fn queued(&self, tracks: &[usize]) {
                self.until(|| {
                    let active = self.cache.active.lock().unwrap();
                    tracks.iter().all(|&n| {
                        active
                            .get(&id(n))
                            .is_some_and(|u| u.status == AudioDownloadStatus::Queued)
                    })
                })
                .await;
            }

            fn release(&self, n: usize) {
                std::fs::write(self.dir.path().join(format!("{}.go", id(n))), "").unwrap();
            }

            async fn finish(&self, tracks: &[usize]) {
                for &n in tracks {
                    self.release(n);
                }
                self.until(|| self.cache.scheduler.lock().unwrap().jobs.is_empty())
                    .await;
                for &n in tracks {
                    assert!(self.cache.cached(&id(n)).await.is_some());
                    let runs =
                        std::fs::read_to_string(self.dir.path().join(format!("{}.started", id(n))))
                            .unwrap();
                    assert_eq!(runs.lines().count(), 1, "track {n}");
                }
                assert!(self.cache.failures.lock().unwrap().is_empty());
                assert!(!std::fs::read_dir(self.dir.path()).unwrap().any(|e| e
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".dl-")));
            }

            fn use_wrapper(&self, n: usize) {
                std::fs::write(self.dir.path().join(format!("{}.wrapper", id(n))), "").unwrap();
            }

            fn assert_stopped(&self, n: usize) {
                for suffix in ["started", "child"] {
                    let pid = std::fs::read_to_string(
                        self.dir.path().join(format!("{}.{suffix}", id(n))),
                    )
                    .unwrap();
                    let pid = pid.trim().parse().unwrap();
                    assert!(!is_running(pid), "{suffix} {pid} still running");
                }
            }

            async fn block_slots(&self) {
                for n in 20..23 {
                    self.cache.download_in_background(&id(n));
                }
                self.started(&[20, 21, 22]).await;
            }
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn current_always_gets_the_only_free_slot_on_a_new_queue() {
            let slow = SlowDownloads::new().await;
            for n in [20, 21] {
                slow.cache.download_in_background(&id(n));
            }
            slow.started(&[20, 21]).await;
            let mut queue = session(&slow.cache);
            for current in (100..220).step_by(3) {
                let tracks = [current, current + 1, current + 2];
                want(&mut queue, &tracks);
                let started = |n| slow.dir.path().join(format!("{}.started", id(n))).exists();
                slow.until(|| tracks.into_iter().any(started)).await;
                assert!(started(current), "lost the slot for {current}");
                want(&mut queue, &[]);
                slow.release(current);
                slow.until(|| slow.cache.scheduler.lock().unwrap().jobs.len() == 2)
                    .await;
            }
            slow.finish(&[20, 21]).await;
        }

        #[tokio::test]
        async fn playback_uses_a_file_cached_elsewhere_while_queued() {
            let slow = SlowDownloads::new().await;
            slow.block_slots().await;
            let cache = &slow.cache;
            let mut queue = session(cache);
            want(&mut queue, &[1]);
            slow.queued(&[1]).await;

            // Another backend shares the cache. Playback shouldn't wait for
            // a slot just to discover that this download is already complete.
            let path = cache.dir.join(format!("{}.m4a", id(1)));
            std::fs::write(&path, "audio").unwrap();
            let response = tokio::time::timeout(
                Duration::from_secs(1),
                serve(cache, &id(1), Some(&cache.key), request(Method::GET, None)),
            )
            .await
            .expect("GET waited for a download slot");
            assert_eq!(response.status(), StatusCode::OK);
            slow.finish(&[20, 21, 22]).await;
            assert!(!cache.dir.join(format!("{}.started", id(1))).exists());
        }

        #[tokio::test]
        async fn cache_hits_and_remembered_failures_unblock_lower_priorities() {
            let slow = SlowDownloads::new().await;
            let cache = &slow.cache;
            std::fs::write(cache.dir.join(format!("{}.m4a", id(1))), "audio").unwrap();
            cache.failures.lock().unwrap().insert(
                id(2),
                Failure {
                    expires: Instant::now() + FAILURE_TTL,
                    transient: false,
                    error: "unavailable".into(),
                },
            );
            let mut updates = cache.updates.subscribe();
            let mut queue = session(cache);
            want(&mut queue, &[1, 2, 3]);
            slow.started(&[3]).await;
            while let Ok(event) = updates.try_recv() {
                if let CacheEvent::Download(update) = event {
                    assert_eq!(update.yt_id, id(3));
                }
            }
            cache.failures.lock().unwrap().clear();
            slow.finish(&[3]).await;
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn dropping_during_backoff_clears_progress_without_retry_or_failure() {
            let slow = SlowDownloads::new().await;
            fake_yt_dlp(
                slow.dir.path(),
                r#"
echo run >> "${0%/*}/runs"
echo "ERROR: HTTP Error 403: Forbidden" >&2
exit 1
"#,
            );
            let cache = &slow.cache;
            let mut updates = cache.updates.subscribe();
            let mut queue = session(cache);
            want(&mut queue, &[1]);
            slow.until(|| {
                cache
                    .scheduler
                    .lock()
                    .unwrap()
                    .jobs
                    .get(&id(1))
                    .is_some_and(|job| job.phase == Phase::Backoff)
            })
            .await;
            drop(queue);
            slow.finish(&[]).await;
            assert!(cache.subscribe().await.0.downloads.is_empty());
            assert!(std::iter::from_fn(|| updates.try_recv().ok())
                .any(|e| e == CacheEvent::Evicted(vec![id(1)])));
            assert_eq!(
                std::fs::read_to_string(cache.dir.join("runs")).unwrap(),
                "run\n"
            );
        }

        #[tokio::test]
        async fn cancellation_during_ipv4_retry_cleans_up() {
            let slow = SlowDownloads::new().await;
            std::fs::write(slow.dir.path().join("refuse"), []).unwrap();
            slow.use_wrapper(3);
            slow.cache.download_in_background(&id(3));
            slow.started(&[3]).await;
            slow.cache.stop_downloads().await;
            slow.assert_stopped(3);
            slow.finish(&[]).await;
            assert!(slow.cache.active.lock().unwrap().is_empty());
            assert!(slow.cache.prefer_ipv4_until.lock().unwrap().is_none());
        }

        #[tokio::test]
        async fn ipv4_deadline_is_transient() {
            let slow = SlowDownloads::new().await;
            let error = slow
                .cache
                .download_once(&id(3), true, slow.started(&[3]), &CancellationToken::new())
                .await
                .unwrap_err();
            assert!(connection_failed(&error));
            assert!(is_transient(&error));
            slow.finish(&[]).await;
        }

        #[tokio::test]
        async fn timeout_stops_the_wrapper_and_its_child() {
            let slow = SlowDownloads::new().await;
            slow.use_wrapper(3);
            // Trigger the timeout only once both processes have announced themselves.
            let deadline = slow.started(&[3]);
            let error = slow
                .cache
                .download_once(&id(3), false, deadline, &CancellationToken::new())
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "yt-dlp timed out");
            slow.assert_stopped(3);
            slow.finish(&[]).await;
        }

        #[cfg(windows)]
        #[tokio::test]
        async fn stops_a_child_that_outlives_its_wrapper() {
            let slow = SlowDownloads::new().await;
            slow.use_wrapper(3);
            std::fs::write(slow.dir.path().join(format!("{}.orphan", id(3))), "").unwrap();
            let deadline = async {
                slow.started(&[3]).await;
                let path = slow.dir.path().join(format!("{}.started", id(3)));
                let pid = std::fs::read_to_string(path)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                slow.until(|| !is_running(pid)).await;
            };
            let error = slow
                .cache
                .download_once(&id(3), false, deadline, &CancellationToken::new())
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "yt-dlp timed out");
            slow.assert_stopped(3);
            slow.finish(&[]).await;
        }

        /// The pipes close when the wrapper exits, so the download ends without being stopped.
        #[cfg(windows)]
        #[tokio::test]
        async fn cleans_up_after_a_wrapper_that_leaves_a_detached_child() {
            let slow = SlowDownloads::new().await;
            for (n, succeeds) in [(3, false), (4, true)] {
                slow.use_wrapper(n);
                std::fs::write(slow.dir.path().join(format!("{}.detach", id(n))), "").unwrap();
                if succeeds {
                    slow.release(n);
                }
                let result = tokio::time::timeout(Duration::from_secs(30), slow.cache.get(&id(n)))
                    .await
                    .expect("waited for the detached child");
                assert_eq!(result.is_ok(), succeeds, "{result:?}");
                slow.assert_stopped(n);
                slow.cache.failures.lock().unwrap().clear();
                slow.finish(&[]).await;
            }
        }

        #[tokio::test]
        async fn shutdown_stops_protected_downloads_and_their_children() {
            let slow = SlowDownloads::new().await;
            slow.use_wrapper(3);
            slow.cache.download_in_background(&id(3));
            slow.started(&[3]).await;
            slow.cache.stop_downloads().await;
            slow.assert_stopped(3);
            slow.finish(&[]).await;
        }

        #[tokio::test]
        async fn latest_positions_across_sessions_beat_requests_then_stale_work() {
            let slow = SlowDownloads::new().await;
            slow.block_slots().await;
            let cache = &slow.cache;
            let abandoned = tokio::spawn({
                let cache = cache.clone();
                async move { cache.get(&id(7)).await }
            });
            slow.queued(&[7]).await;
            abandoned.abort();
            assert!(abandoned.await.is_err());
            cache.download_in_background(&id(6));
            slow.queued(&[6]).await;
            let mut first = session(cache);
            let mut second = session(cache);
            want(&mut first, &[1, 2, 3]);
            slow.queued(&[1, 2, 3]).await;
            want(&mut first, &[3, 2, 1]);
            want(&mut second, &[4, 1]);
            slow.queued(&[4]).await;
            // 3 and 4 are current. 1 moved down in the first queue but
            // remains next in the second, tied with 2.
            slow.release(20);
            slow.started(&[3]).await;
            slow.release(3);
            slow.started(&[4]).await;
            slow.release(21);
            slow.release(22);
            slow.started(&[1, 2]).await;
            slow.release(4);
            slow.started(&[6]).await;
            slow.finish(&[20, 21, 22, 1, 2, 3, 4, 6, 7]).await;
        }

        #[tokio::test]
        async fn quick_skips_give_the_next_three_slots_to_tracks_10_to_12() {
            let slow = SlowDownloads::new().await;
            slow.block_slots().await;
            let mut queue = session(&slow.cache);
            for n in 1..=10 {
                let tracks = [n, n + 1, n + 2];
                want(&mut queue, &tracks);
                slow.queued(&tracks).await;
            }
            for n in 10..13 {
                slow.release(n + 10);
                slow.started(&[n]).await;
            }
            slow.finish(&[20, 21, 22, 10, 11, 12]).await;
            for n in 1..10 {
                assert!(!slow.dir.path().join(format!("{}.started", id(n))).exists());
            }
        }

        #[tokio::test]
        async fn stale_running_downloads_finish_unless_wanted_work_needs_the_slot() {
            let slow = SlowDownloads::new().await;
            slow.use_wrapper(3);
            let cache = &slow.cache;
            let mut queue = session(cache);
            let mut other = session(cache);
            want(&mut queue, &[1, 2, 3]);
            slow.started(&[1, 2, 3]).await;
            let mut a = cache.updates.subscribe();
            let mut b = cache.updates.subscribe();
            want(&mut other, &[1]);
            cache.download_in_background(&id(2));
            let http_id = id(3);
            let mut http = Box::pin(cache.get(&http_id));
            assert!(futures::poll!(&mut http).is_pending());
            want(&mut queue, &[4]);
            slow.queued(&[4]).await;
            assert!(cache
                .scheduler
                .lock()
                .unwrap()
                .jobs
                .values()
                .all(|job| !job.cancel.is_cancelled()));
            drop(http);
            slow.started(&[4]).await;
            for receiver in [&mut a, &mut b] {
                assert!(std::iter::from_fn(|| receiver.try_recv().ok())
                    .any(|e| e == CacheEvent::Evicted(vec![id(3)])));
            }
            assert!(cache
                .subscribe()
                .await
                .0
                .downloads
                .iter()
                .all(|u| u.yt_id != id(3)));
            slow.assert_stopped(3);
            // No queued playback work. Even a manual request waits for a stale transfer.
            drop(other);
            cache.download_in_background(&id(5));
            slow.queued(&[5]).await;
            slow.release(1);
            slow.started(&[5]).await;
            slow.finish(&[1, 2, 4, 5]).await;
        }

        #[tokio::test]
        async fn one_wanted_track_interrupts_only_one_stale_transfer() {
            let slow = SlowDownloads::new().await;
            let mut queue = session(&slow.cache);
            want(&mut queue, &[1, 2, 3]);
            slow.started(&[1, 2, 3]).await;
            want(&mut queue, &[4]);
            slow.started(&[4]).await;
            let survivors: Vec<_> = (1..=4)
                .filter(|&n| slow.cache.active.lock().unwrap().contains_key(&id(n)))
                .collect();
            assert_eq!(survivors.len(), 3);
            slow.finish(&survivors).await;
        }

        #[tokio::test]
        async fn requests_joining_cancelled_jobs_get_fresh_downloads() {
            let slow = SlowDownloads::new().await;
            slow.block_slots().await;
            let cache = &slow.cache;
            let mut queue = session(cache);
            want(&mut queue, &[1, 2, 3]);
            slow.queued(&[1, 2, 3]).await;
            let mut updates = cache.updates.subscribe();
            // No yield between committing the drops and joining the dying job.
            drop(queue);
            let http_id = id(1);
            let mut http = Box::pin(cache.get(&http_id));
            assert!(futures::poll!(&mut http).is_pending());
            cache.download_in_background(&id(2));
            for n in 20..23 {
                slow.release(n);
            }
            slow.release(1);
            tokio::time::timeout(Duration::from_secs(10), http)
                .await
                .unwrap()
                .unwrap();
            slow.started(&[2]).await;
            slow.finish(&[1, 2, 20, 21, 22]).await;
            let events: Vec<_> = std::iter::from_fn(|| updates.try_recv().ok()).collect();
            for n in 1..=3 {
                assert!(events.contains(&CacheEvent::Evicted(vec![id(n)])));
            }
            assert!(cache.subscribe().await.0.downloads.is_empty());
        }
    }

    #[cfg(unix)]
    async fn wait_for_status(
        updates: &mut broadcast::Receiver<CacheEvent>,
        status: AudioDownloadStatus,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let CacheEvent::Download(update) = updates.recv().await.unwrap() {
                    if update.status == status {
                        return;
                    }
                }
            }
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wanted_track_retries_after_cooldown_and_recovers_a_missing_file() {
        let tools = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            &format!(
                r#"
if [ ! -f "$(dirname "$0")/retry" ]; then
    echo "ERROR: Video unavailable" >&2
    exit 1
fi
if [ ! -f "$(dirname "$0")/ready" ]; then
    echo "ERROR: HTTP Error 403: Forbidden" >&2
    exit 1
fi
{WRITE_OUTPUT}"#
            ),
        );
        let cache = Arc::new(
            AudioCache::new(dir.path().into(), u64::MAX, yt_dlp)
                .await
                .unwrap(),
        );
        let (_, mut updates) = cache.subscribe().await;
        let mut queue = session(&cache);
        let id = "dQw4w9WgXcQ";
        queue.replace(vec![id.into()]).unwrap();
        wait_for_status(&mut updates, AudioDownloadStatus::Failed).await;
        // A later on-demand request fails transiently after a permanent failure.
        cache.failures.lock().unwrap().get_mut(id).unwrap().expires = Instant::now();
        std::fs::write(tools.path().join("retry"), []).unwrap();
        assert!(
            cache
                .get_or_download(id, false)
                .await
                .unwrap_err()
                .transient
        );
        wait_for_status(&mut updates, AudioDownloadStatus::Failed).await;
        let expires = cache.failures.lock().unwrap()[id].expires;
        std::fs::write(tools.path().join("ready"), []).unwrap();
        wait_for_status(&mut updates, AudioDownloadStatus::Queued).await;
        assert!(Instant::now() >= expires);
        wait_for_status(&mut updates, AudioDownloadStatus::Done).await;
        let file = cache.cached(id).await.unwrap();
        std::fs::remove_file(&file).unwrap();
        wait_for_status(&mut updates, AudioDownloadStatus::Done).await;
        assert!(file.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permanent_failure_stays_stopped_even_after_expiry() {
        let tools = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let yt_dlp = fake_yt_dlp(
            tools.path(),
            r#"echo run >> "$(dirname "$0")/runs"
echo "ERROR: Video unavailable" >&2
exit 1"#,
        );
        let cache = Arc::new(
            AudioCache::new(dir.path().into(), u64::MAX, yt_dlp)
                .await
                .unwrap(),
        );
        let (_, mut updates) = cache.subscribe().await;
        let mut queue = session(&cache);
        let id = "dQw4w9WgXcQ";
        queue.replace(vec![id.into()]).unwrap();
        wait_for_status(&mut updates, AudioDownloadStatus::Failed).await;
        cache.failures.lock().unwrap().clear();
        queue.replace(vec![id.into()]).unwrap();
        tokio::time::sleep(TRANSIENT_FAILURE_TTL * 2).await;
        assert_eq!(
            std::fs::read_to_string(tools.path().join("runs")).unwrap(),
            "run\n"
        );

        // A successful on-demand attempt ends the permanent failure even
        // if another process removes the file before the next check.
        fake_yt_dlp(tools.path(), WRITE_OUTPUT);
        let file = cache.get(id).await.unwrap();
        std::fs::remove_file(&file).unwrap();
        wait_for_status(&mut updates, AudioDownloadStatus::Done).await;
        wait_for_status(&mut updates, AudioDownloadStatus::Done).await;
        assert!(file.exists());
    }

    #[tokio::test]
    async fn evicts_least_recently_played_files() {
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(cache_dir.path().to_path_buf(), 25, "false".into())
            .await
            .unwrap();
        let (_, mut updates) = cache.subscribe().await;
        let now = SystemTime::now();
        let waveforms = cache_dir.path().join(WAVEFORM_DIR);
        std::fs::create_dir(&waveforms).unwrap();
        for (i, id) in ["oldoldoldol", "midmidmidmi", "newnewnewne"]
            .iter()
            .enumerate()
        {
            std::fs::write(waveforms.join(format!("{id}.peaks")), [0u8; 3]).unwrap();
            std::fs::write(waveforms.join(format!("{id}.beats")), [0u8; 5]).unwrap();
            let path = cache_dir.path().join(format!("{id}.m4a"));
            std::fs::write(&path, [0u8; 10]).unwrap();
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(100 - 10 * i as u64))
                .unwrap();
        }
        cache
            .evict(&cache_dir.path().join("oldoldoldol.m4a"))
            .await
            .unwrap();
        assert!(
            cache_dir.path().join("oldoldoldol.m4a").exists(),
            "kept file survives"
        );
        assert!(!cache_dir.path().join("midmidmidmi.m4a").exists());
        assert!(cache_dir.path().join("newnewnewne.m4a").exists());
        assert!(
            !waveforms.join("midmidmidmi.peaks").exists()
                && !waveforms.join("midmidmidmi.beats").exists(),
            "the waveform and beats go with their audio"
        );
        assert!(waveforms.join("newnewnewne.peaks").exists());
        assert_eq!(
            updates.try_recv().unwrap(),
            CacheEvent::Evicted(vec!["midmidmidmi".to_string()])
        );
        let usage = Usage {
            used_bytes: 20,
            limit_bytes: 25,
        };
        assert_eq!(updates.try_recv().unwrap(), CacheEvent::Usage(usage));
        let (snapshot, _) = cache.subscribe().await;
        assert_eq!(snapshot.usage, Some(usage));
        let mut cached = snapshot.cached;
        cached.sort();
        assert_eq!(cached, ["newnewnewne", "oldoldoldol"]);
    }
}
