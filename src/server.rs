use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};

use anyhow::Context;
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Extension,
};
use futures::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc};

use crate::{
    audio, beatport, beats, db, git, health,
    message::{
        MsgClient, MsgServer, PlaylistEdit, PlaylistSync, PlaylistSyncState, PlaylistTargetStatus,
        PlaylistView, SearchKind,
    },
    models::{Collection, Track},
    playlist_sync::{self, InFlight, Outcome},
    playlists::{self, ExportTarget, Playlist, Service, SyncRecords},
    scraper,
    settings::Settings,
    spotify,
    tailscale::{self, TailscaleStatus},
    update_check,
    utils::{self, PathKind},
    youtube,
};

/// How long collection changes wait before being committed and pushed, so that a burst of
/// edits/ratings/plays becomes one commit and one network round-trip instead of one per change.
const GIT_SYNC_DELAY: Duration = Duration::from_secs(5 * 60);
/// How long a sync that found a repo in step with its remote spares selecting it another check
/// for upstream changes.
const UPSTREAM_CHECK_REUSE: Duration = Duration::from_secs(60 * 60);

/// Pending debounced syncs, keyed by canonical repo path. An entry exists only while its task is
/// still waiting out `GIT_SYNC_DELAY`; the task removes it before it starts syncing.
static SCHEDULED_SYNCS: LazyLock<Mutex<HashMap<PathBuf, tokio::task::JoinHandle<()>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A collection file that a session moved or deleted, announced to all sessions: any other
/// session with it open still has a pool on the old path, which SQLite refuses to write to.
#[derive(Clone, Debug)]
struct CollectionMoved {
    /// The session that moved it, which has already updated itself.
    origin: uuid::Uuid,
    from: PathBuf,
    /// `None` if the collection was deleted.
    to: Option<PathBuf>,
}

static COLLECTION_MOVES: LazyLock<broadcast::Sender<CollectionMoved>> =
    LazyLock::new(|| broadcast::channel(64).0);

/// Tells the other sessions that a collection moved; sent while the repo lock is still held, so
/// that their reopening (which takes it too) can't race a follow-up change to the same file.
fn announce_collection_moved(origin: uuid::Uuid, from: PathBuf, to: Option<PathBuf>) {
    // An error only means there are no sessions to tell.
    let _ = COLLECTION_MOVES.send(CollectionMoved { origin, from, to });
}

/// A repo whose playlists a session changed, announced to all sessions so that the others with
/// that repo re-send them.
#[derive(Clone, Debug)]
struct PlaylistsChanged {
    origin: uuid::Uuid,
    repo: PathBuf,
}

static PLAYLISTS_CHANGED: LazyLock<broadcast::Sender<PlaylistsChanged>> =
    LazyLock::new(|| broadcast::channel(64).0);

fn announce_playlists_changed(origin: uuid::Uuid, repo: PathBuf) {
    // An error only means there are no sessions to tell.
    let _ = PLAYLISTS_CHANGED.send(PlaylistsChanged { origin, repo });
}

/// The status of a sync no session is waiting on (`schedule_git_sync`), for every session that
/// has its repo: the session that scheduled it may have gone, e.g. reconnected.
#[derive(Clone, Debug)]
struct RepoStatus {
    repo: PathBuf,
    report: git::SyncReport,
}

static REPO_STATUS: LazyLock<broadcast::Sender<RepoStatus>> =
    LazyLock::new(|| broadcast::channel(64).0);

/// Each repo's last `RepoStatus`, re-sent to a session that missed some.
static LAST_REPO_STATUS: LazyLock<Mutex<HashMap<PathBuf, git::SyncReport>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn announce_repo_status(repo: &Path, report: git::SyncReport) {
    let repo = sync_key(repo);
    LAST_REPO_STATUS
        .lock()
        .expect("repo status poisoned")
        .insert(repo.clone(), report.clone());
    // An error only means there are no sessions to tell.
    let _ = REPO_STATUS.send(RepoStatus { repo, report });
}

/// Feeds `RepoStatus` announcements into this session's event queue.
async fn forward_repo_status(events: mpsc::Sender<SessionEvent>) {
    let mut statuses = REPO_STATUS.subscribe();
    loop {
        match statuses.recv().await {
            Ok(RepoStatus { repo, report }) => {
                let event = InternalEvent::RepoStatus { repo, report };
                if events.send(SessionEvent::Internal(event)).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!("Missed {missed} repo status announcements");
                // Whatever was missed, each repo's latest status is what counts.
                let latest: Vec<_> = LAST_REPO_STATUS
                    .lock()
                    .expect("repo status poisoned")
                    .iter()
                    .map(|(repo, report)| (repo.clone(), report.clone()))
                    .collect();
                for (repo, report) in latest {
                    let event = InternalEvent::RepoStatus { repo, report };
                    if events.send(SessionEvent::Internal(event)).await.is_err() {
                        return;
                    }
                }
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Feeds other sessions' `PlaylistsChanged` announcements into this session's event queue.
async fn forward_playlist_changes(session: uuid::Uuid, events: mpsc::Sender<SessionEvent>) {
    let mut changes = PLAYLISTS_CHANGED.subscribe();
    loop {
        match changes.recv().await {
            Ok(changed) if changed.origin == session => {}
            Ok(PlaylistsChanged { repo, .. }) => {
                let event = InternalEvent::PlaylistsChanged { repo };
                if events.send(SessionEvent::Internal(event)).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!("Missed {missed} playlist change announcements");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Feeds other sessions' `CollectionMoved` announcements into this session's event queue.
async fn forward_collection_moves(session: uuid::Uuid, events: mpsc::Sender<SessionEvent>) {
    let mut moves = COLLECTION_MOVES.subscribe();
    loop {
        match moves.recv().await {
            Ok(moved) if moved.origin == session => {}
            Ok(CollectionMoved { from, to, .. }) => {
                let event = InternalEvent::CollectionMoved { from, to };
                if events.send(SessionEvent::Internal(event)).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!("Missed {missed} collection move announcements");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Sends the session which tracks are downloaded and the state of unfinished audio downloads, then
/// every change. If the session falls behind and misses changes, it gets the whole state again.
async fn forward_audio_cache(
    mut snapshot: audio::Snapshot,
    mut updates: broadcast::Receiver<audio::CacheEvent>,
    server_tx: mpsc::Sender<MsgServer>,
) {
    let download = |update: audio::DownloadUpdate| MsgServer::AudioDownload {
        yt_id: update.yt_id,
        status: update.status,
        progress: update.progress,
        error: update.error.map(|e| e.to_string()),
    };
    let usage = |usage: audio::Usage| MsgServer::AudioCacheUsage {
        used_bytes: usage.used_bytes,
        limit_bytes: usage.limit_bytes,
    };
    loop {
        let cached = MsgServer::AudioCached {
            yt_ids: snapshot.cached,
        };
        if server_tx.send(cached).await.is_err() {
            return;
        }
        for update in snapshot.downloads {
            if server_tx.send(download(update)).await.is_err() {
                return;
            }
        }
        if let Some(snapshot_usage) = snapshot.usage {
            if server_tx.send(usage(snapshot_usage)).await.is_err() {
                return;
            }
        }
        loop {
            let message = match updates.recv().await {
                Ok(audio::CacheEvent::Download(update)) => download(update),
                Ok(audio::CacheEvent::Evicted(yt_ids)) => MsgServer::AudioEvicted { yt_ids },
                Ok(audio::CacheEvent::Usage(u)) => usage(u),
                // Unlikely with the channel's capacity.
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!("Missed {missed} audio cache updates, resending its state");
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            if server_tx.send(message).await.is_err() {
                return;
            }
        }
        let Some((next_snapshot, next_updates)) = audio::subscribe().await else {
            return;
        };
        snapshot = next_snapshot;
        updates = next_updates;
    }
}

/// Work for a session's message loop: a message from the browser, or a follow-up posted by a task
/// the session spawned. Slow work (network, git) runs in spawned tasks so the loop stays
/// responsive, while any session-state changes it implies still happen in order on the loop.
enum SessionEvent {
    Disconnected,
    Client(Box<MsgClient>),
    Internal(InternalEvent),
}

enum InternalEvent {
    /// Another session moved (`to`) or deleted (`to: None`) the collection at `from`.
    CollectionMoved {
        from: PathBuf,
        to: Option<PathBuf>,
    },
    /// An update sync of `repo` that this session started, which may have changed the working
    /// tree, finished with `report`. If the session still has `repo`, it gets the report and the
    /// repo's collection list, and the client reopens its collection.
    RepoSynced {
        repo: PathBuf,
        report: git::SyncReport,
    },
    /// A background sync of `repo` (canonical, `sync_key`) reports `report`.
    RepoStatus {
        repo: PathBuf,
        report: git::SyncReport,
    },
    CloneFinished {
        id: i64,
        repo: Option<PathBuf>,
    },
    /// Another session changed the playlists of `repo`.
    PlaylistsChanged {
        repo: PathBuf,
    },
    ImportFinished {
        collection: PathBuf,
    },
}

#[derive(Default)]
struct SessionState {
    audio_queue: Option<audio::AudioQueue>,
    pool: Option<sqlx::SqlitePool>,
    collection: Option<Collection>,
    repo: Option<std::path::PathBuf>,
    /// The update sync this session started, and the repo it syncs: the session may have
    /// selected another since.
    repo_sync_task: Option<(PathBuf, tokio::task::JoinHandle<()>)>,
    search_task: Option<tokio::task::JoinHandle<()>>,
    health_check_task: Option<tokio::task::JoinHandle<()>>,
    /// The running `FindSimilarTracks` lookup and its request id.
    similar_tracks_task: Option<(i64, tokio::task::JoinHandle<()>)>,
    youtube_playlist_task: Option<tokio::task::JoinHandle<()>>,
    fixup_task: Option<tokio::task::JoinHandle<()>>,
}

impl SessionState {
    fn pool(&self) -> Option<&sqlx::SqlitePool> {
        self.pool.as_ref()
    }

    async fn set_collection(
        &mut self,
        path: std::path::PathBuf,
        validate: bool,
    ) -> anyhow::Result<bool> {
        if validate && !db::validate_db_schema(&path).await {
            self.pool = None;
            self.collection = None;
            return Ok(false);
        }

        if let Some(old_pool) = self.pool.take() {
            old_pool.close().await;
        }
        let pool = db::open_pool(&path).await?;
        let n = db::count_rows(&pool, &Default::default()).await?;
        self.collection = Some(Collection { path, size: n });
        self.pool = Some(pool);
        Ok(true)
    }

    async fn refresh_count(&mut self, filter_model: &crate::message::FilterModelMap) {
        if let (Some(pool), Some(col)) = (&self.pool, &mut self.collection) {
            if let Ok(n) = db::count_rows(pool, filter_model).await {
                col.size = n;
            }
        }
    }
}

/// Marks requests that reached the tailnet listener (see `tailscale.rs`).
#[derive(Clone, Copy)]
pub struct Tailnet;

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(settings): State<Arc<Settings>>,
    tailnet: Option<Extension<Tailnet>>,
) -> impl IntoResponse {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return (StatusCode::FORBIDDEN, "WebSocket Origin header required").into_response();
    };
    if tailnet.is_some() {
        return tailnet_ws_handler(ws, &headers, origin, settings);
    }
    if !websocket_origin_allowed(origin, &settings) {
        tracing::warn!(%origin, "Rejected WebSocket from untrusted origin");
        return (StatusCode::FORBIDDEN, "Untrusted WebSocket origin").into_response();
    }

    let offered = websocket_offered_protocol(&headers, AUTH_PROTOCOL);
    let ws = match settings.ws_token.as_deref().map(websocket_auth_protocol) {
        Some(expected) if websocket_auth_supplied(&headers, &expected) => ws.protocols([expected]),
        // A token the browser kept from a run with another one: told apart from an unreachable
        // server, so that the client forgets it.
        Some(_) if offered.is_some() => return reject(ws, offered, TOKEN_REJECTED),
        Some(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                "WebSocket authentication required",
            )
                .into_response()
        }
        // One kept from a run with a token: not needed, but a handshake that doesn't select the
        // protocol offered would fail.
        None => match offered {
            Some(offered) => ws.protocols([offered]),
            None => ws,
        },
    };
    with_message_limits(ws)
        .on_upgrade(move |socket| handle_socket(socket, settings, None))
        .into_response()
}

/// A WebSocket from the tailnet: only from the tailnet origin, with the tailnet token or a pairing
/// code, which the session then trades for the token.
fn tailnet_ws_handler(
    ws: WebSocketUpgrade,
    headers: &HeaderMap,
    origin: &str,
    settings: Arc<Settings>,
) -> axum::response::Response {
    let expected = tailscale::origin().and_then(|origin| parse_browser_origin(&origin));
    if expected.is_none() || parse_browser_origin(origin) != expected {
        tracing::warn!(%origin, "Rejected tailnet WebSocket from untrusted origin");
        return (StatusCode::FORBIDDEN, "Untrusted WebSocket origin").into_response();
    }
    let Some(token) = tailscale::token() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let auth = websocket_auth_protocol(&token);
    let (protocol, paired) = if websocket_auth_supplied(headers, &auth) {
        (auth, None)
    } else if let Some(pairing) = websocket_offered_protocol(headers, PAIRING_PROTOCOL) {
        // Used up even if the upgrade then fails: a code never works twice.
        if !tailscale::redeem_pairing_code(&pairing[PAIRING_PROTOCOL.len()..]) {
            return reject(ws, Some(pairing), PAIRING_REJECTED);
        }
        (pairing, Some(token))
    } else if let Some(auth) = websocket_offered_protocol(headers, AUTH_PROTOCOL) {
        return reject(ws, Some(auth), TOKEN_REJECTED);
    } else {
        // Closed with a code rather than refused with a 401, for the page to ask for a pairing
        // code: a Home Screen web app on iOS starts without the token Safari keeps.
        return reject(ws, None, SIGN_IN_REQUIRED);
    };
    with_message_limits(ws.protocols([protocol]))
        .on_upgrade(move |socket| handle_socket(socket, settings, paired))
        .into_response()
}

/// Browsers send a message as one frame, so frames may be as large as messages (64 MiB rather than
/// 16), which leaves room for an imported collection file (`MsgClient::ImportCollection`).
fn with_message_limits(ws: WebSocketUpgrade) -> WebSocketUpgrade {
    ws.max_message_size(MAX_MESSAGE_SIZE)
        .max_frame_size(MAX_MESSAGE_SIZE)
}

/// The largest message a client may send.
const MAX_MESSAGE_SIZE: usize = 64 << 20;

const AUTH_PROTOCOL: &str = "stereo.auth.";
const PAIRING_PROTOCOL: &str = "stereo.pair.";

/// The close codes for a pairing code that is invalid, expired or used, for a token that is not
/// (or no longer) the backend's, and for a tailnet connection that offers neither. Browsers can't
/// read the status of a failed handshake, so a rejection is told apart from an unreachable server
/// (after which the client offers the same again) by an upgrade closed with one of these.
/// `App.tsx` matches them. The main listener answers a missing token with a 401, which the desktop
/// launcher checks for.
const PAIRING_REJECTED: u16 = 4401;
const SIGN_IN_REQUIRED: u16 = 4402;
const TOKEN_REJECTED: u16 = 4403;

/// Upgrade, selecting the `protocol` offered, only to close with `code`.
fn reject(ws: WebSocketUpgrade, protocol: Option<String>, code: u16) -> axum::response::Response {
    let ws = match protocol {
        Some(protocol) => ws.protocols([protocol]),
        None => ws,
    };
    ws.on_upgrade(move |socket| close_with(socket, code))
        .into_response()
}

async fn close_with(mut socket: WebSocket, code: u16) {
    let reason = match code {
        PAIRING_REJECTED => "Invalid or expired pairing code",
        SIGN_IN_REQUIRED => "Sign-in required",
        _ => "Invalid token",
    };
    let close = Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }));
    if socket.send(close).await.is_ok() {
        // Wait for the client's close, so that it sees a clean close with the code.
        let drain = async { while let Some(Ok(_)) = socket.recv().await {} };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), drain).await;
    }
}

/// The first subprotocol the client offered that starts with `prefix`.
fn websocket_offered_protocol(headers: &HeaderMap, prefix: &str) -> Option<String> {
    headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)?
        .to_str()
        .ok()?
        .split(',')
        .map(str::trim)
        .find(|protocol| protocol.starts_with(prefix))
        .map(str::to_string)
}

#[derive(Debug, PartialEq, Eq)]
struct BrowserOrigin {
    scheme: String,
    host: String,
    port: u16,
}

fn parse_browser_origin(origin: &str) -> Option<BrowserOrigin> {
    let url = url::Url::parse(origin).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(BrowserOrigin {
        scheme: url.scheme().to_string(),
        host: url
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase(),
        port: url.port_or_known_default()?,
    })
}

fn websocket_origin_allowed(origin: &str, settings: &Settings) -> bool {
    let Some(origin) = parse_browser_origin(origin) else {
        return false;
    };

    let loopback = matches!(origin.host.as_str(), "localhost" | "127.0.0.1" | "::1");
    if loopback && origin.scheme == "http" && (origin.port == settings.port || settings.dev) {
        return true;
    }

    let bind_host = settings
        .host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if !matches!(bind_host.as_str(), "0.0.0.0" | "::")
        && origin.scheme == "http"
        && origin.host == bind_host
        && origin.port == settings.port
    {
        return true;
    }

    settings
        .allowed_origins
        .iter()
        .filter_map(|allowed| parse_browser_origin(allowed))
        .any(|allowed| allowed == origin)
}

fn websocket_auth_protocol(token: &str) -> String {
    let encoded = token
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{AUTH_PROTOCOL}{encoded}")
}

fn websocket_auth_supplied(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|protocols| {
            protocols
                .split(',')
                .any(|protocol| protocol.trim() == expected)
        })
}

/// Sends the session the tailnet status, then every change.
async fn forward_tailscale(
    mut status: tokio::sync::watch::Receiver<TailscaleStatus>,
    server_tx: mpsc::Sender<MsgServer>,
) {
    loop {
        let current = status.borrow_and_update().clone();
        if server_tx
            .send(MsgServer::Tailscale { status: current })
            .await
            .is_err()
            || status.changed().await.is_err()
        {
            break;
        }
    }
}

/// Sends the session the update check's result once known, then every change.
async fn forward_update_check(
    mut status: tokio::sync::watch::Receiver<Option<update_check::UpdateStatus>>,
    server_tx: mpsc::Sender<MsgServer>,
) {
    loop {
        let current = status.borrow_and_update().clone();
        if let Some(status) = current {
            if server_tx
                .send(MsgServer::UpdateCheck { status })
                .await
                .is_err()
            {
                break;
            }
        }
        if status.changed().await.is_err() {
            break;
        }
    }
}

/// `paired` is the token to hand to a client that connected with a pairing code.
async fn handle_socket(mut socket: WebSocket, settings: Arc<Settings>, paired: Option<String>) {
    // First and straight away, not after the send loop's batching delay: the pairing code is
    // used up already, and a connection lost before the token arrives would lose both.
    if let Some(token) = paired {
        // A batch of one, as `send_loop` sends them.
        let msg =
            serde_json::to_string(&[MsgServer::AuthToken { token }]).expect("serializing a token");
        if socket.send(Message::Text(msg.into())).await.is_err() {
            return;
        }
    }
    let (ws_sink, ws_stream) = socket.split();
    let uid = uuid::Uuid::new_v4();
    tracing::info!("WS connected: {uid}");

    let (server_tx, server_rx) = mpsc::channel::<MsgServer>(10_000);
    let (event_tx, event_rx) = mpsc::channel::<SessionEvent>(10_000);

    let home = settings.home_dir();
    let repos_dir = home.join("gitrepos");
    if let Err(e) = tokio::fs::create_dir_all(&repos_dir).await {
        tracing::warn!("Failed to create gitrepos dir: {e}");
    }

    // Spawn send / recv tasks
    let recv_task = tokio::spawn(recv_loop(ws_stream, event_tx.clone()));
    let moves_task = tokio::spawn(forward_collection_moves(uid, event_tx.clone()));
    let playlist_changes_task = tokio::spawn(forward_playlist_changes(uid, event_tx.clone()));
    let repo_status_task = tokio::spawn(forward_repo_status(event_tx.clone()));
    let send_task = tokio::spawn(send_loop(server_rx, ws_sink));

    // Send initial messages
    let _ = server_tx
        .send(MsgServer::BackendInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            home_dir: home.to_string_lossy().to_string(),
            audio_key: audio::key(),
        })
        .await;
    let tailscale_task = tailscale::subscribe()
        .map(|status| tokio::spawn(forward_tailscale(status, server_tx.clone())));
    let update_task = update_check::subscribe()
        .map(|status| tokio::spawn(forward_update_check(status, server_tx.clone())));
    // After BackendInfo, which makes the client forget downloads it knew from a previous connection.
    let downloads_task = audio::subscribe().await.map(|(snapshot, updates)| {
        tokio::spawn(forward_audio_cache(snapshot, updates, server_tx.clone()))
    });
    let _ = server_tx
        .send(MsgServer::Repos {
            repos: utils::list_repos(&repos_dir).await,
        })
        .await;

    let mut state = SessionState {
        audio_queue: audio::queue(),
        ..Default::default()
    };
    let http_client = Arc::new(match scraper::create_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to create HTTP client: {e}");
            return;
        }
    });

    let mut event_rx = event_rx;
    while let Some(event) = event_rx.recv().await {
        let (request_id, result) = match event {
            SessionEvent::Disconnected => break,
            SessionEvent::Client(msg) => {
                let request_id = msg.request_id();
                let ctx = Ctx {
                    tx: &server_tx,
                    events: &event_tx,
                    client: &http_client,
                    data_home: &home,
                    home: &repos_dir,
                    session_id: uid,
                };
                (request_id, handle_msg(&mut state, &ctx, *msg).await)
            }
            SessionEvent::Internal(event) => (
                None,
                handle_internal(&mut state, &server_tx, &event_tx, &repos_dir, &home, event).await,
            ),
        };
        if let Err(e) = result {
            tracing::error!("Message handling error: {e:#}");
            if let Some(id) = request_id {
                reply_error(&server_tx, id, &format!("{e:#}")).await;
            }
            notify(&server_tx, &format!("{e:#}"), "error").await;
        }
    }

    // Release wanted tracks before any asynchronous cleanup.
    drop(state.audio_queue.take());
    drop(event_rx);

    // WebSocket disconnected: stop work whose only consumer was this client. A running repo
    // sync is left to finish so it can't be interrupted halfway through a merge.
    for task in [
        state.search_task.take(),
        state.health_check_task.take(),
        state.similar_tracks_task.take().map(|(_, task)| task),
        state.youtube_playlist_task.take(),
        state.fixup_task.take(),
    ]
    .into_iter()
    .flatten()
    {
        task.abort();
    }
    recv_task.abort();
    moves_task.abort();
    playlist_changes_task.abort();
    repo_status_task.abort();
    for task in [downloads_task, tailscale_task, update_task]
        .into_iter()
        .flatten()
    {
        task.abort();
    }
    send_task.abort();
    // Drop only our SQLite handle. Closing the pool would also disable
    // outstanding writes such as URL imports and Spotify backfills.
    drop(state);
    tracing::info!("WS disconnected: {uid}");
}

async fn recv_loop(
    mut stream: futures::stream::SplitStream<WebSocket>,
    tx: mpsc::Sender<SessionEvent>,
) {
    while let Some(result) = stream.next().await {
        match result {
            Ok(Message::Text(text)) => {
                let message_type = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|value| value["type"].as_str().map(str::to_owned));
                tracing::debug!(
                    message_type = message_type.as_deref().unwrap_or("unknown"),
                    payload_bytes = text.len(),
                    "WebSocket message received"
                );
                match serde_json::from_str::<MsgClient>(&text) {
                    Ok(msg) => {
                        if tx.send(SessionEvent::Client(Box::new(msg))).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => tracing::warn!("Failed to decode client message: {e}"),
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            _ => {}
        }
    }
    // Other senders outlive the socket. Queue the disconnect behind all its messages.
    let _ = tx.send(SessionEvent::Disconnected).await;
}

async fn send_loop(
    mut rx: mpsc::Receiver<MsgServer>,
    mut sink: futures::stream::SplitSink<WebSocket, Message>,
) {
    let max_chunk = 100usize;
    let max_delay = Duration::from_millis(100);
    let mut buf: Vec<MsgServer> = Vec::new();

    loop {
        match tokio::time::timeout(max_delay, rx.recv()).await {
            Ok(Some(msg)) => {
                buf.push(msg);
                // Drain additional messages without blocking
                while buf.len() < max_chunk {
                    match rx.try_recv() {
                        Ok(m) => buf.push(m),
                        Err(_) => break,
                    }
                }
            }
            Ok(None) => break, // channel closed
            Err(_) => {}       // timeout — flush below if anything buffered
        }

        if !buf.is_empty() {
            match serde_json::to_string(&buf) {
                Ok(json) => {
                    tracing::debug!(
                        message_count = buf.len(),
                        payload_bytes = json.len(),
                        "WebSocket messages sent"
                    );
                    if sink.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
                Err(e) => tracing::error!("serialize error: {e}"),
            }
            buf.clear();
        }
    }
}

// ── Message dispatch ──────────────────────────────────────────────────────────

/// Everything a message handler needs besides the session state.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    tx: &'a mpsc::Sender<MsgServer>,
    /// The session's own event queue, for spawned tasks to post follow-ups.
    events: &'a mpsc::Sender<SessionEvent>,
    client: &'a Arc<wreq::Client>,
    /// Stereo's data dir (account sessions live here).
    data_home: &'a Path,
    /// The directory holding the git repos.
    home: &'a Path,
    /// Identifies this session in announcements to the others.
    session_id: uuid::Uuid,
}

/// Fails a request/reply message so the client's callback fires instead of waiting forever.
/// The reply describing the connected YouTube `session`.
fn youtube_session_msg(id: i64, session: Option<youtube::YouTubeSession>) -> MsgServer {
    let (browser, account) = session.map_or((None, None), |s| (Some(s.browser), s.account));
    MsgServer::YouTubeSession {
        id,
        browser,
        account,
    }
}

async fn reply_error(tx: &mpsc::Sender<MsgServer>, id: i64, message: &str) {
    let _ = tx
        .send(MsgServer::ErrorReply {
            id,
            message: message.to_string(),
        })
        .await;
}

/// A search message's result limit, which the protocol sends signed, within what a search
/// returns at most.
fn search_limit(limit: i64) -> usize {
    usize::try_from(limit).map_or(0, |limit| limit.min(scraper::SEARCH_MAX_LIMIT))
}

async fn notify(tx: &mpsc::Sender<MsgServer>, msg: &str, kind: &str) {
    let _ = tx
        .send(MsgServer::Notification {
            message: msg.to_string(),
            kind: kind.to_string(),
        })
        .await;
}

async fn update_collection_info(state: &mut SessionState, tx: &mpsc::Sender<MsgServer>) {
    state.refresh_count(&Default::default()).await;
    if let Some(col) = &state.collection {
        let _ = tx
            .send(MsgServer::CollectionInfo {
                id: None,
                collection: Some(col.clone()),
                error_message: None,
                path_completions: None,
            })
            .await;
    }
    send_collection_stats(state, tx).await;
}

async fn send_collection_stats(state: &SessionState, tx: &mpsc::Sender<MsgServer>) {
    if let Some(pool) = state.pool() {
        match db::get_collection_stats(pool).await {
            Ok(stats) => {
                let _ = tx
                    .send(MsgServer::CollectionStats {
                        top_artists_five_star: stats.top_artists_five_star,
                        top_artists_four_plus: stats.top_artists_four_plus,
                        top_labels_five_star: stats.top_labels_five_star,
                        top_labels_four_plus: stats.top_labels_four_plus,
                    })
                    .await;
            }
            Err(e) => tracing::warn!("Failed to compute collection stats: {e}"),
        }
    }
}

/// Merges two `ScoredName` lists into a deduplicated name list, preserving first-seen order.
/// The open collection's Beatport tracks, letting artist/label searches resolve Beatport ids
/// without Beatport's search. Empty without a collection; a failed read only costs that.
async fn known_bp_tracks(state: &SessionState) -> scraper::KnownBpTracks {
    let Some(pool) = state.pool() else {
        return Default::default();
    };
    match db::get_bp_credits(pool).await {
        Ok(tracks) => scraper::KnownBpTracks::new(tracks),
        Err(e) => {
            tracing::warn!("Reading the collection's Beatport tracks failed: {e}");
            Default::default()
        }
    }
}

async fn send_git_status(tx: &mpsc::Sender<MsgServer>, report: git::SyncReport) {
    let _ = tx
        .send(MsgServer::GitSyncStatus {
            state: report.state,
            message: report.message,
            retryable: report.retryable,
        })
        .await;
}

async fn lock_current_repo(state: &SessionState) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    match &state.repo {
        Some(repo) => Some(git::lock_repository(repo).await),
        None => None,
    }
}

/// Whether `collection`, a path from the client's view, is the open collection.
fn is_open_collection(state: &SessionState, collection: &str) -> bool {
    state
        .collection
        .as_ref()
        .is_some_and(|c| c.path == Path::new(collection))
}

fn sync_key(repo: &Path) -> PathBuf {
    std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf())
}

/// Commits and pushes `db_path`'s repo after `GIT_SYNC_DELAY`, coalescing with an already pending
/// sync of that repo. Changes that are still uncommitted if the server stops are picked up by the
/// startup sync (`git::recover_pending_repositories`).
async fn schedule_git_sync(tx: &mpsc::Sender<MsgServer>, repo: PathBuf, db_path: PathBuf) {
    if !db_path.starts_with(&repo) {
        return;
    }
    let key = sync_key(&repo);
    let newly_scheduled = {
        let mut scheduled = SCHEDULED_SYNCS.lock().expect("sync schedule poisoned");
        if scheduled.get(&key).is_some_and(|task| !task.is_finished()) {
            false
        } else {
            let task_key = key.clone();
            // Its status goes to every session with the repo, not just this one.
            let task = tokio::spawn(async move {
                tokio::time::sleep(GIT_SYNC_DELAY).await;
                // Before it no longer counts as scheduled: a selection in between, while the sync
                // waits for the repo lock, must not find the repo in step with unpushed changes.
                git::forget_in_step(&repo);
                SCHEDULED_SYNCS
                    .lock()
                    .expect("sync schedule poisoned")
                    .remove(&task_key);
                announce_repo_status(
                    &repo,
                    git::SyncReport {
                        state: crate::message::GitSyncState::Syncing,
                        message: "Saving collection changes".into(),
                        retryable: false,
                    },
                );
                let report = git::sync_repository(repo.clone(), Some(db_path), false, None).await;
                announce_repo_status(&repo, report);
            });
            scheduled.insert(key, task);
            true
        }
    };
    if newly_scheduled {
        send_git_status(tx, pending_sync_report()).await;
    }
}

/// The status of a repo whose changes wait for a scheduled sync.
fn pending_sync_report() -> git::SyncReport {
    git::SyncReport {
        state: crate::message::GitSyncState::LocalChanges,
        message: format!(
            "Changes will be synced within {} minutes",
            GIT_SYNC_DELAY.as_secs() / 60
        ),
        retryable: true,
    }
}

/// Whether a sync of `repo` is scheduled and not yet started.
fn sync_scheduled(repo: &Path) -> bool {
    SCHEDULED_SYNCS
        .lock()
        .expect("sync schedule poisoned")
        .get(&sync_key(repo))
        .is_some_and(|task| !task.is_finished())
}

/// Drops a pending debounced sync of `repo`, for callers about to sync it right away.
fn cancel_scheduled_sync(repo: &Path) {
    if let Some(task) = SCHEDULED_SYNCS
        .lock()
        .expect("sync schedule poisoned")
        .remove(&sync_key(repo))
    {
        task.abort();
    }
}

/// Schedules a sync for the open collection after it was written to.
async fn schedule_collection_sync(state: &SessionState, tx: &mpsc::Sender<MsgServer>) {
    if let (Some(col), Some(repo)) = (&state.collection, &state.repo) {
        schedule_git_sync(tx, repo.clone(), col.path.clone()).await;
    }
}

/// Whether an update sync this session started of its current repo is still running.
fn repo_sync_running(state: &SessionState) -> bool {
    state.repo_sync_task.as_ref().is_some_and(|(repo, task)| {
        state.repo.as_deref() == Some(repo.as_path()) && !task.is_finished()
    })
}

/// Makes `repo` the session's repo and syncs it, allowing upstream changes to be applied. Its
/// collections are sent once the sync is done (`RepoSynced`), and the client reopens one then.
async fn activate_repo(
    state: &mut SessionState,
    tx: &mpsc::Sender<MsgServer>,
    events: &mpsc::Sender<SessionEvent>,
    repo: PathBuf,
    resolution: Option<crate::message::GitConflictStrategy>,
    status: &str,
) {
    if let Some(old_pool) = state.pool.take() {
        old_pool.close().await;
    }
    state.collection = None;
    state.repo = Some(repo.clone());
    // The sync below commits pending changes anyway.
    cancel_scheduled_sync(&repo);
    // Taken before spawning so that a `SetCollection` can't open this repo's databases until the
    // sync (which may replace them) is done.
    let guard = git::lock_repository(&repo).await;
    let task = spawn_update_sync(tx, events, guard, repo.clone(), resolution, status);
    state.repo_sync_task = Some((repo, task));
}

/// Makes `repo` the session's repo without checking for upstream changes, if a sync found it in
/// step with its remote within `UPSTREAM_CHECK_REUSE`, and sends its collections straight away.
/// Returns false, changing nothing, if there was no such sync.
async fn reuse_repo(
    state: &mut SessionState,
    tx: &mpsc::Sender<MsgServer>,
    data_home: &Path,
    repo: &Path,
) -> bool {
    if git::in_step_since(repo, UPSTREAM_CHECK_REUSE).is_none() {
        return false;
    }
    // Waits out a sync that may be changing the working tree, e.g. another session's applying
    // upstream changes, and asks again: a sync under way clears the record until it's done.
    let _guard = git::lock_repository(repo).await;
    let Some(report) = git::in_step_since(repo, UPSTREAM_CHECK_REUSE) else {
        return false;
    };
    if let Some(old_pool) = state.pool.take() {
        old_pool.close().await;
    }
    state.collection = None;
    state.repo = Some(repo.to_path_buf());
    // Changes made since wait for a scheduled sync, whose outcome every session with the repo
    // hears (`RepoStatus`).
    let report = if sync_scheduled(repo) {
        pending_sync_report()
    } else {
        report
    };
    send_git_status(tx, report).await;
    // Under the lock, so that the list can't be from before a sync that is about to rename.
    send_repo_contents(tx, repo, data_home).await;
    true
}

/// What a client needs once its repo is ready: its collections, remote and playlists.
async fn send_repo_contents(tx: &mpsc::Sender<MsgServer>, repo: &Path, data_home: &Path) {
    let _ = tx
        .send(MsgServer::Collections {
            collections: utils::list_repo_collections(repo),
        })
        .await;
    let _ = tx
        .send(MsgServer::GitRemote {
            url: git::get_remote(repo).await,
        })
        .await;
    send_playlists(tx, repo, data_home).await;
}

/// Repo containing a collection file, if that file lives directly in a git repo.
fn collection_repo(path: &Path) -> Option<PathBuf> {
    path.parent()
        .filter(|parent| parent.join(".git").is_dir())
        .map(Path::to_path_buf)
}

/// A `PlaylistSync` message in `state`, without details.
fn sync_status(playlist_id: &str, service: Service, state: PlaylistSyncState) -> PlaylistSync {
    PlaylistSync {
        playlist_id: playlist_id.to_string(),
        service,
        state,
        current: None,
        total: None,
        matched: None,
        error: None,
    }
}

/// `repo`'s playlists as the client sees them.
async fn playlist_views(repo: &Path, data_home: &Path) -> anyhow::Result<Vec<PlaylistView>> {
    let list = playlists::load(repo).await?;
    let records = SyncRecords::all(data_home).await;
    Ok(list
        .into_iter()
        .map(|mut playlist| {
            let status = |service| {
                let target = playlist.target(service)?;
                let record = SyncRecords::lookup(&records, &playlist.id, service)
                    .filter(|r| r.remote_id == target.playlist_id);
                Some(PlaylistTargetStatus {
                    url: target
                        .playlist_id
                        .as_deref()
                        .and_then(|id| playlist_sync::remote_url(service, id)),
                    synced_at: record.and_then(|r| r.synced_at),
                    error: record.and_then(|r| r.error.clone()),
                })
            };
            let spotify_status = status(Service::Spotify);
            let youtube_status = status(Service::YouTube);
            playlist.collection = repo
                .join(&playlist.collection)
                .to_string_lossy()
                .into_owned();
            PlaylistView {
                playlist,
                spotify_status,
                youtube_status,
            }
        })
        .collect())
}

async fn send_playlists(tx: &mpsc::Sender<MsgServer>, repo: &Path, data_home: &Path) {
    let playlists = match playlist_views(repo, data_home).await {
        Ok(playlists) => playlists,
        Err(e) => {
            notify(tx, &format!("Could not read the playlists: {e:#}"), "error").await;
            vec![]
        }
    };
    let _ = tx.send(MsgServer::Playlists { playlists }).await;
}

/// Changes `repo`'s playlists with `f` under the repo lock, then schedules their sync and sends
/// them to every session. The caller must not hold the repo lock, and `repo` must be the
/// session's current repo.
async fn modify_playlists<T>(
    tx: &mpsc::Sender<MsgServer>,
    session_id: uuid::Uuid,
    data_home: &Path,
    repo: &Path,
    f: impl FnOnce(&mut Vec<Playlist>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let out = update_playlists_file(tx, session_id, repo, f).await?;
    send_playlists(tx, repo, data_home).await;
    Ok(out)
}

/// [`modify_playlists`] without sending the playlists to this session, for background tasks: the
/// session may have switched to another repo since, so they post `PlaylistsChanged` to it instead.
async fn update_playlists_file<T>(
    tx: &mpsc::Sender<MsgServer>,
    session_id: uuid::Uuid,
    repo: &Path,
    f: impl FnOnce(&mut Vec<Playlist>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let out = {
        let _guard = git::lock_repository(repo).await;
        let mut list = playlists::load(repo).await?;
        let out = f(&mut list)?;
        playlists::save(repo, &list).await?;
        out
    };
    schedule_git_sync(tx, repo.to_path_buf(), playlists::playlists_path(repo)).await;
    announce_playlists_changed(session_id, repo.to_path_buf());
    Ok(out)
}

/// Syncs set the remote playlist ids, which the client's copy of a target may not have yet, so a
/// target the client sends keeps the stored one's.
fn keep_remote(old: Option<&ExportTarget>, new: Option<ExportTarget>) -> Option<ExportTarget> {
    new.map(|target| ExportTarget {
        auto_sync: target.auto_sync,
        playlist_id: old.and_then(|old| old.playlist_id.clone()),
    })
}

/// Points the playlists of the collection `from` at its new name `to`, returning whether there
/// were any. The caller holds the repo lock.
async fn rename_playlist_collections(repo: &Path, from: &Path, to: &Path) -> anyhow::Result<bool> {
    let (Some(from), Some(to)) = (
        from.file_name().and_then(|n| n.to_str()),
        to.file_name().and_then(|n| n.to_str()),
    ) else {
        return Ok(false);
    };
    let mut list = playlists::load(repo).await?;
    let mut changed = false;
    for playlist in list.iter_mut().filter(|p| p.collection == from) {
        playlist.collection = to.to_string();
        playlist.updated_at = playlists::now_ms();
        changed = true;
    }
    if changed {
        playlists::save(repo, &list).await?;
    }
    Ok(changed)
}

async fn handle_internal(
    state: &mut SessionState,
    tx: &mpsc::Sender<MsgServer>,
    events: &mpsc::Sender<SessionEvent>,
    home: &Path,
    data_home: &Path,
    event: InternalEvent,
) -> anyhow::Result<()> {
    match event {
        InternalEvent::PlaylistsChanged { repo } => {
            if state.repo.as_deref() == Some(repo.as_path()) {
                send_playlists(tx, &repo, data_home).await;
            }
        }

        InternalEvent::CollectionMoved { from, to } => {
            if state.collection.as_ref().is_some_and(|c| c.path == from) {
                if let Some(pool) = state.pool.take() {
                    pool.close().await;
                }
                state.collection = None;
                if let Some(to) = to {
                    let _repo_guard = match collection_repo(&to) {
                        Some(repo) => Some(git::lock_repository(&repo).await),
                        None => None,
                    };
                    // Validated, so that a file that has since moved on again isn't recreated
                    // as an empty database.
                    if let Err(e) = state.set_collection(to, true).await {
                        tracing::warn!("Reopening a moved collection failed: {e:#}");
                    }
                }
                // Sent before the collection list, as in `RenameCollection`.
                let _ = tx
                    .send(MsgServer::CollectionInfo {
                        id: None,
                        collection: state.collection.clone(),
                        error_message: None,
                        path_completions: None,
                    })
                    .await;
                send_collection_stats(state, tx).await;
            }
            if let Some(repo) = state.repo.as_deref().filter(|r| from.parent() == Some(*r)) {
                let _ = tx
                    .send(MsgServer::Collections {
                        collections: utils::list_repo_collections(repo),
                    })
                    .await;
            }
        }

        InternalEvent::RepoSynced { repo, report } => {
            // The session may have selected another repo since, whose status this isn't.
            if state.repo.as_deref() == Some(repo.as_path()) {
                send_git_status(tx, report).await;
                send_repo_contents(tx, &repo, data_home).await;
            }
        }

        InternalEvent::RepoStatus { repo, report } => {
            if state.repo.as_deref().is_some_and(|r| sync_key(r) == repo) {
                send_git_status(tx, report).await;
            }
        }

        InternalEvent::CloneFinished { id, repo } => {
            let path = repo.as_ref().map(|r| r.to_string_lossy().to_string());
            if let Some(repo) = repo {
                // Sent before `Repos` so the client adopts the new repo before it re-selects one
                // from the updated repo list.
                let _ = tx.send(MsgServer::CloneRepoReply { id, path }).await;
                let _ = tx
                    .send(MsgServer::Repos {
                        repos: utils::list_repos(home).await,
                    })
                    .await;
                // A reused clone may be behind its remote.
                activate_repo(
                    state,
                    tx,
                    events,
                    repo,
                    None,
                    "Checking for upstream changes",
                )
                .await;
            } else {
                let _ = tx.send(MsgServer::CloneRepoReply { id, path: None }).await;
            }
        }

        InternalEvent::ImportFinished { collection } => {
            if state
                .collection
                .as_ref()
                .is_some_and(|c| c.path == collection)
            {
                update_collection_info(state, tx).await;
            }
        }
    }
    Ok(())
}

async fn handle_msg(state: &mut SessionState, ctx: &Ctx<'_>, msg: MsgClient) -> anyhow::Result<()> {
    let Ctx {
        tx,
        events,
        client,
        data_home,
        home,
        session_id,
    } = *ctx;
    match msg {
        MsgClient::Heartbeat { timestamp } => {
            let _ = tx.send(MsgServer::Heartbeat { timestamp }).await;
        }

        MsgClient::RunHealthCheck { id } => {
            // A new request replaces a check still running. The client only sends one after
            // its previous one ended for it (replied, or it gave up waiting), so the old run's
            // reply would go to no one; refusing instead would block "Run again" until it ends.
            if let Some(task) = state.health_check_task.take() {
                task.abort();
            }
            let client = Arc::clone(client);
            let tx = tx.clone();
            state.health_check_task = Some(tokio::spawn(async move {
                let checks = health::run(&client, |checks| {
                    let tx = tx.clone();
                    async move {
                        let _ = tx
                            .send(MsgServer::HealthCheckProgress {
                                id,
                                partial: true,
                                checks,
                            })
                            .await;
                    }
                })
                .await;
                let _ = tx
                    .send(MsgServer::HealthCheck {
                        id,
                        checked_at: chrono::Utc::now().to_rfc3339(),
                        checks,
                    })
                    .await;
            }));
        }

        MsgClient::SetRepo { path, resume } => {
            let repo_path = std::path::PathBuf::from(&path);
            if !repo_path.is_dir() || !repo_path.starts_with(home) {
                notify(tx, "Invalid repo path", "error").await;
                return Ok(());
            }
            // Don't stack another update sync on one still running for the same repo (e.g. a
            // client re-sending its selection after a reconnect).
            if state.repo.as_deref() == Some(repo_path.as_path()) && repo_sync_running(state) {
                return Ok(());
            }
            // A page resuming after a lost connection (e.g. a phone's locked screen) needn't wait
            // for another check of a repo a sync found in step moments ago. One that's opened,
            // or switches repos, gets the latest.
            if resume && reuse_repo(state, tx, data_home, &repo_path).await {
                return Ok(());
            }
            activate_repo(
                state,
                tx,
                events,
                repo_path,
                None,
                "Checking for upstream changes",
            )
            .await;
        }

        MsgClient::CloneRepo { id, url } => {
            let repo_name = git::repo_name_from_url(&url);
            let repo_path = home.join(&repo_name);
            let tx = tx.clone();
            let events = events.clone();
            tokio::spawn(async move {
                let repo = clone_or_reuse_repo(&tx, &url, &repo_name, repo_path).await;
                let _ = events
                    .send(SessionEvent::Internal(InternalEvent::CloneFinished {
                        id,
                        repo,
                    }))
                    .await;
            });
        }

        MsgClient::ListRepos => {
            let _ = tx
                .send(MsgServer::Repos {
                    repos: utils::list_repos(home).await,
                })
                .await;
        }

        MsgClient::ListCollections => {
            if let Some(repo) = &state.repo {
                let _ = tx
                    .send(MsgServer::Collections {
                        collections: utils::list_repo_collections(repo),
                    })
                    .await;
            }
        }

        MsgClient::ValidateTrack { id, track } => {
            let is_valid = serde_json::from_value::<Track>(track).is_ok();
            let _ = tx
                .send(MsgServer::ValidateTrackReply { id, is_valid })
                .await;
        }

        MsgClient::CheckSpotifyId { id, sp_id } => {
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                let exists = spotify::track_exists(&client, &sp_id).await.unwrap_or(true);
                let _ = tx
                    .send(MsgServer::CheckSpotifyIdReply { id, sp_id, exists })
                    .await;
            });
        }

        MsgClient::GetGitRemote => {
            let git_dir = state.repo.as_deref().unwrap_or(home);
            let _ = tx
                .send(MsgServer::GitRemote {
                    url: git::get_remote(git_dir).await,
                })
                .await;
        }

        MsgClient::SetGitRemote { id, repo, url } => {
            let repo_path = std::path::PathBuf::from(&repo);
            // Only a repo the client can pick (a git repo in the home dir), not the session's.
            if !utils::list_repos(home)
                .await
                .iter()
                .any(|r| r.path == repo_path)
            {
                anyhow::bail!("Failed to set git remote: no repository at {repo}");
            }
            git::set_remote(&repo_path, url.as_deref())
                .await
                .context("Failed to set git remote")?;
            let remote = git::get_remote(&repo_path).await;
            let _ = tx
                .send(MsgServer::SetGitRemoteReply {
                    id,
                    url: remote.clone(),
                })
                .await;
            let _ = tx
                .send(MsgServer::Repos {
                    repos: utils::list_repos(home).await,
                })
                .await;
            if state.repo.as_deref() != Some(repo_path.as_path()) {
                // Not this session's repo: sync it without reporting it as the active one's.
                tokio::spawn(async move {
                    let report = git::sync_repository(repo_path.clone(), None, false, None).await;
                    tracing::info!(
                        "Synced {} with its new remote: {}",
                        repo_path.display(),
                        report.message
                    );
                });
                return Ok(());
            }
            let _ = tx.send(MsgServer::GitRemote { url: remote }).await;
            if repo_sync_running(state) {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let report = git::sync_repository(repo_path, None, false, None).await;
                    send_git_status(&tx, report).await;
                });
            } else {
                // Pull in whatever the new remote already has.
                activate_repo(
                    state,
                    tx,
                    events,
                    repo_path,
                    None,
                    "Synchronizing with the new remote",
                )
                .await;
            }
        }

        sync_msg @ (MsgClient::RetryGitSync | MsgClient::ResolveGitConflict { .. }) => {
            let Some(repo) = state.repo.clone() else {
                notify(tx, "No repo selected", "error").await;
                return Ok(());
            };
            if repo_sync_running(state) {
                notify(tx, "Repository sync already in progress", "info").await;
                return Ok(());
            }
            let resolution = match sync_msg {
                MsgClient::ResolveGitConflict { strategy } => Some(strategy),
                _ => None,
            };
            activate_repo(
                state,
                tx,
                events,
                repo,
                resolution,
                "Synchronizing repository",
            )
            .await;
        }

        MsgClient::GetSpotifySession { id } => {
            let connected = spotify::SpotifySession::load(data_home).await.is_some();
            let _ = tx.send(MsgServer::SpotifySession { id, connected }).await;
        }

        MsgClient::SetSpotifySession { id, cookie } => {
            let result = match &cookie {
                Some(cookie) => spotify::SpotifySession::save(data_home, cookie).await,
                None => spotify::SpotifySession::clear(data_home).await,
            };
            match result {
                Ok(()) => {
                    let _ = tx
                        .send(MsgServer::SpotifySession {
                            id,
                            connected: cookie.is_some(),
                        })
                        .await;
                }
                Err(e) => notify(tx, &format!("Failed to set Spotify session: {e}"), "error").await,
            }
        }

        MsgClient::GetBeatportSession { id } => {
            let browser = beatport::connected_browser().await;
            let _ = tx.send(MsgServer::BeatportSession { id, browser }).await;
        }

        MsgClient::ConnectBeatportSession { id, user_agent } => {
            // Reading the browser's cookie store can block on an OS keychain prompt.
            let tx = tx.clone();
            let client = client.clone();
            let data_home = data_home.to_path_buf();
            tokio::spawn(async move {
                match beatport::connect(&client, &data_home, user_agent).await {
                    Ok(browser) => {
                        let _ = tx.send(MsgServer::BeatportSession { id, browser }).await;
                    }
                    Err(e) => {
                        let message = format!("Could not connect Beatport: {e}");
                        notify(&tx, &message, "error").await;
                        reply_error(&tx, id, &message).await;
                    }
                }
            });
        }

        MsgClient::DisconnectBeatportSession { id } => {
            beatport::disconnect(data_home).await?;
            let _ = tx
                .send(MsgServer::BeatportSession { id, browser: None })
                .await;
        }

        MsgClient::DetectSpotifySession { id } => {
            let tx = tx.clone();
            let data_home = data_home.to_path_buf();
            tokio::spawn(async move {
                match spotify::detect_session().await {
                    Ok(session) => {
                        match spotify::SpotifySession::save(&data_home, &session.cookie).await {
                            Ok(()) => {
                                let _ = tx
                                    .send(MsgServer::SpotifySession {
                                        id,
                                        connected: true,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                notify(
                                    &tx,
                                    &format!("Failed to save Spotify session: {e}"),
                                    "error",
                                )
                                .await
                            }
                        }
                    }
                    Err(e) => {
                        notify(
                            &tx,
                            &format!("Could not auto-detect Spotify session: {e}"),
                            "error",
                        )
                        .await
                    }
                }
            });
        }

        MsgClient::GetSpotifyPlaylistInfo { id, url } => {
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                let name = async {
                    let playlist_id = spotify::parse_playlist_id(&url)
                        .context("not a valid Spotify playlist link")?;
                    spotify::playlist_info(&client, &playlist_id)
                        .await
                        .map(|info| info.name)
                }
                .await
                .ok();
                let _ = tx.send(MsgServer::SpotifyPlaylistInfo { id, name }).await;
            });
        }

        MsgClient::LookupYouTubeVideo {
            id,
            input,
            collection,
        } => {
            let yt_id = match scraper::youtube_import_id(&input) {
                Ok(id) => id,
                Err(message) => {
                    reply_error(tx, id, message).await;
                    return Ok(());
                }
            };
            let Some(pool) = state
                .pool()
                .filter(|_| is_open_collection(state, &collection))
            else {
                reply_error(tx, id, "The collection is no longer open.").await;
                return Ok(());
            };
            if db::track_exists(pool, &yt_id).await? {
                reply_error(tx, id, "This video is already in the collection.").await;
                return Ok(());
            }
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                match scraper::lookup_youtube_video(client, yt_id).await {
                    Ok((track, title, channel)) => {
                        let _ = tx
                            .send(MsgServer::YouTubeVideoInfo {
                                id,
                                title,
                                channel,
                                track,
                            })
                            .await;
                    }
                    Err(error) => {
                        tracing::warn!("YouTube video lookup failed: {error:#}");
                        reply_error(
                            &tx,
                            id,
                            "Could not load this YouTube video. Check the URL or ID and try again.",
                        )
                        .await;
                    }
                }
            });
        }

        MsgClient::GetYouTubePlaylist { id, url } => {
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                match scraper::yt_import_playlist(&client, &url).await {
                    Ok(playlist) => {
                        let _ = tx
                            .send(MsgServer::YouTubePlaylistInfo {
                                id,
                                name: Some(playlist.name),
                                tracks: playlist.tracks,
                                error_message: None,
                            })
                            .await;
                    }
                    Err(error) => {
                        let _ = tx
                            .send(MsgServer::YouTubePlaylistInfo {
                                id,
                                name: None,
                                tracks: Vec::new(),
                                error_message: Some(error.to_string()),
                            })
                            .await;
                    }
                }
            });
        }

        MsgClient::SearchYouTubeVideos { id, query } => {
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                match scraper::yt_find_videos(&client, &query).await {
                    Ok(videos) => {
                        let _ = tx.send(MsgServer::YouTubeVideos { id, videos }).await;
                    }
                    Err(error) => {
                        reply_error(&tx, id, &format!("YouTube search failed: {error:#}")).await;
                    }
                }
            });
        }

        MsgClient::DeleteTracks { ids, collection } => {
            // The ids were chosen in the client's view of a collection, which may since have been
            // switched; deleting them from another collection could remove the wrong tracks.
            if !is_open_collection(state, &collection) {
                notify(
                    tx,
                    &format!(
                        "Delete failed: {} is no longer the open collection",
                        utils::collection_label(&collection)
                    ),
                    "error",
                )
                .await;
                return Ok(());
            }
            let _repo_guard = lock_current_repo(state).await;
            if let Some(pool) = state.pool() {
                let deleted = db::delete_tracks(pool, &ids).await?;
                let _ = tx.send(MsgServer::ReloadTracks {}).await;
                update_collection_info(state, tx).await;
                if deleted > 0 {
                    schedule_collection_sync(state, tx).await;
                }
            }
        }

        MsgClient::ExportTracksToCollection {
            tracks,
            collection,
            source_collection,
        } => {
            if !tracks.is_empty() {
                let path = std::path::PathBuf::from(&collection);
                // A move deletes the tracks from the currently open collection once they're
                // safely in the target, so refuse anything that isn't a move out of the open
                // collection into a different one — otherwise "already present" tracks would be
                // deleted from their only copy.
                if let Some(source) = source_collection.as_deref() {
                    let is_open = state
                        .collection
                        .as_ref()
                        .is_some_and(|c| c.path == std::path::Path::new(source));
                    if !is_open || std::path::Path::new(source) == path {
                        notify(
                            tx,
                            &format!(
                                "Move failed: can only move from the open collection to a different one ({})",
                                utils::collection_label(source)
                            ),
                            "error",
                        )
                        .await;
                        return Ok(());
                    }
                }
                let target_repo = collection_repo(&path);
                let target_guard = match &target_repo {
                    Some(repo) => Some(git::lock_repository(repo).await),
                    None => None,
                };
                if db::validate_db_schema(&path).await {
                    let export_pool = db::open_pool(&path).await?;

                    let mut new_tracks = Vec::new();
                    let mut already_present = Vec::new();
                    for track in &tracks {
                        match db::track_exists(&export_pool, &track.yt_id).await {
                            Ok(true) => already_present.push(track.display_name()),
                            Ok(false) => new_tracks.push(track.clone()),
                            Err(e) => {
                                notify(tx, &format!("Export failed: {e}"), "error").await;
                                export_pool.close().await;
                                return Ok(());
                            }
                        }
                    }

                    if !new_tracks.is_empty() {
                        if let Err(e) = db::insert_tracks(&export_pool, &new_tracks, true).await {
                            notify(tx, &format!("Export failed: {e}"), "error").await;
                            export_pool.close().await;
                            return Ok(());
                        }
                    }
                    export_pool.close().await;
                    drop(target_guard);
                    if let Some(repo) = target_repo {
                        if !new_tracks.is_empty() {
                            schedule_git_sync(tx, repo, path.clone()).await;
                        }
                    }

                    if source_collection.is_some() {
                        let ids: Vec<String> = tracks.iter().map(|t| t.yt_id.clone()).collect();
                        let _repo_guard = lock_current_repo(state).await;
                        if let Some(pool) = state.pool() {
                            if let Err(e) = db::delete_tracks(pool, &ids).await {
                                notify(
                                    tx,
                                    &format!(
                                        "Copied to {} but failed to remove from the source collection: {e}",
                                        utils::collection_label(&collection)
                                    ),
                                    "error",
                                )
                                .await;
                                return Ok(());
                            }
                            let _ = tx.send(MsgServer::ReloadTracks {}).await;
                            update_collection_info(state, tx).await;
                            schedule_collection_sync(state, tx).await;
                        }
                    }

                    let target_label = utils::collection_label(&collection);
                    let source_label = source_collection.as_deref().map(utils::collection_label);
                    let verb = if source_label.is_some() {
                        "Moved"
                    } else {
                        "Copied"
                    };

                    let mut parts = Vec::new();
                    if !new_tracks.is_empty() {
                        let names = new_tracks
                            .iter()
                            .map(Track::display_name)
                            .collect::<Vec<_>>()
                            .join(", ");
                        parts.push(match source_label {
                            Some(src) => format!("{verb} {names} from {src} to {target_label}"),
                            None => format!("{verb} {names} to {target_label}"),
                        });
                    }
                    if !already_present.is_empty() {
                        let names = already_present.join(", ");
                        parts.push(match source_label {
                            Some(src) => format!(
                                "{names} already in {target_label}, kept existing copy there and removed from {src}"
                            ),
                            None => format!("{names} already in {target_label}, skipped"),
                        });
                    }
                    notify(tx, &parts.join(". "), "info").await;
                } else {
                    notify(
                        tx,
                        &format!("Export failed: {collection} is not a valid collection"),
                        "error",
                    )
                    .await;
                }
            }
        }

        MsgClient::CreateSpotifyPlaylist {
            id,
            name,
            tracks,
            existing_playlist,
        } => {
            let Some(session) = spotify::SpotifySession::load(data_home).await else {
                let _ = tx
                    .send(MsgServer::SpotifyPlaylist {
                        id,
                        url: None,
                        matched: 0,
                        total: tracks.len() as i64,
                        error_message: Some("Connect a Spotify account first".into()),
                    })
                    .await;
                return Ok(());
            };
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                let total = tracks.len() as i64;
                let checked = Arc::new(AtomicI64::new(0));
                let matched_count = Arc::new(AtomicI64::new(0));
                let matches: Vec<Option<String>> = futures::stream::iter(tracks)
                    .map(|t| {
                        let client = Arc::clone(&client);
                        let tx = tx.clone();
                        let checked = Arc::clone(&checked);
                        let matched_count = Arc::clone(&matched_count);
                        async move {
                            let uri = if let Some(sp_id) = t.sp_id {
                                Some(format!("spotify:track:{sp_id}"))
                            } else {
                                match spotify::match_track(&client, &t.artist, &t.title, None).await
                                {
                                    Ok(found) => found.map(|sp| sp.uri),
                                    Err(e) => {
                                        tracing::warn!(
                                            "Spotify match failed for {} - {}: {e}",
                                            t.artist,
                                            t.title
                                        );
                                        None
                                    }
                                }
                            };
                            if uri.is_some() {
                                matched_count.fetch_add(1, Ordering::Relaxed);
                            }
                            let checked_n = checked.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = tx
                                .send(MsgServer::SpotifyPlaylistProgress {
                                    id,
                                    checked: checked_n,
                                    matched: matched_count.load(Ordering::Relaxed),
                                    total,
                                })
                                .await;
                            uri
                        }
                    })
                    .buffer_unordered(5)
                    .collect()
                    .await;
                let uris: Vec<String> = matches.into_iter().flatten().collect();
                let matched = uris.len() as i64;

                let result: anyhow::Result<String> = async {
                    let playlist_uri = match &existing_playlist {
                        Some(existing) => {
                            let playlist_id = spotify::parse_playlist_id(existing)
                                .context("not a valid Spotify playlist link")?;
                            let playlist_uri = format!("spotify:playlist:{playlist_id}");
                            spotify::clear_playlist(&client, &session, &playlist_uri).await?;
                            playlist_uri
                        }
                        None => spotify::create_playlist(&client, &session, &name).await?,
                    };
                    spotify::add_tracks(&client, &session, &playlist_uri, &uris).await?;
                    spotify::playlist_url(&playlist_uri).context("malformed playlist uri")
                }
                .await;

                match result {
                    Ok(url) => {
                        let _ = tx
                            .send(MsgServer::SpotifyPlaylist {
                                id,
                                url: Some(url),
                                matched,
                                total,
                                error_message: None,
                            })
                            .await;
                    }
                    Err(e) => {
                        let _ = tx
                            .send(MsgServer::SpotifyPlaylist {
                                id,
                                url: None,
                                matched,
                                total,
                                error_message: Some(format!(
                                    "Failed to create Spotify playlist: {e}"
                                )),
                            })
                            .await;
                    }
                }
            });
        }

        MsgClient::BackfillSpotifyIds { id } => {
            let (Some(pool), Some(col)) = (state.pool.clone(), state.collection.clone()) else {
                let _ = tx
                    .send(MsgServer::SpotifyBackfillComplete {
                        id,
                        matched: 0,
                        total: 0,
                        error_message: Some("No collection open".into()),
                    })
                    .await;
                return Ok(());
            };
            let repo = state.repo.clone();
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                let tracks = match db::get_tracks_missing_sp_id(&pool).await {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = tx
                            .send(MsgServer::SpotifyBackfillComplete {
                                id,
                                matched: 0,
                                total: 0,
                                error_message: Some(format!("Spotify backfill failed: {e}")),
                            })
                            .await;
                        return;
                    }
                };
                let total = tracks.len() as i64;
                let checked = Arc::new(AtomicI64::new(0));
                let matched = Arc::new(AtomicI64::new(0));

                futures::stream::iter(tracks)
                    .for_each_concurrent(5, |track| {
                        let client = Arc::clone(&client);
                        let pool = pool.clone();
                        let tx = tx.clone();
                        let checked = Arc::clone(&checked);
                        let matched = Arc::clone(&matched);
                        let write_repo = repo.clone();
                        async move {
                            let artist = track.artists.join(", ");
                            match spotify::match_track(
                                &client,
                                &artist,
                                &track.title,
                                track.mix_name.as_deref(),
                            )
                            .await
                            {
                                Ok(Some(sp)) => {
                                    let _repo_guard = match &write_repo {
                                        Some(repo) => Some(git::lock_repository(repo).await),
                                        None => None,
                                    };
                                    if let Err(e) =
                                        db::update_sp_id(&pool, &track.yt_id, sp.id()).await
                                    {
                                        tracing::warn!(
                                            "Failed to persist sp_id for {}: {e}",
                                            track.yt_id
                                        );
                                    } else {
                                        matched.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => tracing::warn!(
                                    "Spotify match failed for {}: {e}",
                                    track.display_name()
                                ),
                            }
                            let checked_n = checked.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = tx
                                .send(MsgServer::SpotifyBackfillProgress {
                                    id,
                                    checked: checked_n,
                                    matched: matched.load(Ordering::Relaxed),
                                    total,
                                })
                                .await;
                        }
                    })
                    .await;

                let matched_n = matched.load(Ordering::Relaxed);
                if matched_n > 0 {
                    let _ = tx.send(MsgServer::ReloadTracks {}).await;
                    if let Some(repo) = repo {
                        schedule_git_sync(&tx, repo, col.path).await;
                    }
                }
                let _ = tx
                    .send(MsgServer::SpotifyBackfillComplete {
                        id,
                        matched: matched_n,
                        total,
                        error_message: None,
                    })
                    .await;
            });
        }

        MsgClient::GetYouTubeSession { id } => {
            let session = youtube::YouTubeSession::load(data_home).await;
            let _ = tx.send(youtube_session_msg(id, session)).await;
        }

        MsgClient::ConnectYouTubeSession {
            id,
            user_agent,
            login,
        } => {
            // Reading the browser's cookie store can block on an OS keychain prompt.
            let tx = tx.clone();
            let client = client.clone();
            let data_home = data_home.to_path_buf();
            tokio::spawn(async move {
                match youtube::connect(&client, &data_home, user_agent, login).await {
                    Ok(youtube::Connected::Session(session)) => {
                        let _ = tx.send(youtube_session_msg(id, session)).await;
                    }
                    Ok(youtube::Connected::Choose(logins)) => {
                        let _ = tx.send(MsgServer::YouTubeLogins { id, logins }).await;
                    }
                    Err(e) => {
                        let message = format!("Could not connect YouTube: {e}");
                        notify(&tx, &message, "error").await;
                        reply_error(&tx, id, &message).await;
                    }
                }
            });
        }

        MsgClient::DisconnectYouTubeSession { id } => {
            youtube::disconnect(data_home).await?;
            let _ = tx.send(youtube_session_msg(id, None)).await;
        }

        MsgClient::CreateYouTubePlaylist { id, name, yt_ids } => {
            if let Some(task) = state.youtube_playlist_task.take() {
                task.abort();
            }
            let client = Arc::clone(client);
            let tx = tx.clone();
            let data_home = data_home.to_path_buf();
            let handle = tokio::spawn(async move {
                let total = yt_ids.len() as i64;
                let result: anyhow::Result<String> = async {
                    // Reads the login from the browser now, so it may wait on a keychain prompt.
                    let api = youtube::Api::connected(&client, &data_home).await?;
                    let mut batches = yt_ids.chunks(youtube::BATCH_SIZE);
                    let first = batches.next().unwrap_or_default();
                    let playlist_id = api.create_playlist(&name, first).await?;
                    let mut done = first.len() as i64;
                    let progress =
                        |current| MsgServer::YouTubePlaylistProgress { id, current, total };
                    let _ = tx.send(progress(done)).await;
                    for batch in batches {
                        api.add_videos(&playlist_id, batch).await?;
                        done += batch.len() as i64;
                        let _ = tx.send(progress(done)).await;
                    }
                    Ok(youtube::playlist_url(&playlist_id))
                }
                .await;

                let (url, error_message) = match result {
                    Ok(url) => (Some(url), None),
                    Err(e) => (
                        None,
                        Some(format!("Failed to create YouTube playlist: {e:#}")),
                    ),
                };
                let _ = tx
                    .send(MsgServer::YouTubePlaylist {
                        id,
                        url,
                        error_message,
                    })
                    .await;
            });
            state.youtube_playlist_task = Some(handle);
        }

        MsgClient::ListPlaylists => {
            if let Some(repo) = &state.repo {
                send_playlists(tx, repo, data_home).await;
            }
        }

        MsgClient::SavePlaylist {
            id,
            playlist: input,
        } => {
            let repo = state.repo.clone().context("No repo selected")?;
            let name = input.name.trim().to_string();
            anyhow::ensure!(!name.is_empty(), "A playlist needs a name");
            let collection = playlists::collection_name(&repo, &input.collection)
                .context("Not a collection of this repo")?;
            let playlist_id = modify_playlists(tx, session_id, data_home, &repo, |list| {
                let playlist_id = uuid::Uuid::new_v4().to_string();
                list.push(Playlist {
                    id: playlist_id.clone(),
                    name,
                    collection,
                    filter_model: input.filter_model,
                    sort_model: input.sort_model,
                    limit: input.limit.filter(|n| *n > 0),
                    spotify: keep_remote(None, input.spotify),
                    youtube: keep_remote(None, input.youtube),
                    updated_at: playlists::now_ms(),
                });
                Ok(playlist_id)
            })
            .await?;
            let _ = tx
                .send(MsgServer::SavePlaylistReply { id, playlist_id })
                .await;
        }

        MsgClient::EditPlaylist { playlist_id, edit } => {
            let repo = state.repo.clone().context("No repo selected")?;
            // Validated before taking the lock.
            let edit = match edit {
                PlaylistEdit::Rename { name } => {
                    let name = name.trim().to_string();
                    anyhow::ensure!(!name.is_empty(), "A playlist needs a name");
                    PlaylistEdit::Rename { name }
                }
                PlaylistEdit::SetView {
                    collection,
                    filter_model,
                    sort_model,
                } => PlaylistEdit::SetView {
                    collection: playlists::collection_name(&repo, &collection)
                        .context("Not a collection of this repo")?,
                    filter_model,
                    sort_model,
                },
                edit => edit,
            };
            modify_playlists(tx, session_id, data_home, &repo, |list| {
                let playlist = list
                    .iter_mut()
                    .find(|p| p.id == playlist_id)
                    .context("That playlist was deleted")?;
                match edit {
                    PlaylistEdit::Rename { name } => playlist.name = name,
                    PlaylistEdit::SetLimit { limit } => playlist.limit = limit.filter(|n| *n > 0),
                    PlaylistEdit::SetView {
                        collection,
                        filter_model,
                        sort_model,
                    } => {
                        playlist.collection = collection;
                        playlist.filter_model = filter_model;
                        playlist.sort_model = sort_model;
                    }
                    PlaylistEdit::SetExport { service, target } => {
                        let target = keep_remote(playlist.target(service), target);
                        match service {
                            Service::Spotify => playlist.spotify = target,
                            Service::YouTube => playlist.youtube = target,
                        }
                    }
                }
                playlist.updated_at = playlists::now_ms();
                Ok(())
            })
            .await?;
        }

        MsgClient::DeletePlaylist { playlist_id } => {
            let repo = state.repo.clone().context("No repo selected")?;
            modify_playlists(tx, session_id, data_home, &repo, |list| {
                list.retain(|p| p.id != playlist_id);
                Ok(())
            })
            .await?;
            if let Err(e) = SyncRecords::remove(data_home, &playlist_id).await {
                tracing::warn!("Could not forget the sync state of a deleted playlist: {e:#}");
            }
        }

        MsgClient::UnlinkPlaylist {
            playlist_id,
            service,
        } => {
            let repo = state.repo.clone().context("No repo selected")?;
            modify_playlists(tx, session_id, data_home, &repo, |list| {
                let playlist = list
                    .iter_mut()
                    .find(|p| p.id == playlist_id)
                    .context("That playlist was deleted")?;
                playlist
                    .target_mut(service)
                    .context("That playlist isn't exported there")?
                    .playlist_id = None;
                // An edit like any other, so that a merge with an older edit keeps it.
                playlist.updated_at = playlists::now_ms();
                Ok(())
            })
            .await?;
        }

        MsgClient::SyncPlaylist {
            playlist_id,
            service,
            force,
        } => {
            let repo = state.repo.clone().context("No repo selected")?;
            let playlist = playlists::load(&repo)
                .await?
                .into_iter()
                .find(|p| p.id == playlist_id)
                .context("That playlist doesn't exist anymore")?;
            let status = |state| sync_status(&playlist.id, service, state);
            let Some(in_flight) = InFlight::start(&playlist.id, service) else {
                let _ = tx
                    .send(MsgServer::PlaylistSync(status(PlaylistSyncState::Busy)))
                    .await;
                return Ok(());
            };
            let client = Arc::clone(client);
            let tx = tx.clone();
            let events = events.clone();
            let data_home = data_home.to_path_buf();
            // The session may switch to another repo while this runs, so it only touches the
            // session through `PlaylistsChanged`, which checks that the repo is still current.
            tokio::spawn(async move {
                let _in_flight = in_flight;
                let status = |state| sync_status(&playlist.id, service, state);
                let _ = tx
                    .send(MsgServer::PlaylistSync(status(PlaylistSyncState::Running)))
                    .await;
                let progress = |current, total| {
                    let _ = tx.try_send(MsgServer::PlaylistSync(PlaylistSync {
                        current: Some(current),
                        total: Some(total),
                        ..status(PlaylistSyncState::Running)
                    }));
                };
                // Saved in the playlist right away, so that the next attempt reuses it if the
                // upload fails.
                let on_created = async |remote_id: String| {
                    let saved = update_playlists_file(&tx, session_id, &repo, |list| {
                        if let Some(target) = list
                            .iter_mut()
                            .find(|p| p.id == playlist.id)
                            .and_then(|p| p.target_mut(service))
                        {
                            target.playlist_id.get_or_insert(remote_id);
                        }
                        Ok(())
                    })
                    .await;
                    if let Err(e) = saved {
                        tracing::error!("Could not save the new remote playlist: {e:#}");
                    }
                };
                let result = playlist_sync::run(
                    &client, &data_home, &repo, &playlist, service, force, progress, on_created,
                )
                .await;
                let schedule_sp_ids_sync = async |written: bool| {
                    if written {
                        schedule_git_sync(&tx, repo.clone(), repo.join(&playlist.collection)).await;
                    }
                };
                let msg = match result {
                    Ok(Outcome::Synced {
                        sp_ids_written,
                        matched,
                        total,
                    }) => {
                        schedule_sp_ids_sync(sp_ids_written).await;
                        PlaylistSync {
                            matched: Some(matched),
                            total: Some(total),
                            ..status(PlaylistSyncState::Synced)
                        }
                    }
                    Ok(Outcome::LookupFailed {
                        sp_ids_written,
                        error,
                    }) => {
                        schedule_sp_ids_sync(sp_ids_written).await;
                        PlaylistSync {
                            error: Some(error),
                            ..status(PlaylistSyncState::Failed)
                        }
                    }
                    Ok(Outcome::Unchanged) => status(PlaylistSyncState::Unchanged),
                    Ok(Outcome::Throttled) => status(PlaylistSyncState::Throttled),
                    Err(e) => PlaylistSync {
                        error: Some(format!("{e:#}")),
                        ..status(PlaylistSyncState::Failed)
                    },
                };
                let throttled = msg.state == PlaylistSyncState::Throttled;
                let _ = tx.send(MsgServer::PlaylistSync(msg)).await;
                // With the new sync time and error from the sync records, and any new remote
                // playlist.
                if !throttled {
                    let event = InternalEvent::PlaylistsChanged { repo };
                    let _ = events.send(SessionEvent::Internal(event)).await;
                }
            });
        }

        MsgClient::CancelYouTubePlaylist { id } => {
            if let Some(task) = state.youtube_playlist_task.take() {
                task.abort();
            }
            let _ = tx
                .send(MsgServer::YouTubePlaylist {
                    id,
                    url: None,
                    error_message: None,
                })
                .await;
        }

        MsgClient::CreateYtAnonPlaylist { id, yt_ids } => {
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                match scraper::yt_create_anon_playlist(&client, &yt_ids).await {
                    Ok(url) => {
                        let _ = tx.send(MsgServer::YtAnonPlaylist { id, url }).await;
                    }
                    Err(e) => {
                        let message = format!("Failed to create playlist: {e}");
                        reply_error(&tx, id, &message).await;
                        notify(&tx, &message, "error").await;
                    }
                }
            });
        }

        MsgClient::UpdateTrack { old, new } => {
            let _repo_guard = lock_current_repo(state).await;
            if let Some(pool) = state.pool() {
                db::update_track_metadata(pool, &old.yt_id, &new).await?;
                update_collection_info(state, tx).await;
                schedule_collection_sync(state, tx).await;
            }
        }

        MsgClient::SetAudioQueue { yt_ids } => {
            if let Some(queue) = &mut state.audio_queue {
                queue.replace(yt_ids)?;
            }
        }

        MsgClient::DownloadAudio { yt_id } => {
            audio::download_in_background(&yt_id)?;
        }

        MsgClient::CheckForUpdates { id } => {
            // Spawned, since the check waits on GitHub.
            let tx = tx.clone();
            tokio::spawn(async move {
                match update_check::check_now().await {
                    Ok(status) => {
                        let _ = tx.send(MsgServer::UpdateCheckReply { id, status }).await;
                    }
                    Err(e) => reply_error(&tx, id, &format!("{e:#}")).await,
                }
            });
        }

        MsgClient::CreatePairingCode { id } => {
            let code = tailscale::create_pairing_code().map_err(anyhow::Error::msg)?;
            let _ = tx
                .send(MsgServer::PairingCode {
                    id,
                    code,
                    expires_in: tailscale::PAIRING_TTL.as_secs(),
                })
                .await;
        }

        MsgClient::GetWaveform { id, yt_id } => {
            let tx = tx.clone();
            tokio::spawn(async move {
                let analysis = audio::waveform(&yt_id).await;
                let tempo = analysis.as_ref().and_then(|a| beats::tempo(&a.beats));
                let (peaks, beats) = analysis.map(|a| (a.peaks, a.beats)).unzip();
                let _ = tx
                    .send(MsgServer::Waveform {
                        id,
                        yt_id,
                        peaks,
                        beats,
                        tempo,
                    })
                    .await;
            });
        }

        MsgClient::CollectionContainsIds { id, yt_ids } => {
            let Some(pool) = state.pool() else {
                reply_error(tx, id, "No collection open").await;
                return Ok(());
            };
            let contained = db::existing_yt_ids(pool, &yt_ids).await?;
            let _ = tx
                .send(MsgServer::CollectionContainsIdsResponse { id, contained })
                .await;
        }

        MsgClient::FindSimilarTracks {
            id,
            tracks,
            collection,
        } => {
            // A new lookup supersedes the last: the client sends one as results stream in and
            // only wants the latest.
            if let Some((old_id, task)) = state
                .similar_tracks_task
                .take()
                .filter(|(_, task)| !task.is_finished())
            {
                task.abort();
                // Answered all the same, so the client doesn't keep waiting for it.
                let _ = tx
                    .send(MsgServer::SimilarTracks {
                        id: old_id,
                        similar: vec![],
                    })
                    .await;
            }
            let pool = match state.pool() {
                Some(pool) if is_open_collection(state, &collection) => pool.clone(),
                // Another collection's tracks would be the wrong ones to warn of.
                _ => {
                    let _ = tx
                        .send(MsgServer::SimilarTracks {
                            id,
                            similar: vec![],
                        })
                        .await;
                    return Ok(());
                }
            };
            let tx = tx.clone();
            // Off the session loop, which would otherwise hold up every other message while
            // the whole collection is read and compared.
            state.similar_tracks_task = Some((
                id,
                tokio::spawn(async move {
                    let similar = async {
                        // Only the compared fields of every track, and whole rows for matches.
                        let collection = db::get_track_identities(&pool).await?;
                        let cancel = crate::similar::Cancel::default();
                        let flag = cancel.flag();
                        // Aborting this task drops `cancel`, which stops the blocking matcher.
                        let ids = tokio::task::spawn_blocking(move || {
                            crate::similar::find_similar(&collection, &tracks, &flag)
                        })
                        .await?;
                        drop(cancel);
                        let Some(ids) = ids else {
                            return anyhow::Ok(None);
                        };
                        let mut wanted: Vec<String> = ids.iter().flatten().cloned().collect();
                        wanted.sort_unstable();
                        wanted.dedup();
                        let by_id: HashMap<String, Track> = db::get_tracks_by_ids(&pool, &wanted)
                            .await?
                            .into_iter()
                            .map(|t| (t.yt_id.clone(), t))
                            .collect();
                        // A track deleted in between is left out.
                        let similar = ids
                            .into_iter()
                            .map(|ids| ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
                            .collect();
                        anyhow::Ok(Some(similar))
                    }
                    .await;
                    match similar {
                        Ok(Some(similar)) => {
                            let _ = tx.send(MsgServer::SimilarTracks { id, similar }).await;
                        }
                        Ok(None) => {}
                        Err(e) => reply_error(&tx, id, &format!("{e:#}")).await,
                    }
                }),
            ));
        }

        MsgClient::GetCollectionTrack {
            id,
            yt_id,
            collection,
        } => {
            let track = match state.pool() {
                Some(pool) if is_open_collection(state, &collection) => {
                    db::get_track(pool, &yt_id).await?
                }
                _ => None,
            };
            let _ = tx.send(MsgServer::CollectionTrack { id, track }).await;
        }

        MsgClient::PrepareTracksDownload {
            id,
            name,
            tracks,
            include_user_data,
        } => {
            let contents = crate::tracks_file::export(&tracks, include_user_data)?;
            let name: String = name.chars().filter(|c| !matches!(c, '/' | '\\')).collect();
            let name = match name.trim() {
                "" => "tracks",
                name => name,
            };
            let token = crate::collection_download::prepare_file(
                contents,
                format!("{name}.json"),
                "application/json",
            )
            .await?;
            let _ = tx.send(MsgServer::CollectionDownload { id, token }).await;
        }

        MsgClient::ImportTracks {
            id,
            collection,
            data,
            keep_user_data,
        } => {
            let tracks = crate::tracks_file::import(data, keep_user_data)
                .context("Could not import the tracks")?;
            let _repo_guard = lock_current_repo(state).await;
            let Some(pool) = state.pool() else {
                anyhow::bail!("Cannot import: no collection is open");
            };
            // The file was picked for this collection; it mustn't land in another.
            anyhow::ensure!(
                is_open_collection(state, &collection),
                "Cannot import: {} is no longer the open collection",
                utils::collection_label(&collection)
            );
            let imported = db::insert_tracks(pool, &tracks, true).await?;
            let skipped = tracks.len() as u64 - imported;
            let _ = tx
                .send(MsgServer::TracksImported {
                    id,
                    imported,
                    skipped,
                })
                .await;
            if imported > 0 {
                let _ = tx.send(MsgServer::ReloadTracks {}).await;
                update_collection_info(state, tx).await;
                schedule_collection_sync(state, tx).await;
            }
        }

        MsgClient::PrepareCollectionDownload { id, collection } => {
            let (Some(pool), Some(open)) = (state.pool(), state.collection.as_ref()) else {
                anyhow::bail!("No collection is open");
            };
            anyhow::ensure!(
                is_open_collection(state, &collection),
                "{} is no longer the open collection",
                utils::collection_label(&collection)
            );
            // A large collection takes a while to copy, so off the session's message loop.
            let (pool, path, tx) = (pool.clone(), open.path.clone(), tx.clone());
            tokio::spawn(async move {
                match crate::collection_download::prepare(&pool, &path).await {
                    Ok(token) => {
                        let _ = tx.send(MsgServer::CollectionDownload { id, token }).await;
                    }
                    Err(e) => {
                        let message = format!("Download failed: {e:#}");
                        notify(&tx, &message, "error").await;
                        reply_error(&tx, id, &message).await;
                    }
                }
            });
        }

        MsgClient::SearchCancelAll {} => {
            if let Some(task) = state.search_task.take() {
                task.abort();
            }
        }

        MsgClient::Search {
            query,
            query_id,
            limit,
            kind,
            sources,
        } => {
            if let Some(task) = state.search_task.take() {
                task.abort();
            }
            if !query.is_empty() {
                let tx2 = tx.clone();
                let c = client.clone();
                let limit = search_limit(limit);
                let known_bp_tracks = match kind {
                    SearchKind::Fuzzy => Default::default(),
                    SearchKind::ByLabel | SearchKind::ByArtist => known_bp_tracks(state).await,
                };
                let handle = match kind {
                    SearchKind::Fuzzy => tokio::spawn(scraper::search_fuzzy(
                        c, tx2, query, query_id, limit, sources,
                    )),
                    SearchKind::ByLabel => tokio::spawn(scraper::search_by_label(
                        c,
                        tx2,
                        query,
                        query_id,
                        limit,
                        sources,
                        known_bp_tracks,
                    )),
                    SearchKind::ByArtist => tokio::spawn(scraper::search_by_artist(
                        c,
                        tx2,
                        query,
                        query_id,
                        limit,
                        sources,
                        known_bp_tracks,
                    )),
                };
                state.search_task = Some(handle);
            }
        }

        MsgClient::GetNewReleasesCandidates { id } => {
            let pool = state
                .pool()
                .context("Open a collection to search for new releases")?;
            let candidates = db::get_new_releases_candidates(pool).await?;
            let _ = tx
                .send(MsgServer::NewReleasesCandidates {
                    id,
                    artists: candidates.artists,
                    labels: candidates.labels,
                })
                .await;
        }

        MsgClient::SearchNewReleases {
            query_id,
            days,
            limit,
            sources,
            artists,
            labels,
        } => {
            if let Some(task) = state.search_task.take() {
                task.abort();
            }
            if let Some(pool) = state.pool() {
                let existing_yt_ids = db::get_all_yt_ids(pool).await?;
                if artists.is_empty() && labels.is_empty() {
                    notify(
                        tx,
                        "Select at least one artist or label to search for new releases",
                        "info",
                    )
                    .await;
                    let _ = tx.send(MsgServer::SearchComplete { query_id }).await;
                } else {
                    let tx2 = tx.clone();
                    let c = client.clone();
                    let known_bp_tracks = known_bp_tracks(state).await;
                    let handle = tokio::spawn(scraper::search_new_releases(
                        c,
                        tx2,
                        scraper::NewReleasesQuery {
                            query_id,
                            days,
                            limit: search_limit(limit),
                            artists,
                            labels,
                            existing_yt_ids,
                            sources,
                            known_bp_tracks,
                        },
                    ));
                    state.search_task = Some(handle);
                }
            } else {
                notify(tx, "Open a collection to search for new releases", "info").await;
                let _ = tx.send(MsgServer::SearchComplete { query_id }).await;
            }
        }

        MsgClient::SearchShazamSimilar {
            query_id,
            track,
            limit,
        } => {
            if let Some(task) = state.search_task.take() {
                task.abort();
            }
            let tx2 = tx.clone();
            let c = client.clone();
            let handle = tokio::spawn(scraper::search_shazam_similar(
                c,
                tx2,
                track,
                query_id,
                search_limit(limit),
            ));
            state.search_task = Some(handle);
        }

        MsgClient::SearchBeatportTop100 {
            query_id,
            genre_id,
            limit,
        } => {
            if let Some(task) = state.search_task.take() {
                task.abort();
            }
            let handle = tokio::spawn(scraper::search_beatport_top100(
                client.clone(),
                tx.clone(),
                genre_id,
                query_id,
                search_limit(limit),
            ));
            state.search_task = Some(handle);
        }

        MsgClient::SearchTraxsourceTop100 { query_id, limit } => {
            if let Some(task) = state.search_task.take() {
                task.abort();
            }
            let handle = tokio::spawn(scraper::search_traxsource_top100(
                client.clone(),
                tx.clone(),
                query_id,
                search_limit(limit),
            ));
            state.search_task = Some(handle);
        }

        MsgClient::FixupTrack { id, track } => {
            let client = Arc::clone(client);
            let tx = tx.clone();
            tokio::spawn(async move {
                let found = match scraper::fixup_track(client, track).await {
                    Ok(found @ Some(_)) => found,
                    Ok(None) => {
                        notify(&tx, "Fixup found no matching track", "info").await;
                        None
                    }
                    Err(e) => {
                        notify(&tx, &format!("Fixup failed: {e}"), "error").await;
                        None
                    }
                };
                let _ = tx
                    .send(MsgServer::FixupTrackReply { id, track: found })
                    .await;
            });
        }

        MsgClient::FixupTracks { id, tracks } => {
            if let Some(task) = state.fixup_task.take() {
                task.abort();
            }
            let client = Arc::clone(client);
            let tx = tx.clone();
            let total = tracks.len() as i64;
            let handle = tokio::spawn(async move {
                let checked = Arc::new(AtomicI64::new(0));
                let matched = Arc::new(AtomicI64::new(0));
                let mut fixed: Vec<(usize, Track)> =
                    futures::stream::iter(tracks.into_iter().enumerate())
                        .map(|(index, track)| {
                            let client = Arc::clone(&client);
                            let tx = tx.clone();
                            let checked = Arc::clone(&checked);
                            let matched = Arc::clone(&matched);
                            async move {
                                let fallback = track.clone();
                                let track = match scraper::fixup_track(client, track).await {
                                    Ok(Some(track)) => {
                                        matched.fetch_add(1, Ordering::Relaxed);
                                        track
                                    }
                                    Ok(None) => fallback,
                                    Err(error) => {
                                        tracing::warn!("Track fixup failed: {error}");
                                        fallback
                                    }
                                };
                                let current = checked.fetch_add(1, Ordering::Relaxed) + 1;
                                let _ = tx
                                    .send(MsgServer::FixupTracksProgress {
                                        id,
                                        current,
                                        matched: matched.load(Ordering::Relaxed),
                                        total,
                                    })
                                    .await;
                                (index, track)
                            }
                        })
                        .buffer_unordered(4)
                        .collect()
                        .await;
                fixed.sort_by_key(|(index, _)| *index);
                let matched = matched.load(Ordering::Relaxed);
                let tracks = fixed.into_iter().map(|(_, track)| track).collect();
                let _ = tx
                    .send(MsgServer::FixupTracksComplete {
                        id,
                        tracks,
                        matched,
                        total,
                    })
                    .await;
            });
            state.fixup_task = Some(handle);
        }

        MsgClient::CancelFixupTracks { id: _ } => {
            if let Some(task) = state.fixup_task.take() {
                task.abort();
            }
        }

        MsgClient::UpdateRating { yt_id, rating } => {
            let _repo_guard = lock_current_repo(state).await;
            if let Some(pool) = state.pool() {
                if db::update_rating(pool, &yt_id, rating).await? > 0 {
                    if let Some(track) = db::get_track(pool, &yt_id).await? {
                        let _ = tx.send(MsgServer::TrackUpdate { track }).await;
                    }
                    schedule_collection_sync(state, tx).await;
                }
            }
        }

        MsgClient::UpdateBpm {
            yt_id,
            bpm,
            collection,
        } => {
            // The BPM was checked against the client's view of a collection, which may since have
            // been switched; the track may be in the new one too, with other metadata.
            anyhow::ensure!(
                is_open_collection(state, &collection),
                "BPM not updated: {} is no longer the open collection",
                utils::collection_label(&collection)
            );
            let _repo_guard = lock_current_repo(state).await;
            let pool = state.pool().context("No collection open")?;
            anyhow::ensure!(
                db::update_bpm(pool, &yt_id, bpm).await? > 0,
                "The track isn't in the open collection"
            );
            if let Some(track) = db::get_track(pool, &yt_id).await? {
                let _ = tx.send(MsgServer::TrackUpdate { track }).await;
            }
            update_collection_info(state, tx).await;
            schedule_collection_sync(state, tx).await;
        }

        MsgClient::IncPlayCount { yt_id } => {
            let _repo_guard = lock_current_repo(state).await;
            if let Some(pool) = state.pool() {
                let last_played = chrono::Local::now().date_naive();
                // Plays of tracks that aren't in the collection (e.g. search results) are no-ops.
                if db::inc_play_count(pool, &yt_id, last_played).await? > 0 {
                    if let Some(track) = db::get_track(pool, &yt_id).await? {
                        let _ = tx.send(MsgServer::TrackUpdate { track }).await;
                    }
                    schedule_collection_sync(state, tx).await;
                }
            }
        }

        MsgClient::GetRows(content) => {
            let Some(pool) = state.pool() else {
                reply_error(tx, content.id, "No collection open").await;
                return Ok(());
            };
            let n = db::count_rows(pool, &content.filter_model).await?;
            let rows = db::get_rows(
                pool,
                content.start_row,
                content.end_row,
                &content.sort_model,
                &content.filter_model,
            )
            .await?;
            let _ = tx
                .send(MsgServer::Rows {
                    id: content.id,
                    rows,
                    last_row: Some(n),
                })
                .await;
        }

        MsgClient::GetRowIndex(content) => {
            let Some(pool) = state.pool() else {
                reply_error(tx, content.id, "No collection open").await;
                return Ok(());
            };
            let index = db::get_row_index(
                pool,
                &content.yt_id,
                &content.sort_model,
                &content.filter_model,
            )
            .await?;
            let _ = tx
                .send(MsgServer::RowIndex {
                    id: content.id,
                    index,
                })
                .await;
        }

        MsgClient::AddTrack {
            track,
            overwrite_existing,
        } => {
            let _repo_guard = lock_current_repo(state).await;
            if let Some(pool) = state.pool() {
                db::insert_track(pool, &track, !overwrite_existing).await?;
                let _ = tx.send(MsgServer::TrackUpdate { track }).await;
                update_collection_info(state, tx).await;
                schedule_collection_sync(state, tx).await;
            }
        }

        MsgClient::AddTracks {
            tracks,
            collection,
            overwrite_existing,
        } => {
            if let Some(path) = collection {
                anyhow::ensure!(
                    is_open_collection(state, &path),
                    "Cannot add tracks: {} is no longer the open collection",
                    utils::collection_label(&path)
                );
            }
            let _repo_guard = lock_current_repo(state).await;
            if let Some(pool) = state.pool() {
                let added = db::insert_tracks(pool, &tracks, !overwrite_existing).await?;
                if added == 0 && tracks.len() == 1 {
                    notify(tx, "This video is already in the collection.", "info").await;
                    return Ok(());
                }
                let _ = tx.send(MsgServer::ReloadTracks {}).await;
                update_collection_info(state, tx).await;
                schedule_collection_sync(state, tx).await;
            }
        }

        MsgClient::GetTrackInfo { yt_id } => {
            if let Some(pool) = state.pool() {
                if let Some(track) = db::get_track(pool, &yt_id).await? {
                    let _ = tx.send(MsgServer::TrackInfo { track }).await;
                }
            }
        }

        MsgClient::CreateCollection { name } => {
            let _repo_guard = lock_current_repo(state).await;
            let repo = match state.repo.clone() {
                Some(r) => r,
                None => {
                    notify(tx, "No repo selected", "error").await;
                    return Ok(());
                }
            };
            if name.is_empty() || name.contains('/') || name.contains('\\') {
                notify(tx, "Invalid collection name", "error").await;
                return Ok(());
            }
            let path = repo.join(format!("{name}.db"));
            if path.exists() {
                notify(
                    tx,
                    "Cannot create collection — file already exists",
                    "error",
                )
                .await;
                return Ok(());
            }
            let pool = db::open_pool(&path).await?;
            db::init_db(&pool).await?;
            let col = Collection { path, size: 0 };
            if let Some(old_pool) = state.pool.replace(pool) {
                old_pool.close().await;
            }
            state.collection = Some(col.clone());
            let _ = tx
                .send(MsgServer::Collections {
                    collections: utils::list_repo_collections(&repo),
                })
                .await;
            let _ = tx
                .send(MsgServer::CollectionInfo {
                    id: None,
                    collection: Some(col),
                    error_message: None,
                    path_completions: None,
                })
                .await;
            schedule_collection_sync(state, tx).await;
        }

        MsgClient::ImportCollection {
            id,
            repo,
            name,
            data,
        } => {
            let _repo_guard = lock_current_repo(state).await;
            // The repo the dialog was opened for: a session that has just (re)connected may not
            // have it yet, and the import mustn't land elsewhere.
            let repo_path = std::path::PathBuf::from(&repo);
            let Some(current) = state.repo.clone().filter(|r| *r == repo_path) else {
                anyhow::bail!("Cannot import: {repo} isn't the open repository yet, try again");
            };
            let name = name.trim();
            anyhow::ensure!(
                !name.is_empty() && !name.contains('/') && !name.contains('\\'),
                "Invalid collection name"
            );
            let path = current.join(format!("{name}.db"));
            anyhow::ensure!(
                !path.exists(),
                "Cannot import — a collection named {name} already exists"
            );
            let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &data)
                .with_context(|| format!("Could not import {name}"))?;
            let size = db::import_collection(&bytes, &path)
                .await
                .with_context(|| format!("Could not import {name}"))?;
            state.set_collection(path.clone(), false).await?;
            let _ = tx
                .send(MsgServer::CollectionImported {
                    id,
                    path: path.to_string_lossy().into_owned(),
                })
                .await;
            let _ = tx
                .send(MsgServer::Collections {
                    collections: utils::list_repo_collections(&current),
                })
                .await;
            let _ = tx
                .send(MsgServer::CollectionInfo {
                    id: None,
                    collection: state.collection.clone(),
                    error_message: None,
                    path_completions: None,
                })
                .await;
            let tracks = if size == 1 { "track" } else { "tracks" };
            notify(tx, &format!("Imported {name} with {size} {tracks}"), "info").await;
            schedule_collection_sync(state, tx).await;
        }

        MsgClient::DeleteCollection { path } => {
            let _repo_guard = lock_current_repo(state).await;
            let Some(repo) = state.repo.clone() else {
                notify(tx, "No repo selected", "error").await;
                return Ok(());
            };
            let path = std::path::PathBuf::from(&path);
            // Only collections listed for the current repo, never an arbitrary file.
            if !utils::list_repo_collections(&repo)
                .iter()
                .any(|c| c.path == path)
            {
                notify(tx, "Cannot delete: not a collection of this repo", "error").await;
                return Ok(());
            }
            let was_open = state.collection.as_ref().is_some_and(|c| c.path == path);
            if was_open {
                if let Some(pool) = state.pool.take() {
                    pool.close().await;
                }
                state.collection = None;
            }
            let label = path
                .file_stem()
                .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
            if let Err(e) = utils::remove_collection_file(&path) {
                notify(tx, &format!("Could not delete {label}: {e}"), "error").await;
                return Ok(());
            }
            announce_collection_moved(session_id, path.clone(), None);
            let _ = tx
                .send(MsgServer::Collections {
                    collections: utils::list_repo_collections(&repo),
                })
                .await;
            if was_open {
                let _ = tx
                    .send(MsgServer::CollectionInfo {
                        id: None,
                        collection: None,
                        error_message: None,
                        path_completions: None,
                    })
                    .await;
            }
            notify(tx, &format!("Deleted collection {label}"), "info").await;
            schedule_git_sync(tx, repo, path).await;
        }

        MsgClient::RenameCollection { path, name } => {
            let _repo_guard = lock_current_repo(state).await;
            let Some(repo) = state.repo.clone() else {
                notify(tx, "No repo selected", "error").await;
                return Ok(());
            };
            let path = std::path::PathBuf::from(&path);
            if !utils::list_repo_collections(&repo)
                .iter()
                .any(|c| c.path == path)
            {
                notify(tx, "Cannot rename: not a collection of this repo", "error").await;
                return Ok(());
            }
            let name = name.trim();
            if name.is_empty() || name.contains('/') || name.contains('\\') {
                notify(tx, "Invalid collection name", "error").await;
                return Ok(());
            }
            let new_path = repo.join(format!("{name}.db"));
            if new_path == path {
                return Ok(());
            }
            if new_path.exists() {
                notify(
                    tx,
                    &format!("Cannot rename — a collection named {name} already exists"),
                    "error",
                )
                .await;
                return Ok(());
            }
            let label = path
                .file_stem()
                .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
            let was_open = state.collection.as_ref().is_some_and(|c| c.path == path);
            if was_open {
                if let Some(pool) = state.pool.take() {
                    pool.close().await;
                }
                state.collection = None;
            }
            let renamed = utils::rename_collection_file(&path, &new_path);
            if let Err(e) = &renamed {
                // The helper puts everything back on failure, so the original is still there.
                notify(tx, &format!("Could not rename {label}: {e}"), "error").await;
            } else {
                announce_collection_moved(session_id, path.clone(), Some(new_path.clone()));
            }
            if was_open {
                let open_path = if renamed.is_ok() { &new_path } else { &path };
                // Validated, so that a missing file is reported rather than created empty.
                match state.set_collection(open_path.clone(), true).await {
                    Ok(true) => {}
                    Ok(false) => {
                        notify(tx, &format!("Could not reopen {label}"), "error").await;
                    }
                    Err(e) => {
                        notify(tx, &format!("Could not reopen {label}: {e:#}"), "error").await;
                    }
                }
                // Sent before the new collection list so that the client follows the rename
                // rather than falling back to another collection when the old path disappears.
                let _ = tx
                    .send(MsgServer::CollectionInfo {
                        id: None,
                        collection: state.collection.clone(),
                        error_message: None,
                        path_completions: None,
                    })
                    .await;
            }
            if renamed.is_err() {
                return Ok(());
            }
            let _ = tx
                .send(MsgServer::Collections {
                    collections: utils::list_repo_collections(&repo),
                })
                .await;
            if was_open {
                send_collection_stats(state, tx).await;
            }
            notify(tx, &format!("Renamed collection {label} to {name}"), "info").await;
            match rename_playlist_collections(&repo, &path, &new_path).await {
                Ok(true) => {
                    send_playlists(tx, &repo, data_home).await;
                    announce_playlists_changed(session_id, repo.clone());
                }
                Ok(false) => {}
                Err(e) => {
                    let message = format!("Could not update the playlists of {label}: {e:#}");
                    notify(tx, &message, "error").await;
                }
            }
            schedule_git_sync(tx, repo, new_path).await;
        }

        MsgClient::SetCollection { id, path } => {
            let p = std::path::PathBuf::from(&path);
            // Don't open a database while an update sync may still be replacing it.
            let repo_guard = match collection_repo(&p) {
                Some(repo) => Some(git::lock_repository(&repo).await),
                None => None,
            };
            let valid = state.set_collection(p.clone(), true).await?;
            drop(repo_guard);
            if valid {
                let _ = tx
                    .send(MsgServer::CollectionInfo {
                        id: Some(id),
                        collection: state.collection.clone(),
                        error_message: None,
                        path_completions: None,
                    })
                    .await;
                send_collection_stats(state, tx).await;
            } else {
                let completions = utils::get_path_completions(&path);
                let _ = tx
                    .send(MsgServer::CollectionInfo {
                        id: Some(id),
                        collection: None,
                        error_message: Some("not a valid collection".into()),
                        path_completions: Some(completions),
                    })
                    .await;
            }
        }

        MsgClient::GetPathCompletions { id, path_prefix } => {
            let paths = utils::get_path_completions(&path_prefix);
            let _ = tx.send(MsgServer::PathCompletions { id, paths }).await;
        }

        MsgClient::ImportFrom {
            path,
            keep_user_data,
        } => match utils::is_file_or_url(&path) {
            None => {
                notify(
                    tx,
                    &format!("Import source {path} is neither file path nor URL"),
                    "error",
                )
                .await;
            }
            Some(PathKind::Url) => {
                // The import can finish after disconnect. Only refreshing
                // the collection depends on the session still being open.
                let (Some(pool), Some(collection)) = (state.pool.clone(), state.collection.clone())
                else {
                    anyhow::bail!("Import of {path} skipped: no collection open");
                };
                let repo = state.repo.clone();
                let tx = tx.clone();
                let events = events.clone();
                tokio::spawn(async move {
                    let import = async {
                        let (_dir, db_path) = download_collection(&path).await?;
                        let _guard = match &repo {
                            Some(repo) => Some(git::lock_repository(repo).await),
                            None => None,
                        };
                        db::import_from_db(&pool, &db_path, keep_user_data).await?;
                        if let Some(repo) = repo {
                            schedule_git_sync(&tx, repo, collection.path.clone()).await;
                        }
                        anyhow::Ok(())
                    };
                    if let Err(e) = import.await {
                        tracing::warn!("Import failed: {e:#}");
                        notify(&tx, &format!("Import failed: {e:#}"), "error").await;
                        return;
                    }
                    let event = InternalEvent::ImportFinished {
                        collection: collection.path,
                    };
                    let _ = events.send(SessionEvent::Internal(event)).await;
                });
            }
            Some(PathKind::File) => {
                let _repo_guard = lock_current_repo(state).await;
                if let Some(pool) = state.pool() {
                    let db_path = std::path::PathBuf::from(&path);
                    if !db::validate_db_schema(&db_path).await {
                        notify(tx, &format!("Invalid collection: {path}"), "error").await;
                        return Ok(());
                    }
                    db::import_from_db(pool, &db_path, keep_user_data).await?;
                    update_collection_info(state, tx).await;
                    schedule_collection_sync(state, tx).await;
                }
            }
        },

        MsgClient::CheckImportFrom { path } => {
            let tx = tx.clone();
            tokio::spawn(async move {
                let is_valid = match utils::is_file_or_url(&path) {
                    None => false,
                    Some(PathKind::File) => {
                        db::validate_db_schema(&std::path::PathBuf::from(&path)).await
                    }
                    Some(PathKind::Url) => download_collection(&path).await.is_ok(),
                };
                let _ = tx.send(MsgServer::ImportFromValid { path, is_valid }).await;
            });
        }
    }

    Ok(())
}

/// Downloads a collection into a fresh temp dir and checks that it is a valid collection.
async fn download_collection(url: &str) -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("temp-collection.db");
    utils::download_file(url, &dest)
        .await
        .context("download failed")?;
    anyhow::ensure!(
        db::validate_db_schema(&dest).await,
        "{url} is not a valid collection"
    );
    Ok((dir, dest))
}

/// Runs a sync that may update the repo's working tree (the caller has closed its pool and holds
/// the repo lock), then posts `RepoSynced` so the session re-sends the repo's collections.
fn spawn_update_sync(
    tx: &mpsc::Sender<MsgServer>,
    events: &mpsc::Sender<SessionEvent>,
    guard: tokio::sync::OwnedMutexGuard<()>,
    repo: PathBuf,
    resolution: Option<crate::message::GitConflictStrategy>,
    status: &str,
) -> tokio::task::JoinHandle<()> {
    let tx = tx.clone();
    let events = events.clone();
    let status = status.to_string();
    tokio::spawn(async move {
        send_git_status(
            &tx,
            git::SyncReport {
                state: crate::message::GitSyncState::Syncing,
                message: status,
                retryable: false,
            },
        )
        .await;
        let report =
            git::sync_repository_with_guard(guard, repo.clone(), None, true, resolution).await;
        let _ = events
            .send(SessionEvent::Internal(InternalEvent::RepoSynced {
                repo,
                report,
            }))
            .await;
    })
}

/// Clones `url` into `repo_path`, or activates an existing clone there. Returns the repo to
/// activate, or `None` (after notifying the client) if there is none.
async fn clone_or_reuse_repo(
    tx: &mpsc::Sender<MsgServer>,
    url: &str,
    repo_name: &str,
    repo_path: PathBuf,
) -> Option<PathBuf> {
    if repo_path.join(".git").exists() {
        // Already a git repo — activate it (may have a different remote)
        let existing = git::get_remote(&repo_path).await;
        if existing.as_deref() != Some(url) {
            if existing.is_none() {
                // No remote set — add the provided URL
                let _ = git::set_remote(&repo_path, Some(url)).await;
            } else {
                notify(
                    tx,
                    &format!("{repo_name}/ already cloned with a different remote — activating it"),
                    "info",
                )
                .await;
            }
        }
    } else if repo_path.exists() {
        notify(
            tx,
            &format!("Directory {repo_name}/ exists but is not a git repo"),
            "error",
        )
        .await;
        return None;
    } else {
        if let Err(e) = git::clone_repo(url, &repo_path).await {
            notify(tx, &format!("Clone failed: {e}"), "error").await;
            return None;
        }
        if !git::check_push_access(&repo_path).await {
            notify(
                tx,
                "No push access to this repo — changes will be stored locally only",
                "warn",
            )
            .await;
        }
    }
    Some(repo_path)
}

#[cfg(test)]
mod websocket_security_tests {
    use super::*;

    fn settings(host: &str, port: u16) -> Settings {
        Settings {
            home: None,
            host: host.to_string(),
            port,
            allowed_origins: Vec::new(),
            ws_token: None,
            cache_dir: None,
            audio_cache_limit_gb: crate::settings::DEFAULT_AUDIO_CACHE_LIMIT_GB,
            yt_dlp: crate::settings::DEFAULT_YT_DLP.to_string(),
            verbosity: 0,
            dev: false,
            tailscale: false,
        }
    }

    #[test]
    fn search_limit_stays_within_bounds() {
        assert_eq!(search_limit(25), 25);
        assert_eq!(search_limit(-1), 0);
        assert_eq!(search_limit(i64::MIN), 0);
        assert_eq!(search_limit(i64::MAX), scraper::SEARCH_MAX_LIMIT);
    }

    #[test]
    fn accepts_same_port_loopback_origins() {
        let settings = settings("localhost", 8005);
        assert!(websocket_origin_allowed("http://localhost:8005", &settings));
        assert!(websocket_origin_allowed("http://127.0.0.1:8005", &settings));
        assert!(websocket_origin_allowed("http://[::1]:8005", &settings));
    }

    #[test]
    fn rejects_cross_site_and_wrong_port_origins() {
        let settings = settings("localhost", 8005);
        assert!(!websocket_origin_allowed(
            "https://attacker.example",
            &settings
        ));
        assert!(!websocket_origin_allowed(
            "http://localhost:9999",
            &settings
        ));
        assert!(!websocket_origin_allowed("null", &settings));
    }

    #[test]
    fn accepts_any_loopback_dev_port_only_in_dev_mode() {
        let mut settings = settings("localhost", 8055);
        assert!(!websocket_origin_allowed(
            "http://localhost:5174",
            &settings
        ));
        settings.dev = true;
        assert!(websocket_origin_allowed("http://localhost:5174", &settings));
        assert!(websocket_origin_allowed("http://127.0.0.1:6123", &settings));
        assert!(!websocket_origin_allowed(
            "https://attacker.example",
            &settings
        ));
    }

    #[test]
    fn wildcard_bind_requires_an_explicit_remote_origin() {
        let mut settings = settings("0.0.0.0", 8005);
        assert!(!websocket_origin_allowed(
            "http://stereo.local:8005",
            &settings
        ));
        settings
            .allowed_origins
            .push("https://music.example".to_string());
        assert!(websocket_origin_allowed("https://music.example", &settings));
    }

    #[test]
    fn websocket_token_uses_a_browser_safe_subprotocol() {
        let protocol = websocket_auth_protocol("correct horse");
        assert_eq!(protocol, "stereo.auth.636f727265637420686f727365");

        let mut headers = HeaderMap::new();
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            format!("other, {protocol}").parse().unwrap(),
        );
        assert!(websocket_auth_supplied(&headers, &protocol));
        assert!(!websocket_auth_supplied(&headers, "stereo.auth.bad"));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::{json, Value};
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    use super::*;

    type Socket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// A home dir with repo `music` holding the given collections (each with track "one"), and
    /// a backend serving it; returns the repo and the port.
    async fn start_backend(home: &Path, collections: &[&str]) -> (PathBuf, u16) {
        let repo = home.join("gitrepos").join("music");
        git::init_if_needed(&repo).await.unwrap();
        for name in collections {
            let pool = db::open_pool(&repo.join(format!("{name}.db")))
                .await
                .unwrap();
            db::init_db(&pool).await.unwrap();
            let track = Track {
                yt_id: "one".into(),
                title: "One".into(),
                artists: vec!["Artist".into()],
                ..Default::default()
            };
            db::insert_track(&pool, &track, false).await.unwrap();
            pool.close().await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = backend_settings(home, port);
        let router = axum::Router::new()
            .route("/ws", axum::routing::get(ws_handler))
            .with_state(Arc::new(settings));
        tokio::spawn(async move { axum::serve(listener, router).await });
        (repo, port)
    }

    fn backend_settings(home: &Path, port: u16) -> Settings {
        Settings {
            home: Some(home.to_path_buf()),
            host: "127.0.0.1".into(),
            port,
            allowed_origins: vec![],
            ws_token: None,
            cache_dir: None,
            audio_cache_limit_gb: crate::settings::DEFAULT_AUDIO_CACHE_LIMIT_GB,
            yt_dlp: crate::settings::DEFAULT_YT_DLP.to_string(),
            verbosity: 0,
            dev: false,
            tailscale: false,
        }
    }

    #[tokio::test]
    async fn closing_the_socket_ends_the_session_but_a_pending_import_finishes() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = Arc::new(backend_settings(home.path(), port));
        let ended = Arc::new(tokio::sync::Notify::new());
        let finished = ended.clone();
        let repo = home.path().join("gitrepos/music");
        git::init_if_needed(&repo).await.unwrap();
        let target = repo.join("music.db");
        let pool = db::open_pool(&target).await.unwrap();
        db::init_db(&pool).await.unwrap();
        let source = home.path().join("source.db");
        let src = db::open_pool(&source).await.unwrap();
        db::init_db(&src).await.unwrap();
        db::insert_track(
            &src,
            &Track {
                yt_id: "imported".into(),
                title: "Imported".into(),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        src.close().await;
        let release = Arc::new(tokio::sync::Notify::new());
        let ready = release.clone();
        let router = axum::Router::new()
            .route(
                "/ws",
                axum::routing::get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |socket| async move {
                        handle_socket(socket, settings, None).await;
                        finished.notify_one();
                    })
                }),
            )
            .route(
                "/source",
                axum::routing::get(move || async move {
                    ready.notified().await;
                    std::fs::read(source).unwrap()
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await });

        let mut client = Client::connect(port).await;
        client.open(&repo, &target).await;
        client
            .send(json!({
                "type": "import-from",
                "path": format!("http://127.0.0.1:{port}/source"),
                "keep_user_data": false
            }))
            .await;
        client.socket.close(None).await.unwrap();
        tokio::time::timeout(TIMEOUT, ended.notified())
            .await
            .expect("session still running after close");

        // The server has processed the request, but the file hasn't arrived yet.
        release.notify_one();
        tokio::time::timeout(TIMEOUT, async {
            while !sync_scheduled(&repo) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("import lost on disconnect");
        assert!(db::get_track(&pool, "imported").await.unwrap().is_some());
        pool.close().await;
        cancel_scheduled_sync(&repo);
    }

    struct Client {
        socket: Socket,
        /// Received messages not yet consumed by `expect`.
        pending: VecDeque<Value>,
    }

    impl Client {
        async fn connect(port: u16) -> Self {
            let mut request = format!("ws://127.0.0.1:{port}/ws")
                .into_client_request()
                .unwrap();
            request.headers_mut().insert(
                header::ORIGIN,
                format!("http://127.0.0.1:{port}").parse().unwrap(),
            );
            let (socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            Client {
                socket,
                pending: VecDeque::new(),
            }
        }

        async fn send(&mut self, msg: Value) {
            self.socket
                .send(tungstenite::Message::Text(msg.to_string().into()))
                .await
                .unwrap();
        }

        /// Consumes the first message (received so far or later) that `matches`, leaving the
        /// others for later calls.
        async fn expect(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
            let deadline = tokio::time::Instant::now() + TIMEOUT;
            loop {
                if let Some(i) = self.pending.iter().position(&matches) {
                    return self.pending.remove(i).unwrap();
                }
                let frame = tokio::time::timeout_at(deadline, self.socket.next())
                    .await
                    .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", self.pending))
                    .expect("socket closed")
                    .unwrap();
                if let tungstenite::Message::Text(text) = frame {
                    let batch: Vec<Value> = serde_json::from_str(&text).unwrap();
                    self.pending.extend(batch);
                }
            }
        }

        async fn open(&mut self, repo: &Path, collection: &Path) {
            self.send(json!({ "type": "set-repo", "path": repo })).await;
            self.send(json!({ "type": "set-collection", "id": 1, "path": collection }))
                .await;
            self.expect("collection opened", |m| {
                m["type"] == "collection-info"
                    && m["id"] == 1
                    && m["collection"]["path"].is_string()
            })
            .await;
        }

        async fn rate(&mut self, rating: i64) {
            self.send(json!({ "type": "update-rating", "yt_id": "one", "rating": rating }))
                .await;
            self.expect("track update", |m| {
                m["type"] == "track-update" && m["track"]["rating"] == rating
            })
            .await;
        }
    }

    fn is_collection_info(m: &Value, path: Option<&Path>) -> bool {
        m["type"] == "collection-info"
            && m["id"].is_null()
            && match path {
                Some(path) => m["collection"]["path"] == json!(path),
                None => m["collection"].is_null(),
            }
    }

    fn is_collection_list(m: &Value, paths: &[&Path]) -> bool {
        let expected: Vec<Value> = paths
            .iter()
            .map(|p| json!({ "path": p, "size": 0 }))
            .collect();
        m["type"] == "collections" && m["collections"] == json!(expected)
    }

    async fn rating(db_path: &Path) -> Option<i64> {
        let pool = db::open_pool(db_path).await.unwrap();
        let rating = db::get_track(&pool, "one").await.unwrap().unwrap().rating;
        pool.close().await;
        rating
    }

    /// A listener's response to a WebSocket from `origin` offering `protocol`.
    async fn handshake(port: u16, origin: &str, protocol: Option<&str>) -> Result<Socket, u16> {
        let mut request = format!("ws://127.0.0.1:{port}/ws")
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert(header::ORIGIN, origin.parse().unwrap());
        if let Some(protocol) = protocol {
            headers.insert(header::SEC_WEBSOCKET_PROTOCOL, protocol.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(e) => panic!("{e}"),
        }
    }

    #[tokio::test]
    async fn tailnet_listener_requires_its_origin_and_token_or_a_pairing_code() {
        let (origin, token) = tailscale::install_for_tests();
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = Settings {
            home: Some(home.path().to_path_buf()),
            host: "127.0.0.1".into(),
            port: 8005,
            allowed_origins: vec![],
            ws_token: None,
            cache_dir: None,
            audio_cache_limit_gb: crate::settings::DEFAULT_AUDIO_CACHE_LIMIT_GB,
            yt_dlp: crate::settings::DEFAULT_YT_DLP.to_string(),
            verbosity: 0,
            dev: false,
            tailscale: true,
        };
        let router = axum::Router::new()
            .route("/ws", axum::routing::get(ws_handler))
            .with_state(Arc::new(settings))
            .layer(Extension(Tailnet));
        tokio::spawn(async move { axum::serve(listener, router).await });

        let auth = websocket_auth_protocol(token);
        // Local origins aren't trusted here, even with the token: anyone on the tailnet can send them.
        let local = format!("http://127.0.0.1:{port}");
        assert_eq!(handshake(port, &local, Some(&auth)).await.err(), Some(403));
        // Neither: the upgrade is closed with a code asking the page for a pairing code.
        let socket = handshake(port, origin, None).await.unwrap();
        expect_close(socket, SIGN_IN_REQUIRED).await;
        // A wrong token: the upgrade is closed with a code saying so, for the client to forget it.
        let socket = handshake(port, origin, Some("stereo.auth.00"))
            .await
            .unwrap();
        expect_close(socket, TOKEN_REJECTED).await;
        assert!(handshake(port, origin, Some(&auth)).await.is_ok());

        let code = tailscale::create_pairing_code().unwrap();
        let pairing = format!("{PAIRING_PROTOCOL}{code}");
        let socket = handshake(port, origin, Some(&pairing)).await.unwrap();
        let mut client = Client {
            socket,
            pending: VecDeque::new(),
        };
        client
            .expect("the token", |m| {
                m["type"] == "auth-token" && m["token"] == token
            })
            .await;
        // Used up: the upgrade is closed with a code saying so.
        let socket = handshake(port, origin, Some(&pairing)).await.unwrap();
        expect_close(socket, PAIRING_REJECTED).await;
    }

    /// The first frame closes the socket with `code`, and nothing follows.
    async fn expect_close(mut socket: Socket, code: u16) {
        match socket.next().await {
            Some(Ok(tungstenite::Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), code);
            }
            other => panic!("expected a close frame, got {other:?}"),
        }
        assert!(!matches!(
            socket.next().await,
            Some(Ok(tungstenite::Message::Text(_)))
        ));
    }

    #[tokio::test]
    async fn rejects_a_stale_token_with_a_close_code() {
        async fn serve(home: &Path, ws_token: Option<&str>) -> u16 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let settings = Settings {
                home: Some(home.to_path_buf()),
                host: "127.0.0.1".into(),
                port,
                allowed_origins: vec![],
                ws_token: ws_token.map(str::to_string),
                cache_dir: None,
                audio_cache_limit_gb: crate::settings::DEFAULT_AUDIO_CACHE_LIMIT_GB,
                yt_dlp: crate::settings::DEFAULT_YT_DLP.to_string(),
                verbosity: 0,
                dev: false,
                tailscale: false,
            };
            let router = axum::Router::new()
                .route("/ws", axum::routing::get(ws_handler))
                .with_state(Arc::new(settings));
            tokio::spawn(async move { axum::serve(listener, router).await });
            port
        }
        let home = tempfile::tempdir().unwrap();
        let stale = websocket_auth_protocol("old");
        // Without a token, one the browser kept is accepted (and must be selected).
        let port = serve(home.path(), None).await;
        let origin = format!("http://127.0.0.1:{port}");
        let socket = handshake(port, &origin, Some(&stale)).await;
        assert!(socket.is_ok());
        let port = serve(home.path(), Some("new")).await;
        let origin = format!("http://127.0.0.1:{port}");
        let socket = handshake(port, &origin, Some(&stale)).await.unwrap();
        expect_close(socket, TOKEN_REJECTED).await;
        assert_eq!(handshake(port, &origin, None).await.err(), Some(401));
        let current = websocket_auth_protocol("new");
        assert!(handshake(port, &origin, Some(&current)).await.is_ok());
    }

    #[tokio::test]
    async fn other_session_follows_renamed_collection() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["old"]).await;
        let (old, new) = (repo.join("old.db"), repo.join("new.db"));
        let mut a = Client::connect(port).await;
        let mut b = Client::connect(port).await;
        a.open(&repo, &old).await;
        b.open(&repo, &old).await;

        a.send(json!({ "type": "rename-collection", "path": old, "name": "new" }))
            .await;
        a.expect("renamed collection", |m| is_collection_info(m, Some(&new)))
            .await;

        b.expect("followed rename", |m| is_collection_info(m, Some(&new)))
            .await;
        b.expect("updated collection list", |m| {
            is_collection_list(m, &[&new])
        })
        .await;
        b.rate(5).await;
        assert_eq!(rating(&new).await, Some(5));
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn video_import_rejects_duplicates_and_stale_collections() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["c", "d"]).await;
        let path = repo.join("c.db");
        let pool = db::open_pool(&path).await.unwrap();
        let mut client = Client::connect(port).await;
        client.open(&repo, &path).await;

        let track = json!({"yt_id":"a1B-cD_eFgh", "title":"Original", "artists":["Artist"]});
        let mut add = json!({
            "type": "add-tracks", "collection": path, "tracks": [track], "overwrite_existing": false
        });
        client.send(add.clone()).await;
        client
            .expect("added", |m| m["type"] == "reload-tracks")
            .await;
        client
            .send(json!({
                "type": "lookup-youtube-video", "id": 2, "collection": path,
                "input": "https://music.youtube.com/watch?v=a1B-cD_eFgh&list=PL123"
            }))
            .await;
        client
            .expect("duplicate", |m| {
                m["type"] == "error-reply"
                    && m["id"] == 2
                    && m["message"] == "This video is already in the collection."
            })
            .await;

        // A duplicate added by another session during review must also survive.
        add["tracks"][0]["title"] = json!("Replacement");
        client.send(add.clone()).await;
        client
            .expect("skipped", |m| {
                m["type"] == "notification"
                    && m["message"] == "This video is already in the collection."
            })
            .await;
        assert_eq!(
            db::get_track(&pool, "a1B-cD_eFgh")
                .await
                .unwrap()
                .unwrap()
                .title,
            "Original"
        );

        add["collection"] = json!(repo.join("d.db"));
        add["tracks"][0]["yt_id"] = json!("anotherID01");
        client.send(add).await;
        client
            .expect("stale collection", |m| {
                m["type"] == "notification"
                    && m["message"]
                        .as_str()
                        .is_some_and(|s| s.contains("no longer the open collection"))
            })
            .await;
        assert!(!db::track_exists(&pool, "anotherID01").await.unwrap());
        pool.close().await;
    }

    #[tokio::test]
    async fn updates_the_bpm_of_a_collection_track() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["c", "d"]).await;
        let (path, other) = (repo.join("c.db"), repo.join("d.db"));
        let mut client = Client::connect(port).await;
        client.open(&repo, &path).await;

        client
            .send(json!({
                "type": "get-collection-track", "id": 7, "yt_id": "one", "collection": path
            }))
            .await;
        client
            .expect("stored track", |m| {
                m["type"] == "collection-track" && m["id"] == 7 && m["track"]["yt_id"] == "one"
            })
            .await;
        // Not the open collection: nothing to check against.
        client
            .send(json!({
                "type": "get-collection-track", "id": 8, "yt_id": "one", "collection": other
            }))
            .await;
        client
            .expect("no track", |m| {
                m["type"] == "collection-track" && m["id"] == 8 && m["track"].is_null()
            })
            .await;

        client
            .send(json!({
                "type": "update-bpm", "yt_id": "one", "bpm": 126, "collection": path
            }))
            .await;
        client
            .expect("track update", |m| {
                m["type"] == "track-update" && m["track"]["bpm"] == 126
            })
            .await;
        let pool = db::open_pool(&path).await.unwrap();
        let track = db::get_track(&pool, "one").await.unwrap().unwrap();
        pool.close().await;
        assert_eq!(track.bpm, Some(126));

        client
            .send(json!({
                "type": "update-bpm", "yt_id": "missing", "bpm": 126, "collection": path
            }))
            .await;
        client
            .expect("error", |m| {
                m["type"] == "notification"
                    && m["kind"] == "error"
                    && m["message"]
                        .as_str()
                        .is_some_and(|s| s.contains("isn't in the open collection"))
            })
            .await;

        // Checked against `d`, which has since been switched from: `c` keeps its BPM.
        client
            .send(json!({
                "type": "update-bpm", "yt_id": "one", "bpm": 90, "collection": other
            }))
            .await;
        client
            .expect("error", |m| {
                m["type"] == "notification"
                    && m["kind"] == "error"
                    && m["message"]
                        .as_str()
                        .is_some_and(|s| s.contains("no longer the open collection"))
            })
            .await;
        for db_path in [&path, &other] {
            let pool = db::open_pool(db_path).await.unwrap();
            let track = db::get_track(&pool, "one").await.unwrap().unwrap();
            pool.close().await;
            assert_ne!(track.bpm, Some(90));
        }
    }

    #[tokio::test]
    async fn other_session_closes_deleted_collection() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["gone", "keep"]).await;
        let (gone, keep) = (repo.join("gone.db"), repo.join("keep.db"));
        let mut a = Client::connect(port).await;
        let mut b = Client::connect(port).await;
        a.open(&repo, &gone).await;
        b.open(&repo, &gone).await;

        a.send(json!({ "type": "delete-collection", "path": gone }))
            .await;
        b.expect("closed collection", |m| is_collection_info(m, None))
            .await;
        b.expect("updated collection list", |m| {
            is_collection_list(m, &[&keep])
        })
        .await;
        assert!(!gone.exists());
    }

    #[tokio::test]
    async fn failed_rename_keeps_collection_open() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["old"]).await;
        let (old, new) = (repo.join("old.db"), repo.join("new.db"));
        let size = std::fs::metadata(&old).unwrap().len();
        let mut a = Client::connect(port).await;
        a.open(&repo, &old).await;
        // Moving the database succeeds, then moving this "sidecar" fails: directories can't be
        // hard-linked.
        std::fs::create_dir(repo.join("old.db-shm")).unwrap();

        a.send(json!({ "type": "rename-collection", "path": old, "name": "new" }))
            .await;
        a.expect("rename error", |m| {
            m["type"] == "notification"
                && m["kind"] == "error"
                && m["message"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("Could not rename old"))
        })
        .await;
        a.expect("collection still open", |m| {
            is_collection_info(m, Some(&old))
        })
        .await;
        assert_eq!(std::fs::metadata(&old).unwrap().len(), size);
        assert!(!new.exists());
        a.rate(5).await;
        assert_eq!(rating(&old).await, Some(5));
        // Everything the rename sent came before the rating's reply; nothing else failed.
        let errors: Vec<_> = a
            .pending
            .iter()
            .filter(|m| m["type"] == "notification" && m["kind"] == "error")
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Gives `repo` a local bare remote, so that a sync can be `Synced`.
    async fn add_remote(home: &Path, repo: &Path) {
        let remote = home.join(format!(
            "{}.git",
            repo.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir(&remote).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--bare"])
            .current_dir(&remote)
            .status()
            .unwrap();
        assert!(status.success());
        git::set_remote(repo, Some(remote.to_str().unwrap()))
            .await
            .unwrap();
    }

    fn is_git_status(m: &Value, state: &str) -> bool {
        m["type"] == "git-sync-status" && m["state"] == state
    }

    /// Selects `repo` (`resume`: after a lost connection) and waits for it to be reported in
    /// step with its remote.
    async fn select_synced(client: &mut Client, repo: &Path, resume: bool) {
        client
            .send(json!({ "type": "set-repo", "path": repo, "resume": resume }))
            .await;
        client
            .expect("synced", |m| is_git_status(m, "synced"))
            .await;
        client
            .expect("collections", |m| m["type"] == "collections")
            .await;
    }

    #[tokio::test]
    async fn only_a_resuming_page_skips_the_upstream_check() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["music"]).await;
        add_remote(home.path(), &repo).await;
        let mut a = Client::connect(port).await;
        select_synced(&mut a, &repo, false).await;

        // A page opened (or switching repos) checks again,
        let mut b = Client::connect(port).await;
        b.send(json!({ "type": "set-repo", "path": &repo })).await;
        let status = b.expect("status", |m| m["type"] == "git-sync-status").await;
        assert!(is_git_status(&status, "syncing"), "{status}");
        b.expect("synced", |m| is_git_status(m, "synced")).await;
        // and one resuming doesn't.
        let mut c = Client::connect(port).await;
        c.send(json!({ "type": "set-repo", "path": &repo, "resume": true }))
            .await;
        let status = c.expect("status", |m| m["type"] == "git-sync-status").await;
        assert!(is_git_status(&status, "synced"), "{status}");
    }

    #[tokio::test]
    async fn reselecting_a_repo_in_step_lists_it_after_a_sync_under_way() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["original"]).await;
        add_remote(home.path(), &repo).await;
        let mut a = Client::connect(port).await;
        select_synced(&mut a, &repo, false).await;

        // As if another session's sync were applying an upstream rename.
        let guard = git::lock_repository(&repo).await;
        let mut b = Client::connect(port).await;
        b.send(json!({ "type": "set-repo", "path": &repo, "resume": true }))
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::rename(repo.join("original.db"), repo.join("renamed.db")).unwrap();
        drop(guard);

        let renamed = repo.join("renamed.db");
        let list = b
            .expect("collections", |m| m["type"] == "collections")
            .await;
        assert!(is_collection_list(&list, &[&renamed]), "{list}");
    }

    #[tokio::test]
    async fn reselecting_a_repo_with_pending_changes_reports_them_and_their_sync() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["music"]).await;
        add_remote(home.path(), &repo).await;
        let mut a = Client::connect(port).await;
        select_synced(&mut a, &repo, false).await;
        a.send(json!({ "type": "create-collection", "name": "fresh" }))
            .await;
        a.expect("local changes", |m| is_git_status(m, "local-changes"))
            .await;
        drop(a);

        // A reconnect: in step before the change, which still waits for its sync.
        let mut b = Client::connect(port).await;
        b.send(json!({ "type": "set-repo", "path": &repo, "resume": true }))
            .await;
        let status = b.expect("status", |m| m["type"] == "git-sync-status").await;
        assert!(is_git_status(&status, "local-changes"), "{status}");

        // The scheduled sync's outcome reaches it, though another session scheduled it.
        announce_repo_status(
            &repo,
            git::SyncReport {
                state: crate::message::GitSyncState::Error,
                message: "push failed".into(),
                retryable: true,
            },
        );
        b.expect("scheduled sync's outcome", |m| {
            is_git_status(m, "error") && m["message"] == "push failed"
        })
        .await;
        cancel_scheduled_sync(&repo);
    }

    #[tokio::test]
    async fn switching_to_a_repo_in_step_leaves_the_previous_repos_sync_behind() {
        let home = tempfile::tempdir().unwrap();
        let (fast, port) = start_backend(home.path(), &["music"]).await;
        add_remote(home.path(), &fast).await;
        let slow = fast.parent().unwrap().join("slow");
        git::init_if_needed(&slow).await.unwrap();
        let mut a = Client::connect(port).await;
        select_synced(&mut a, &fast, false).await;

        // A fetch that takes a while, then fails.
        git::set_remote(&slow, Some("ssh://stereo.invalid/music.git"))
            .await
            .unwrap();
        let status = std::process::Command::new("git")
            .args(["config", "core.sshCommand", "sleep 2; false"])
            .current_dir(&slow)
            .status()
            .unwrap();
        assert!(status.success());
        a.send(json!({ "type": "set-repo", "path": &slow })).await;
        a.expect("syncing", |m| is_git_status(m, "syncing")).await;
        a.pending.clear();
        select_synced(&mut a, &fast, true).await;

        // Its sync isn't the one under way, and its outcome isn't this repo's.
        a.send(json!({ "type": "retry-git-sync" })).await;
        a.expect("retry", |m| {
            is_git_status(m, "syncing") && m["message"] == "Synchronizing repository"
        })
        .await;
        a.expect("retried", |m| is_git_status(m, "synced")).await;
        a.pending.clear();
        // Long enough for the other repo's sync to fail.
        tokio::time::sleep(Duration::from_secs(3)).await;
        a.send(json!({ "type": "heartbeat", "timestamp": 1 })).await;
        a.expect("heartbeat", |m| m["type"] == "heartbeat").await;
        let failed = a.pending.iter().find(|m| {
            m["type"] == "notification" && m["message"] == "Repository sync already in progress"
                || m["type"] == "git-sync-status" && m["state"] != "synced"
        });
        assert!(failed.is_none(), "{failed:?}");
    }

    #[tokio::test]
    async fn sets_the_remote_of_the_named_repo() {
        let home = tempfile::tempdir().unwrap();
        let (repo, port) = start_backend(home.path(), &["music"]).await;
        let remote = home.path().join("remote.git");
        std::fs::create_dir(&remote).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--bare"])
            .current_dir(&remote)
            .status()
            .unwrap();
        assert!(status.success());
        let remote = remote.to_str().unwrap();

        // A session that hasn't selected a repo yet, as right after a reconnect.
        let mut a = Client::connect(port).await;
        a.send(json!({ "type": "set-git-remote", "id": 1, "repo": repo, "url": remote }))
            .await;
        a.expect("reply", |m| {
            m["type"] == "set-git-remote-reply" && m["id"] == 1 && m["url"] == remote
        })
        .await;
        assert_eq!(git::get_remote(&repo).await.as_deref(), Some(remote));

        // Only a repo the client can pick, not e.g. the directory holding them.
        let repos_dir = repo.parent().unwrap();
        a.send(json!({ "type": "set-git-remote", "id": 2, "repo": repos_dir, "url": remote }))
            .await;
        a.expect("error reply", |m| {
            m["type"] == "error-reply" && m["id"] == 2
        })
        .await;
        assert_eq!(git::get_remote(repos_dir).await, None);
    }
}
