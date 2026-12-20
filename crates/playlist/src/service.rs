//! Playlist job orchestration.
//!
//! One job = one playlist. Each track walks
//! `pending → searching → matched → downloading → completed|failed`, and every
//! state change is persisted, so the WebUI, an agent, and a restarted core all
//! see the same picture.
//!
//! Concurrency is capped in two places: a per-playlist chunk size
//! (`concurrent_downloads`) and a service-wide semaphore shared by all
//! playlists — a Soulseek client that floods the network gets banned, so the
//! global cap is the one that matters.

use crate::matching::{basename, folder_for, order_tries, select_best};
use crate::model::{
    summarize, IgnoredPeer, Playlist, PlaylistId, PlaylistOptions, PlaylistState, PlaylistTrack,
    RetryMode, SourceKind, TrackCandidate, TrackState,
};
use crate::resolve::{self, ResolverConfig};
use crate::text::scrub_title;
use agpeer_common::{
    AddTransferRequest, Backend, Error, SearchBackend, SearchRequest, SearchResult,
    TransferBackend, TransferState,
};
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

/// How many query variants a track gets before it is declared unmatched.
const QUERY_ATTEMPTS: usize = 2;

/// Persistence for playlist jobs.
#[async_trait]
pub trait PlaylistRepo: Send + Sync {
    /// Insert or update a playlist and its tracks.
    async fn upsert(&self, playlist: &Playlist) -> Result<(), Error>;
    async fn get(&self, id: &PlaylistId) -> Result<Option<Playlist>, Error>;
    /// All playlists, most recently updated first.
    async fn list(&self) -> Result<Vec<Playlist>, Error>;
    async fn delete(&self, id: &PlaylistId) -> Result<(), Error>;
}

/// Where job events go (the core's event bus, in production).
pub trait EventSink: Send + Sync {
    fn publish(&self, kind: &str, payload: Value);
}

/// Runtime knobs read from config/runtime settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceLimits {
    pub resolver: ResolverConfig,
    /// Global cap on tracks processed at once across every playlist.
    pub max_concurrent: usize,
    /// How often a running peer transfer is re-checked.
    pub poll_interval_secs: u64,
}

impl Default for ServiceLimits {
    fn default() -> Self {
        Self {
            resolver: ResolverConfig::default(),
            max_concurrent: 4,
            poll_interval_secs: 3,
        }
    }
}

/// Request to create a playlist job.
#[derive(Debug, Clone)]
pub struct CreatePlaylistRequest {
    /// Link, pasted list, or path to a list file.
    pub source: String,
    /// Override source detection.
    pub kind: Option<SourceKind>,
    pub name: Option<String>,
    pub options: PlaylistOptions,
    /// Start downloading as soon as the track list is resolved.
    pub start: bool,
}

#[derive(Clone, Default)]
struct Backends {
    search: Option<Arc<dyn SearchBackend>>,
    transfer: Option<Arc<dyn TransferBackend>>,
}

/// A registered search backend paired with the transfer backend it feeds.
type BackendPair = (Arc<dyn SearchBackend>, Arc<dyn TransferBackend>);

/// One peer's recent behaviour, as seen by the whole service.
#[derive(Debug, Clone)]
struct PeerRecord {
    /// Attempts that failed since the peer last delivered something.
    failures: u32,
    /// When the peer was last asked.
    last_attempt: Instant,
    /// `Some` while it is on a timeout.
    ignored_until: Option<Instant>,
}

/// Peers that keep failing, with the moment they become eligible again.
///
/// Service-wide and in memory on purpose: a saturated peer is bad for every
/// track and every job, and "unreachable ten minutes ago" says nothing about a
/// run next week. A restart clears the table, which is the right default — the
/// network may have changed while the core was down.
#[derive(Default)]
struct PeerTimeouts {
    peers: Mutex<HashMap<String, PeerRecord>>,
}

impl PeerTimeouts {
    /// Record one failed attempt. Returns the timeout length when this attempt
    /// crossed the threshold and the peer was put on a timeout.
    ///
    /// `decisive` means the attempt proved something about the *peer* rather
    /// than about one file (it could not be reached at all), which takes a
    /// single strike: an offline user is not going to answer on the next file
    /// either.
    async fn record_failure(
        &self,
        username: &str,
        opts: &PlaylistOptions,
        decisive: bool,
    ) -> Option<u64> {
        if opts.peer_ignore_failures == 0 || opts.peer_ignore_secs == 0 {
            return None;
        }
        let now = Instant::now();
        let mut peers = self.peers.lock().await;
        let record = peers
            .entry(username.to_string())
            .or_insert_with(|| PeerRecord {
                failures: 0,
                last_attempt: now,
                ignored_until: None,
            });
        // A timeout that has run out is over: clear it with its strikes,
        // otherwise the peer could never be timed out a second time.
        if record.ignored_until.is_some_and(|until| until <= now) {
            record.ignored_until = None;
            record.failures = 0;
        }
        // A strike from before the current window is stale too: only *repeated*
        // failure, close together, means the peer is the problem.
        let stale = now.saturating_duration_since(record.last_attempt)
            > Duration::from_secs(opts.peer_ignore_secs);
        if stale {
            record.failures = 0;
        }
        record.failures = record.failures.saturating_add(1);
        record.last_attempt = now;
        let threshold = if decisive {
            1
        } else {
            opts.peer_ignore_failures
        };
        if record.failures >= threshold && record.ignored_until.is_none() {
            record.ignored_until = Some(now + Duration::from_secs(opts.peer_ignore_secs));
            return Some(opts.peer_ignore_secs);
        }
        None
    }

    /// A peer that delivered clears its record: whatever was wrong with it is
    /// not true any more.
    async fn record_success(&self, username: &str) {
        self.peers.lock().await.remove(username);
    }

    /// Peers on a timeout right now, the soonest to expire first.
    async fn ignored(&self) -> Vec<IgnoredPeer> {
        let now = Instant::now();
        let mut peers = self.peers.lock().await;
        peers.retain(|_, record| {
            if record.ignored_until.is_some_and(|until| until <= now) {
                // Window over: forget the strikes with it.
                record.ignored_until = None;
                record.failures = 0;
            }
            true
        });
        let mut out: Vec<IgnoredPeer> = peers
            .iter()
            .filter_map(|(username, record)| {
                let until = record.ignored_until?;
                Some(IgnoredPeer {
                    username: username.clone(),
                    failures: record.failures,
                    remaining_secs: until.saturating_duration_since(now).as_secs(),
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a.remaining_secs
                .cmp(&b.remaining_secs)
                .then_with(|| a.username.cmp(&b.username))
        });
        out
    }

    /// Whether this peer is on a timeout right now.
    async fn is_ignored(&self, username: &str) -> bool {
        let now = Instant::now();
        self.peers
            .lock()
            .await
            .get(username)
            .and_then(|record| record.ignored_until)
            .is_some_and(|until| until > now)
    }

    /// The soonest moment any timed-out peer becomes eligible again.
    async fn earliest_expiry(&self) -> Option<Duration> {
        let now = Instant::now();
        self.peers
            .lock()
            .await
            .values()
            .filter_map(|record| record.ignored_until)
            .map(|until| until.saturating_duration_since(now))
            .min()
    }

    /// Forget every timeout. Returns how many peers were on one.
    async fn clear(&self) -> usize {
        let mut peers = self.peers.lock().await;
        let cleared = peers.values().filter(|r| r.ignored_until.is_some()).count();
        peers.clear();
        cleared
    }
}

/// Why one track attempt did not produce a file.
enum TrackFailure {
    /// The user stopped the job: not an error, just stop.
    Stopped,
    /// The attempt failed. `unreachable` marks the case where the *peer* could
    /// not be reached at all (offline, firewalled, no address from the server):
    /// that says nothing about this file and everything about the user being
    /// away, so it is acted on differently.
    Message { message: String, unreachable: bool },
}

impl TrackFailure {
    /// A failure about the transfer or the file, not about the peer's
    /// reachability.
    fn message(message: impl Into<String>) -> Self {
        TrackFailure::Message {
            message: message.into(),
            unreachable: false,
        }
    }

    /// A failure reported by the backend: an unreachable peer is recognised by
    /// its own error variant rather than by its wording.
    fn from_error(e: Error) -> Self {
        TrackFailure::Message {
            message: e.to_string(),
            unreachable: matches!(e, Error::PeerUnavailable(_)),
        }
    }
}

/// The playlist service: resolves sources and drives jobs.
pub struct PlaylistService {
    repo: Arc<dyn PlaylistRepo>,
    events: Arc<dyn EventSink>,
    backends: RwLock<Backends>,
    limits: RwLock<ServiceLimits>,
    gate: RwLock<Arc<Semaphore>>,
    jobs: Mutex<HashMap<PlaylistId, Arc<AtomicBool>>>,
    /// Serializes read-modify-write cycles so parallel track updates cannot
    /// clobber each other's progress.
    write_lock: Mutex<()>,
    /// Peers that kept failing, shared by every job.
    peers: PeerTimeouts,
}

impl PlaylistService {
    pub fn new(
        repo: Arc<dyn PlaylistRepo>,
        events: Arc<dyn EventSink>,
        limits: ServiceLimits,
    ) -> Arc<Self> {
        let permits = limits.max_concurrent.max(1);
        Arc::new(Self {
            repo,
            events,
            backends: RwLock::new(Backends::default()),
            limits: RwLock::new(limits),
            gate: RwLock::new(Arc::new(Semaphore::new(permits))),
            jobs: Mutex::new(HashMap::new()),
            write_lock: Mutex::new(()),
            peers: PeerTimeouts::default(),
        })
    }

    /// Current runtime knobs.
    pub fn limits(&self) -> ServiceLimits {
        self.limits
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replace runtime knobs. A changed global concurrency takes effect for
    /// jobs started after the change; running jobs finish with the old gate.
    pub fn set_limits(&self, limits: ServiceLimits) {
        let changed = self.limits().max_concurrent != limits.max_concurrent;
        let permits = limits.max_concurrent.max(1);
        *self.limits.write().unwrap_or_else(|e| e.into_inner()) = limits;
        if changed {
            *self.gate.write().unwrap_or_else(|e| e.into_inner()) =
                Arc::new(Semaphore::new(permits));
        }
    }

    /// Register (or replace) the Soulseek backends the service drives.
    /// `None` leaves the current registration untouched.
    pub fn set_backends(
        &self,
        search: Option<Arc<dyn SearchBackend>>,
        transfer: Option<Arc<dyn TransferBackend>>,
    ) {
        let mut backends = self.backends.write().unwrap_or_else(|e| e.into_inner());
        if search.is_some() {
            backends.search = search;
        }
        if transfer.is_some() {
            backends.transfer = transfer;
        }
    }

    fn backend_pair(&self) -> Result<BackendPair, Error> {
        let backends = self
            .backends
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let search = backends.search.ok_or(Error::BackendUnavailable)?;
        let transfer = backends.transfer.ok_or(Error::BackendUnavailable)?;
        Ok((search, transfer))
    }

    fn gate(&self) -> Arc<Semaphore> {
        self.gate.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Peers currently on a timeout because they kept failing.
    pub async fn ignored_peers(&self) -> Vec<IgnoredPeer> {
        self.peers.ignored().await
    }

    /// Forget every peer timeout, so all peers are eligible again.
    pub async fn clear_ignored_peers(&self) -> usize {
        let cleared = self.peers.clear().await;
        if cleared > 0 {
            self.events
                .publish("playlist.peer.cleared", json!({ "peers": cleared }));
        }
        cleared
    }

    /// Ids of playlists whose job is currently running.
    pub async fn running(&self) -> Vec<PlaylistId> {
        self.jobs.lock().await.keys().copied().collect()
    }

    /// Resolve a source into a track list without creating a job.
    pub async fn preview(
        &self,
        source: &str,
        kind: SourceKind,
        scrub: Option<&Regex>,
    ) -> Result<Vec<PlaylistTrack>, Error> {
        Ok(self.resolve_source(source, kind, scrub).await?.tracks)
    }

    /// Resolve a source, keeping the title the source carries (used to name and
    /// file the job when the caller did not name it).
    pub async fn resolve_source(
        &self,
        source: &str,
        kind: SourceKind,
        scrub: Option<&Regex>,
    ) -> Result<resolve::ResolvedSource, Error> {
        let classifier = self.limits().resolver;
        resolve::resolve_with_title(source, kind, &classifier, scrub).await
    }

    // ---------------------------------------------------------------- jobs

    pub async fn list(&self) -> Result<Vec<Playlist>, Error> {
        self.repo.list().await
    }

    pub async fn get(&self, id: &PlaylistId) -> Result<Playlist, Error> {
        self.repo.get(id).await?.ok_or(Error::PlaylistNotFound)
    }

    /// Resolve a source and create a job (starting it when requested).
    pub async fn create(
        self: &Arc<Self>,
        request: CreatePlaylistRequest,
    ) -> Result<Playlist, Error> {
        let kind = request
            .kind
            .unwrap_or_else(|| resolve::classify_source(&request.source));
        let scrub = compile_scrub(request.options.title_scrub_regex.as_deref())?;
        let resolved = self
            .resolve_source(&request.source, kind, scrub.as_ref())
            .await?;
        let name = request
            .name
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            // A Spotify playlist (or a yt-dlp document) names itself, which also
            // becomes its library folder.
            .or_else(|| resolved.title.clone())
            .unwrap_or_else(|| default_name(&request.source, kind, resolved.tracks.len()));
        let playlist = Playlist::new(
            name,
            request.source.clone(),
            kind,
            request.options.clone(),
            resolved.tracks,
        );
        self.repo.upsert(&playlist).await?;
        self.events.publish(
            "playlist.created",
            json!({
                "id": playlist.id,
                "name": playlist.name,
                "source_kind": kind.as_str(),
                "tracks": playlist.tracks.len(),
            }),
        );
        if request.start {
            return self.start(&playlist.id).await;
        }
        Ok(playlist)
    }

    /// Start (or resume) the job for `id`.
    pub async fn start(self: &Arc<Self>, id: &PlaylistId) -> Result<Playlist, Error> {
        {
            let jobs = self.jobs.lock().await;
            if jobs.contains_key(id) {
                return Err(Error::InvalidState(
                    "playlist job is already running".into(),
                ));
            }
        }
        let (_, transfer) = self.backend_pair()?;
        let mut playlist = self.get(id).await?;

        // Reconcile leftovers from an interrupted run before queueing new work.
        reset_stale_tracks(&mut playlist, &transfer).await;
        playlist.state = PlaylistState::Running;
        playlist.error = None;
        playlist.updated_at = Utc::now();
        self.repo.upsert(&playlist).await?;

        let pending = playlist
            .tracks
            .iter()
            .filter(|track| track.state == TrackState::Pending)
            .count();
        let stop = Arc::new(AtomicBool::new(false));
        self.jobs.lock().await.insert(*id, stop.clone());
        self.events.publish(
            "playlist.started",
            json!({ "id": id, "pending": pending, "tracks": playlist.tracks.len() }),
        );

        let service = Arc::clone(self);
        let job_id = *id;
        tokio::spawn(async move {
            service.drive(job_id, stop).await;
        });

        Ok(playlist)
    }

    /// Ask a running job to stop. In-flight peer transfers are left alone —
    /// nothing is cancelled or deleted behind the user's back.
    pub async fn stop(&self, id: &PlaylistId) -> Result<Playlist, Error> {
        let mut playlist = self.get(id).await?;
        let flag = self.jobs.lock().await.get(id).cloned();
        match flag {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                // The job task persists the final state; answer optimistically.
                playlist.state = PlaylistState::Stopped;
                playlist.updated_at = Utc::now();
                self.events.publish("playlist.stopped", json!({ "id": id }));
            }
            None => {
                playlist.state = PlaylistState::Stopped;
                playlist.updated_at = Utc::now();
                self.repo.upsert(&playlist).await?;
                self.events.publish("playlist.stopped", json!({ "id": id }));
            }
        }
        Ok(playlist)
    }

    /// Reset failed tracks (all of them, or one) and start again.
    ///
    /// `mode` decides what "retry" means for the tracks it touches: `Strict`
    /// keeps the job's format filter, `Highest` clears it so a track with no
    /// file in the wanted format still gets the best-quality file on the
    /// network. The two are mutually exclusive per track, so pressing the plain
    /// retry after a quality retry puts the configured format back.
    pub async fn retry(
        self: &Arc<Self>,
        id: &PlaylistId,
        only_track: Option<u32>,
        mode: RetryMode,
    ) -> Result<Playlist, Error> {
        {
            let _guard = self.write_lock.lock().await;
            let mut playlist = self.get(id).await?;
            let mut reset = 0usize;
            for track in playlist.tracks.iter_mut() {
                let targeted = match only_track {
                    Some(index) => index == track.index,
                    None => true,
                };
                if targeted && track.state == TrackState::Failed {
                    track.state = TrackState::Pending;
                    track.error = None;
                    track.attempts = 0;
                    track.any_format = mode.relaxes_format();
                    reset += 1;
                }
            }
            if reset == 0 {
                return Err(Error::InvalidState("no failed tracks to retry".into()));
            }
            if playlist.state == PlaylistState::Running {
                return Err(Error::InvalidState(
                    "playlist job is still running; stop it before retrying".into(),
                ));
            }
            playlist.state = PlaylistState::Ready;
            playlist.error = None;
            playlist.updated_at = Utc::now();
            self.repo.upsert(&playlist).await?;
        }
        self.start(id).await
    }

    /// Delete a job. Downloaded files are never touched.
    pub async fn delete(&self, id: &PlaylistId) -> Result<(), Error> {
        // Resolve first so deleting an unknown job is a typed
        // `PlaylistNotFound` (matching the transfer endpoints) instead of a
        // silent success that hides a stale id.
        self.get(id).await?;
        if let Some(flag) = self.jobs.lock().await.get(id).cloned() {
            flag.store(true, Ordering::SeqCst);
        }
        self.repo.delete(id).await?;
        self.events.publish("playlist.removed", json!({ "id": id }));
        Ok(())
    }

    /// Startup reconciliation: a job that was running when the process died
    /// cannot be running now. Its tracks go back to `pending` so an explicit
    /// start resumes exactly where it stopped (delivered files are recognised
    /// and not re-downloaded).
    pub async fn reconcile(&self) -> Result<usize, Error> {
        let mut changed = 0usize;
        for mut playlist in self.repo.list().await? {
            if playlist.state != PlaylistState::Running {
                continue;
            }
            for track in playlist.tracks.iter_mut() {
                if matches!(
                    track.state,
                    TrackState::Searching | TrackState::Matched | TrackState::Downloading
                ) {
                    track.state = TrackState::Pending;
                    track.error = None;
                }
            }
            playlist.state = PlaylistState::Stopped;
            playlist.error =
                Some("interrupted by an agent restart; start the playlist to resume".into());
            playlist.updated_at = Utc::now();
            self.repo.upsert(&playlist).await?;
            changed += 1;
        }
        Ok(changed)
    }

    // --------------------------------------------------------------- driving

    async fn drive(self: Arc<Self>, id: PlaylistId, stop: Arc<AtomicBool>) {
        let mut rounds_left = self
            .get(&id)
            .await
            .map(|playlist| playlist.options.auto_retry_rounds)
            .unwrap_or(0);

        let (state, error) = loop {
            let result = self.run_tracks(&id, &stop).await;
            if stop.load(Ordering::SeqCst) {
                break (PlaylistState::Stopped, None);
            }
            match result {
                Err(e) => break (PlaylistState::Failed, Some(e.to_string())),
                Ok(state) => {
                    // Tracks that failed *because a peer failed them* get
                    // another round by themselves once the peer's timeout is
                    // up: the network is not static, and an agent should not
                    // have to press retry to find that out. The wait is the
                    // existing peer timeout, so nothing new is invented for it.
                    let wait = if rounds_left > 0 && state != PlaylistState::Completed {
                        self.peers.earliest_expiry().await
                    } else {
                        None
                    };
                    let failed = match wait {
                        Some(_) => self.retryable_tracks(&id).await,
                        None => Vec::new(),
                    };
                    let (Some(wait), false) = (wait, failed.is_empty()) else {
                        break (state, None);
                    };
                    rounds_left -= 1;
                    self.events.publish(
                        "playlist.auto_retry",
                        json!({
                            "id": id,
                            "failed": failed.len(),
                            "wait_secs": wait.as_secs(),
                            "rounds_left": rounds_left,
                        }),
                    );
                    tracing::info!(
                        playlist = %id, failed = failed.len(), wait_secs = wait.as_secs(),
                        "waiting out the peers that failed this job, then retrying its tracks"
                    );
                    if !self.wait_out(wait, &stop).await {
                        break (PlaylistState::Stopped, None);
                    }
                    self.requeue_tracks(&id, &failed).await;
                }
            }
        };

        {
            let _guard = self.write_lock.lock().await;
            if let Ok(Some(mut playlist)) = self.repo.get(&id).await {
                playlist.state = state;
                if error.is_some() {
                    playlist.error = error.clone();
                }
                playlist.updated_at = Utc::now();
                let counts = playlist.counts();
                if let Err(e) = self.repo.upsert(&playlist).await {
                    tracing::warn!(playlist = %id, error = %e, "failed to persist playlist result");
                }
                let kind = match state {
                    PlaylistState::Failed => "playlist.failed",
                    PlaylistState::Stopped => "playlist.stopped",
                    _ => "playlist.completed",
                };
                self.events.publish(
                    kind,
                    json!({
                        "id": id,
                        "state": state.as_str(),
                        "completed": counts.completed,
                        "failed": counts.failed,
                        "total": counts.total,
                        "error": error,
                    }),
                );
            }
        }

        self.jobs.lock().await.remove(&id);
        tracing::info!(playlist = %id, state = %state, "playlist job finished");
    }

    async fn run_tracks(
        self: &Arc<Self>,
        id: &PlaylistId,
        stop: &Arc<AtomicBool>,
    ) -> Result<PlaylistState, Error> {
        // Fail fast (and loudly) when no Soulseek backend is registered.
        self.backend_pair()?;

        let playlist = self.get(id).await?;
        let options = playlist.options.clone();
        let pending: Vec<u32> = playlist
            .tracks
            .iter()
            .filter(|track| track.state == TrackState::Pending)
            .map(|track| track.index)
            .collect();
        if pending.is_empty() {
            return Ok(summarize(&playlist.tracks, stop.load(Ordering::SeqCst)));
        }

        let concurrency = options.concurrent_downloads.max(1);
        for chunk in pending.chunks(concurrency) {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let mut set: JoinSet<()> = JoinSet::new();
            for index in chunk {
                let service = Arc::clone(self);
                let job_id = *id;
                let stop = Arc::clone(stop);
                let index = *index;
                set.spawn(async move {
                    service.run_track(&job_id, index, &stop).await;
                });
            }
            while set.join_next().await.is_some() {}
        }

        let playlist = self.get(id).await?;
        Ok(summarize(&playlist.tracks, stop.load(Ordering::SeqCst)))
    }

    async fn run_track(self: &Arc<Self>, id: &PlaylistId, index: u32, stop: &Arc<AtomicBool>) {
        let Ok(_permit) = self.gate().acquire_owned().await else {
            return;
        };
        let (search, transfer) = match self.backend_pair() {
            Ok(pair) => pair,
            Err(e) => {
                self.fail_track(id, index, e.to_string()).await;
                return;
            }
        };
        let Some(track) = self.track_snapshot(id, index).await else {
            return;
        };
        let (options, playlist_name) = match self.get(id).await {
            Ok(playlist) => (playlist.options, playlist.name),
            Err(e) => {
                self.fail_track(id, index, e.to_string()).await;
                return;
            }
        };
        // Resolved once per track: in the default mode the whole job files into
        // one folder named after the playlist.
        let folder = folder_for(options.folder_mode, &playlist_name, &track);
        // Already on disk from an earlier interrupted run? Do not re-download.
        if let Some(path) = existing_file(&options, &track) {
            self.complete_track(id, index, path).await;
            return;
        }

        // One search per query variant, and the variant can be widened once
        // mid-track: `artist title` first, then `title` alone. Widening happens
        // when the variant produced nothing usable — no acceptable candidate,
        // or candidates that all turned out to be offline/firewalled — because
        // a different query surfaces different sharers.
        let mut attempt = 0usize;
        let mut widened = false;
        loop {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let query = build_query(&track, attempt);
            if query.is_empty() {
                self.fail_track(id, index, "no search was performed".into())
                    .await;
                return;
            }
            self.update_track(id, index, |track| {
                track.state = TrackState::Searching;
                track.query = Some(query.clone());
                track.attempts = attempt as u32 + 1;
                track.error = None;
            })
            .await;
            self.events.publish(
                "playlist.track.searching",
                json!({ "id": id, "index": index, "query": query, "label": track.label() }),
            );

            let results = match self.collect(&search, &track, &options, &query, stop).await {
                Ok(results) => results,
                Err(e) => {
                    self.fail_track(id, index, e.to_string()).await;
                    return;
                }
            };

            let scored = select_best(&track, &results, &options);
            let candidates = scored.candidates.clone();
            let selected = scored.best.clone();
            self.update_track(id, index, |track| {
                track.candidates = candidates;
                track.selected = selected;
            })
            .await;

            let Some(best) = scored.best.clone() else {
                // Nothing acceptable from this query: ask a wider one before
                // giving up on the track.
                if let Some(next) = widen(&track, attempt, &query, widened) {
                    widened = true;
                    attempt = next;
                    continue;
                }
                let reason = match options.normalized_format() {
                    Some(format) if !track.any_format => format!(
                        "no {format} match found ({} results, {} passed the filters)",
                        scored.considered, scored.accepted
                    ),
                    // A relaxed track never promised a container, so the message
                    // must not blame one.
                    _ => format!(
                        "no match found in any format ({} results, {} passed the filters)",
                        scored.considered, scored.accepted
                    ),
                };
                self.fail_track(id, index, reason).await;
                return;
            };

            // Try the best candidate first, then the next-best peers: a peer that
            // refuses or dies must not fail the track.
            let best_id = best.result_id;
            let mut tries: Vec<TrackCandidate> = vec![best];
            tries.extend(
                scored
                    .candidates
                    .iter()
                    .filter(|candidate| candidate.result_id != best_id)
                    .cloned(),
            );
            // Best match leads; near-ties prefer a peer that can serve now.
            let ordered = order_tries(tries);
            // One attempt per peer: `max_peer_retries` counts *peers*, and a peer
            // who happens to share five files of the same track must not eat the
            // whole budget. Without this, a single saturated user ends up "primary"
            // for every track and fails them all without the other peers being
            // asked even once.
            let mut seen_peers: HashSet<String> = HashSet::new();
            let deduped: Vec<TrackCandidate> = ordered
                .into_iter()
                .filter(|candidate| seen_peers.insert(candidate.username.clone()))
                .collect();
            // Peers on a timeout go last and are skipped entirely while a candidate
            // that has not been failing is available. When every candidate is on a
            // timeout the track still gets its best shot rather than failing on
            // principle.
            let mut eligible: Vec<TrackCandidate> = Vec::new();
            let mut timed_out: Vec<TrackCandidate> = Vec::new();
            for candidate in deduped {
                if self.peers.is_ignored(&candidate.username).await {
                    timed_out.push(candidate);
                } else {
                    eligible.push(candidate);
                }
            }
            let tries: Vec<TrackCandidate> = eligible.into_iter().chain(timed_out).collect();
            let max_tries = (options.max_peer_retries as usize + 1).min(tries.len());

            // One budget for the whole track, shared across peers, so a run of
            // dead peers cannot keep a track alive indefinitely.
            let total_budget = Duration::from_secs(options.track_timeout_secs.max(30));
            let started_at = Instant::now();
            let mut tried: Vec<String> = Vec::new();
            let mut last_error = String::from("no peer accepted the download");
            // Counted apart from each other: a track whose every attempt was an
            // unreachable peer is worth a wider search, one that was refused is not.
            let mut unreachable_peers = 0usize;
            let mut other_failures = 0usize;
            for candidate in tries.into_iter().take(max_tries) {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let remaining = total_budget.saturating_sub(started_at.elapsed());
                if remaining.is_zero() {
                    break;
                }
                match self
                    .download(
                        id,
                        index,
                        &track,
                        &candidate,
                        &options,
                        &transfer,
                        stop,
                        remaining,
                        folder.as_deref(),
                    )
                    .await
                {
                    Ok(()) => {
                        self.peers.record_success(&candidate.username).await;
                        return;
                    }
                    Err(TrackFailure::Stopped) => return,
                    Err(TrackFailure::Message {
                        message,
                        unreachable,
                    }) => {
                        tracing::info!(
                            playlist = %id, index, peer = %candidate.username, error = %message,
                            "peer attempt failed; trying the next candidate"
                        );
                        tried.push(format!("{}: {message}", candidate.username));
                        if unreachable {
                            unreachable_peers += 1;
                        } else {
                            other_failures += 1;
                        }
                        // An unreachable peer takes a single strike: it proved
                        // something about the *peer*, not about this file.
                        if let Some(seconds) = self
                            .peers
                            .record_failure(&candidate.username, &options, unreachable)
                            .await
                        {
                            tracing::info!(
                                playlist = %id, peer = %candidate.username, seconds,
                                "peer timed out after repeated failures"
                            );
                            self.events.publish(
                                "playlist.peer.timed_out",
                                json!({
                                    "id": id,
                                    "index": index,
                                    "username": candidate.username,
                                    "seconds": seconds,
                                    "reason": message,
                                }),
                            );
                        }
                        // Make the swap visible while it happens: the track keeps
                        // its `downloading` state but carries why the peer was
                        // dropped, so the UI shows movement instead of a stall.
                        if tried.len() < max_tries {
                            self.update_track(id, index, |track| {
                                track.error = Some(format!(
                                    "{}: {}; trying the next peer",
                                    candidate.username, message
                                ));
                            })
                            .await;
                            self.events.publish(
                                "playlist.track.retrying",
                                json!({
                                    "id": id,
                                    "index": index,
                                    "label": track.label(),
                                    "username": candidate.username,
                                    "error": message,
                                    "attempt": tried.len(),
                                    "max_attempts": max_tries,
                                }),
                            );
                        }
                        last_error = message;
                    }
                }
            }
            // Every candidate we could find is offline or firewalled: that is not
            // "this track does not exist", it is "the peers who have it are away".
            // Ask a wider query before giving the track up — and, because such a
            // failure is decisive, each of those peers is already on a timeout, so
            // the job's automatic retry will come back to this track when they are
            // eligible again.
            if unreachable_peers > 0 && other_failures == 0 {
                if let Some(next) = widen(&track, attempt, &query, widened) {
                    widened = true;
                    attempt = next;
                    tracing::info!(
                        playlist = %id, index, unreachable = unreachable_peers,
                        "every candidate was unreachable; widening the search"
                    );
                    continue;
                }
            }
            // Say which peers were tried and why each was dropped: that is the
            // difference between "no flac on the network" and "every peer queued
            // us" — and a *single* peer is named too, or the one user who blocks
            // a track stays anonymous.
            let reason = if tried.is_empty() {
                last_error
            } else {
                truncate_message(&format!(
                    "tried {} peer{}: {}",
                    tried.len(),
                    if tried.len() == 1 { "" } else { "s" },
                    tried.join("; ")
                ))
            };
            self.fail_track(id, index, reason).await;
            return;
        }
    }

    /// Search, wait for the first wave of peers, and stop the search.
    async fn collect(
        &self,
        search: &Arc<dyn SearchBackend>,
        track: &PlaylistTrack,
        options: &PlaylistOptions,
        query: &str,
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<SearchResult>, Error> {
        let request = SearchRequest {
            backend: Backend::Soulseek,
            query: query.to_string(),
            user: None,
            // A relaxed track asks for nothing in particular, so the backend
            // must not filter the peers' offers by extension.
            extension: if track.any_format {
                None
            } else {
                options.normalized_format()
            },
            min_size: None,
            max_results: 1000,
        };
        let search_id = search.search(request).await?;
        let deadline = Instant::now() + Duration::from_secs(options.search_timeout_secs.max(1));
        let mut collected: Vec<SearchResult> = Vec::new();

        loop {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            if let Ok(results) = search.results(&search_id).await {
                collected = results;
            }
            if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
                break;
            }
            // Early exit once a strong candidate exists in a decent sample from
            // several peers: no point holding the peer-connection budget for a
            // full window. One prolific sharer can answer with ten near-tied
            // files (album, greatest hits, live) by itself; stopping on those
            // leaves the track a single peer to ask, and a refusal then fails
            // the track while other peers were still answering.
            if collected.len() >= 10 {
                let peers: HashSet<&str> = collected
                    .iter()
                    .map(|result| result.username.as_str())
                    .collect();
                if peers.len() >= 3 {
                    let scored = select_best(track, &collected, options);
                    if scored
                        .best
                        .as_ref()
                        .is_some_and(|candidate| candidate.score >= 0.92)
                    {
                        break;
                    }
                }
            }
        }

        let _ = search.stop(&search_id).await;
        Ok(collected)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download(
        &self,
        id: &PlaylistId,
        index: u32,
        track: &PlaylistTrack,
        candidate: &TrackCandidate,
        options: &PlaylistOptions,
        transfer: &Arc<dyn TransferBackend>,
        stop: &Arc<AtomicBool>,
        budget: Duration,
        folder: Option<&str>,
    ) -> Result<(), TrackFailure> {
        // `display_name` must be the *delivered file name*: a Soulseek transfer
        // carries no file list, so post-processing resolves the completed file
        // as `<destination>/<display_name>`. The pretty `Artist - Title` label
        // lives in the playlist record and the transfer metadata instead.
        let request = AddTransferRequest {
            backend: Backend::Soulseek,
            source: format!("soulseek:result:{}", candidate.result_id),
            destination: options.destination.clone(),
            display_name: Some(basename(&candidate.filename)),
            file_selection: None,
            metadata: build_metadata(id, index, track, folder),
        };
        let created = transfer
            .add(request)
            .await
            .map_err(TrackFailure::from_error)?;

        let selected = candidate.clone();
        let transfer_id = created.id;
        self.update_track(id, index, |track| {
            track.state = TrackState::Downloading;
            track.selected = Some(selected.clone());
            track.transfer_id = Some(transfer_id);
            track.file = Some(basename(&selected.filename));
            track.error = None;
        })
        .await;
        self.events.publish(
            "playlist.track.matched",
            json!({
                "id": id,
                "index": index,
                "label": track.label(),
                "username": candidate.username,
                "filename": candidate.filename,
                "score": candidate.score,
                "transfer_id": transfer_id,
            }),
        );

        let deadline = Instant::now() + budget;
        let poll = Duration::from_secs(self.limits().poll_interval_secs.max(1));
        // A peer that queues us and never starts (or dies mid-transfer) must
        // not hold the track: no byte progress for this long and we cancel it
        // and try the next candidate.
        let stall_window = Duration::from_secs(options.peer_timeout_secs);
        let mut last_bytes = 0u64;
        let mut last_progress = Instant::now();

        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(TrackFailure::Stopped);
            }
            tokio::time::sleep(poll).await;
            match transfer.get(&transfer_id).await {
                Ok(transfer_state) => match transfer_state.state {
                    TransferState::Completed | TransferState::Ready => {
                        let file = transfer_state
                            .files
                            .first()
                            .map(|file| file.path.clone())
                            .filter(|path| !path.is_empty())
                            .unwrap_or_else(|| {
                                PathBuf::from(&transfer_state.destination)
                                    .join(basename(&candidate.filename))
                                    .to_string_lossy()
                                    .into_owned()
                            });
                        self.complete_track(id, index, file).await;
                        return Ok(());
                    }
                    TransferState::Failed => {
                        return Err(TrackFailure::message(
                            transfer_state
                                .error
                                .unwrap_or_else(|| "transfer failed".into()),
                        ))
                    }
                    TransferState::Cancelled => {
                        return Err(TrackFailure::message("transfer cancelled"))
                    }
                    TransferState::Orphaned => {
                        return Err(TrackFailure::message(
                            "transfer disappeared from the backend",
                        ))
                    }
                    _ => {
                        let bytes = transfer_state.bytes_completed;
                        if bytes > last_bytes {
                            last_bytes = bytes;
                            last_progress = Instant::now();
                        } else if !stall_window.is_zero() && last_progress.elapsed() >= stall_window
                        {
                            // Cancel so the peer cannot deliver hours later,
                            // and drop whatever partial data it produced.
                            let _ = transfer.cancel(&transfer_id, true).await;
                            let _ = transfer.forget(&transfer_id).await;
                            return Err(TrackFailure::message(if last_bytes == 0 {
                                format!(
                                    "peer never started (queued, no data after {}s)",
                                    stall_window.as_secs()
                                )
                            } else {
                                format!(
                                    "peer stalled after {} bytes (no progress for {}s)",
                                    last_bytes,
                                    stall_window.as_secs()
                                )
                            }));
                        }
                    }
                },
                Err(Error::TransferNotFound) => {
                    return Err(TrackFailure::message("transfer not found in the backend"))
                }
                Err(e) => {
                    tracing::debug!(transfer = %transfer_id, error = %e, "transient transfer poll error");
                }
            }
            if Instant::now() >= deadline {
                let _ = transfer.cancel(&transfer_id, true).await;
                let _ = transfer.forget(&transfer_id).await;
                return Err(TrackFailure::message(format!(
                    "track budget of {}s exhausted",
                    options.track_timeout_secs.max(1)
                )));
            }
        }
    }

    // ------------------------------------------------------------- retrying

    /// Indexes of failed tracks worth a second round: the ones that got as far
    /// as a peer (so a peer is what failed them). A track that never found an
    /// acceptable candidate is left alone — repeating that search cannot change
    /// the answer, and only a format decision by the user can.
    async fn retryable_tracks(&self, id: &PlaylistId) -> Vec<u32> {
        self.repo
            .get(id)
            .await
            .ok()
            .flatten()
            .map(|playlist| {
                playlist
                    .tracks
                    .iter()
                    .filter(|track| track.state == TrackState::Failed && track.selected.is_some())
                    .map(|track| track.index)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Wait out a peer timeout, interruptible by the job's stop flag.
    /// Returns false when the job was stopped while waiting.
    async fn wait_out(&self, wait: Duration, stop: &Arc<AtomicBool>) -> bool {
        // Bounded even if a timeout was somehow configured very long.
        let deadline = Instant::now() + wait.min(Duration::from_secs(3_600));
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(remaining.min(Duration::from_secs(1))).await;
        }
        !stop.load(Ordering::SeqCst)
    }

    /// Put tracks back to `pending` for another round, keeping their state
    /// otherwise (a track relaxed by a quality retry stays relaxed).
    async fn requeue_tracks(&self, id: &PlaylistId, indexes: &[u32]) {
        let _guard = self.write_lock.lock().await;
        let Ok(Some(mut playlist)) = self.repo.get(id).await else {
            return;
        };
        let mut requeued = 0usize;
        for track in playlist.tracks.iter_mut() {
            if indexes.contains(&track.index) && track.state == TrackState::Failed {
                track.state = TrackState::Pending;
                track.error = None;
                track.attempts = 0;
                requeued += 1;
            }
        }
        if requeued == 0 {
            return;
        }
        playlist.state = PlaylistState::Running;
        playlist.updated_at = Utc::now();
        if let Err(e) = self.repo.upsert(&playlist).await {
            tracing::warn!(playlist = %id, error = %e, "failed to requeue tracks for auto-retry");
        }
    }

    // ------------------------------------------------------------- persistence

    async fn track_snapshot(&self, id: &PlaylistId, index: u32) -> Option<PlaylistTrack> {
        self.repo.get(id).await.ok().flatten().and_then(|playlist| {
            playlist
                .tracks
                .into_iter()
                .find(|track| track.index == index)
        })
    }

    /// Apply `mutate` to one track and persist the playlist.
    async fn update_track<F>(&self, id: &PlaylistId, index: u32, mutate: F)
    where
        F: FnOnce(&mut PlaylistTrack),
    {
        let _guard = self.write_lock.lock().await;
        let Ok(Some(mut playlist)) = self.repo.get(id).await else {
            return;
        };
        let Some(track) = playlist
            .tracks
            .iter_mut()
            .find(|track| track.index == index)
        else {
            return;
        };
        mutate(track);
        track.updated_at = Utc::now();
        playlist.updated_at = Utc::now();
        if let Err(e) = self.repo.upsert(&playlist).await {
            tracing::warn!(playlist = %id, index, error = %e, "failed to persist track state");
        }
    }

    async fn complete_track(&self, id: &PlaylistId, index: u32, file: String) {
        let label = self
            .track_snapshot(id, index)
            .await
            .map(|track| track.label())
            .unwrap_or_default();
        let file_clone = file.clone();
        self.update_track(id, index, |track| {
            track.state = TrackState::Completed;
            track.file = Some(file_clone);
            track.error = None;
        })
        .await;
        self.events.publish(
            "playlist.track.completed",
            json!({ "id": id, "index": index, "label": label, "file": file }),
        );
    }

    async fn fail_track(&self, id: &PlaylistId, index: u32, message: String) {
        self.update_track(id, index, |track| {
            track.state = TrackState::Failed;
            track.error = Some(message.clone());
        })
        .await;
        self.events.publish(
            "playlist.track.failed",
            json!({ "id": id, "index": index, "error": message }),
        );
    }
}

/// Reconcile track states before (re)starting a job.
async fn reset_stale_tracks(playlist: &mut Playlist, transfer: &Arc<dyn TransferBackend>) {
    for track in playlist.tracks.iter_mut() {
        match track.state {
            TrackState::Searching | TrackState::Matched => {
                track.state = TrackState::Pending;
            }
            TrackState::Downloading => {
                // `Some(true)` = finished, `Some(false)` = gone/failed and worth
                // retrying, `None` = still downloading in the backend (leave it
                // to the running transfer and skip it in this pass).
                let outcome = match track.transfer_id {
                    Some(transfer_id) => match transfer.get(&transfer_id).await {
                        Ok(state) => match state.state {
                            TransferState::Completed | TransferState::Ready => Some(true),
                            TransferState::Failed
                            | TransferState::Cancelled
                            | TransferState::Orphaned => Some(false),
                            _ => None,
                        },
                        Err(_) => Some(false),
                    },
                    None => Some(false),
                };
                match outcome {
                    Some(true) => {
                        let name = track
                            .selected
                            .as_ref()
                            .map(|candidate| basename(&candidate.filename))
                            .unwrap_or_default();
                        track.state = TrackState::Completed;
                        track.file = Some(name);
                        track.error = None;
                    }
                    Some(false) => {
                        track.state = TrackState::Pending;
                        track.error = None;
                    }
                    None => {
                        // The job is being (re)started and no worker owns this
                        // track: nobody is polling that transfer any more, so
                        // leaving it `downloading` would strand the track
                        // forever (only `pending` tracks are scheduled). Cancel
                        // the orphaned transfer, drop any partial data and
                        // queue the track again.
                        if let Some(transfer_id) = track.transfer_id {
                            let _ = transfer.cancel(&transfer_id, true).await;
                            let _ = transfer.forget(&transfer_id).await;
                        }
                        track.state = TrackState::Pending;
                        track.error = None;
                    }
                }
            }
            _ => {}
        }
    }
}

/// A file for this track that already exists in the playlist destination.
///
/// Called before downloading and when resuming, so a restart never downloads
/// the same track twice.
fn existing_file(options: &PlaylistOptions, track: &PlaylistTrack) -> Option<String> {
    let candidate = track.selected.as_ref()?;
    let destination = options.destination.as_deref()?;
    if destination.trim().is_empty() {
        return None;
    }
    let name = basename(&candidate.filename);
    if name.is_empty() {
        return None;
    }
    let path = PathBuf::from(destination).join(&name);
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    if let Some(expected) = candidate.size.filter(|size| *size > 0) {
        if metadata.len() != expected {
            return None;
        }
    }
    Some(path.to_string_lossy().into_owned())
}

/// Compile the user-supplied title-noise regex.
pub fn compile_scrub(pattern: Option<&str>) -> Result<Option<Regex>, Error> {
    match pattern.map(str::trim).filter(|p| !p.is_empty()) {
        Some(pattern) => Regex::new(pattern)
            .map(Some)
            .map_err(|e| Error::InvalidSetting(format!("playlist.title_scrub_regex: {e}"))),
        None => Ok(None),
    }
}

/// Build the Soulseek query for a track. Attempt 1 is `artist title`; attempt 2
/// drops the artist (or trims the title when there is no artist).
fn build_query(track: &PlaylistTrack, attempt: usize) -> String {
    let artist = track.artist.trim();
    let title = track.title.trim();
    let query = match attempt {
        0 if artist.is_empty() => title.to_string(),
        0 => format!("{artist} {title}"),
        1 if !artist.is_empty() => title.to_string(),
        1 => title
            .split_whitespace()
            .take(4)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let collapsed = query.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(120).collect()
}

/// The next query variant to try, when widening is still possible.
///
/// Widening needs a *different* question: a one-word title (or an anonymous
/// track) builds the same query for the next attempt, and re-running it would
/// only spend another search window on the same answer. `QUERY_ATTEMPTS` bounds
/// how far it can go, and `widened` keeps it to one step per track.
fn widen(track: &PlaylistTrack, attempt: usize, current: &str, widened: bool) -> Option<usize> {
    if widened || attempt + 1 >= QUERY_ATTEMPTS {
        return None;
    }
    let next = attempt + 1;
    let query = build_query(track, next);
    if query.is_empty() || query == current {
        return None;
    }
    Some(next)
}

/// Keep a failure reason readable in the UI and the database.
fn truncate_message(message: &str) -> String {
    const LIMIT: usize = 400;
    if message.chars().count() <= LIMIT {
        return message.to_string();
    }
    let mut clipped: String = message.chars().take(LIMIT).collect();
    clipped.push('\u{2026}');
    clipped
}

/// Transfer metadata: the post-process routing hint (so the file lands in the
/// music library tree) plus a back-reference to the playlist job.
fn build_metadata(
    id: &PlaylistId,
    index: u32,
    track: &PlaylistTrack,
    folder: Option<&str>,
) -> HashMap<String, Value> {
    let mut metadata: HashMap<String, Value> = HashMap::new();
    if let Some(music_path) = folder {
        metadata.insert("postprocess".into(), json!({ "music_path": music_path }));
    }
    metadata.insert(
        "playlist".into(),
        json!({ "id": id, "track_index": index, "label": track.label() }),
    );
    metadata
}

/// Default job name derived from the source.
fn default_name(source: &str, kind: SourceKind, track_count: usize) -> String {
    let name = match kind {
        SourceKind::Spotify => match crate::spotify::parse_spotify_ref(source) {
            Some(reference) => format!("spotify {} {}", reference.entity.as_str(), reference.id),
            None => "spotify playlist".to_string(),
        },
        SourceKind::Url => {
            let trimmed = source.trim();
            let without_scheme = trimmed
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(trimmed);
            let path = without_scheme.split('?').next().unwrap_or(without_scheme);
            let tail = path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(path);
            let host = without_scheme.split('/').next().unwrap_or(without_scheme);
            if tail.is_empty() || tail == host {
                host.to_string()
            } else {
                format!("{host}/{tail}")
            }
        }
        // Split on both separators: a Windows-style path pasted into the WebUI
        // must still give a clean name when the core runs on Linux.
        SourceKind::File => source
            .trim()
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "track list".into()),
        SourceKind::Text => {
            let first = source
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .unwrap_or("pasted list");
            let first: String = first.chars().take(60).collect();
            // The name doubles as the library folder, so a multi-track paste is
            // not filed under the first track alone.
            match track_count {
                0 | 1 => first,
                count => format!("{first} +{} more", count - 1),
            }
        }
    };
    let name = name.trim();
    if name.is_empty() {
        format!("playlist ({track_count} tracks)")
    } else {
        name.to_string()
    }
}

/// Exposed for tests and for callers that need the same scrubbing rules.
pub fn scrub_track_titles(tracks: &mut [PlaylistTrack], scrub: Option<&Regex>) {
    for track in tracks.iter_mut() {
        track.title = scrub_title(&track.title, scrub);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FolderMode;
    use agpeer_common::{PostprocessState, SearchId, Transfer, TransferId};
    use std::sync::Mutex as StdMutex;

    // -------------------------------------------------------------- fakes

    #[derive(Default)]
    struct MemRepo {
        inner: StdMutex<HashMap<PlaylistId, Playlist>>,
    }

    #[async_trait]
    impl PlaylistRepo for MemRepo {
        async fn upsert(&self, playlist: &Playlist) -> Result<(), Error> {
            self.inner
                .lock()
                .unwrap()
                .insert(playlist.id, playlist.clone());
            Ok(())
        }

        async fn get(&self, id: &PlaylistId) -> Result<Option<Playlist>, Error> {
            Ok(self.inner.lock().unwrap().get(id).cloned())
        }

        async fn list(&self) -> Result<Vec<Playlist>, Error> {
            Ok(self.inner.lock().unwrap().values().cloned().collect())
        }

        async fn delete(&self, id: &PlaylistId) -> Result<(), Error> {
            self.inner.lock().unwrap().remove(id);
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        events: StdMutex<Vec<String>>,
    }

    impl EventSink for RecordingSink {
        fn publish(&self, kind: &str, _payload: Value) {
            self.events.lock().unwrap().push(kind.to_string());
        }
    }

    struct FakeSearch {
        results: Vec<SearchResult>,
        searches: StdMutex<Vec<String>>,
    }

    #[async_trait]
    impl SearchBackend for FakeSearch {
        fn backend(&self) -> Backend {
            Backend::Soulseek
        }

        async fn search(&self, request: SearchRequest) -> Result<SearchId, Error> {
            self.searches.lock().unwrap().push(request.query);
            Ok(SearchId::new())
        }

        async fn results(&self, _id: &SearchId) -> Result<Vec<SearchResult>, Error> {
            Ok(self.results.clone())
        }

        async fn stop(&self, _id: &SearchId) -> Result<(), Error> {
            Ok(())
        }
    }

    /// A search backend whose first query answers with one set of results and
    /// every later one with another: models a widened query surfacing sharers
    /// the specific one missed.
    struct TwoWaveSearch {
        first: Vec<SearchResult>,
        later: Vec<SearchResult>,
        searches: StdMutex<Vec<String>>,
    }

    #[async_trait]
    impl SearchBackend for TwoWaveSearch {
        fn backend(&self) -> Backend {
            Backend::Soulseek
        }

        async fn search(&self, request: SearchRequest) -> Result<SearchId, Error> {
            self.searches.lock().unwrap().push(request.query);
            Ok(SearchId::new())
        }

        async fn results(&self, _id: &SearchId) -> Result<Vec<SearchResult>, Error> {
            let asks = self.searches.lock().unwrap().len();
            Ok(if asks > 1 {
                self.later.clone()
            } else {
                self.first.clone()
            })
        }

        async fn stop(&self, _id: &SearchId) -> Result<(), Error> {
            Ok(())
        }
    }

    /// Transfer backend that completes the first `complete_after` polls.
    /// Transfer backend that completes a download after `complete_after` polls.
    /// Sources listed in `fail_sources` always fail, like a refusing peer.
    struct FakeTransfer {
        complete_after: usize,
        /// Refuse every download whose creation ordinal is below this, so a
        /// retry round can succeed where the first one failed.
        fail_before_add: usize,
        /// Creation ordinal per transfer id.
        ordinals: StdMutex<HashMap<TransferId, usize>>,
        fail_sources: StdMutex<Vec<String>>,
        /// Sources whose transfer never moves a byte (a peer that queued us).
        stall_sources: StdMutex<Vec<String>>,
        /// Sources whose *peer* cannot be reached: `add()` fails the way the
        /// adapter does when the server has no address for the user.
        unreachable_sources: StdMutex<Vec<String>>,
        polls: StdMutex<HashMap<TransferId, usize>>,
        added: StdMutex<Vec<AddTransferRequest>>,
        requests: StdMutex<HashMap<TransferId, AddTransferRequest>>,
        cancelled: StdMutex<Vec<TransferId>>,
        forgotten: StdMutex<Vec<TransferId>>,
    }

    impl FakeTransfer {
        fn new(complete_after: usize) -> Self {
            Self {
                complete_after,
                fail_before_add: 0,
                ordinals: StdMutex::new(HashMap::new()),
                fail_sources: StdMutex::new(Vec::new()),
                stall_sources: StdMutex::new(Vec::new()),
                unreachable_sources: StdMutex::new(Vec::new()),
                polls: StdMutex::new(HashMap::new()),
                added: StdMutex::new(Vec::new()),
                requests: StdMutex::new(HashMap::new()),
                cancelled: StdMutex::new(Vec::new()),
                forgotten: StdMutex::new(Vec::new()),
            }
        }

        /// Refuse every download whose transfer source equals `source`.
        fn refusing(source: impl Into<String>) -> Self {
            let transfer = Self::new(1);
            transfer.fail_sources.lock().unwrap().push(source.into());
            transfer
        }

        /// Make every download from `source` fail as an unreachable peer, the
        /// way the adapter reports an offline or firewalled user.
        fn with_unreachable(self: &Arc<Self>, source: impl Into<String>) -> Arc<Self> {
            self.unreachable_sources.lock().unwrap().push(source.into());
            Arc::clone(self)
        }

        /// Refuse the first `n` downloads of any kind, then behave normally:
        /// models a peer (or the whole network) failing now and working later.
        fn failing_first(n: usize) -> Self {
            let mut transfer = Self::new(1);
            transfer.fail_before_add = n;
            transfer
        }

        /// Queue every download whose transfer source equals `source` forever:
        /// the transfer stays `Downloading` at zero bytes.
        fn stalling(source: impl Into<String>) -> Self {
            let transfer = Self::new(1);
            transfer.stall_sources.lock().unwrap().push(source.into());
            transfer
        }
    }

    #[async_trait]
    impl TransferBackend for FakeTransfer {
        fn backend(&self) -> Backend {
            Backend::Soulseek
        }

        async fn add(&self, request: AddTransferRequest) -> Result<Transfer, Error> {
            if self
                .unreachable_sources
                .lock()
                .unwrap()
                .iter()
                .any(|source| source == &request.source)
            {
                // Exactly what crates/soulseek does for an offline peer.
                return Err(Error::PeerUnavailable(
                    "peer unreachable (no address from the server (peer address unavailable): \
                     the user is offline or firewalled)"
                        .into(),
                ));
            }
            let id = TransferId::new();
            let ordinal = {
                let mut added = self.added.lock().unwrap();
                let ordinal = added.len();
                added.push(request.clone());
                ordinal
            };
            self.ordinals.lock().unwrap().insert(id, ordinal);
            self.requests.lock().unwrap().insert(id, request.clone());
            Ok(Transfer {
                id,
                backend: Backend::Soulseek,
                source: request.source.clone(),
                display_name: request.display_name.clone().unwrap_or_default(),
                state: TransferState::Queued,
                progress: 0.0,
                bytes_total: Some(1_000),
                bytes_completed: 0,
                download_rate: None,
                upload_rate: None,
                eta: None,
                destination: request
                    .destination
                    .clone()
                    .unwrap_or_else(|| "staging".into()),
                created_at: Utc::now(),
                started_at: None,
                completed_at: None,
                error: None,
                files: Vec::new(),
                postprocess_state: PostprocessState::None,
                metadata: request.metadata.clone(),
            })
        }

        async fn get(&self, id: &TransferId) -> Result<Transfer, Error> {
            let Some(request) = self.requests.lock().unwrap().get(id).cloned() else {
                return Err(Error::TransferNotFound);
            };
            let polls = {
                let mut polls = self.polls.lock().unwrap();
                let count = polls.entry(*id).or_insert(0);
                *count += 1;
                *count
            };
            let refused = self
                .fail_sources
                .lock()
                .unwrap()
                .iter()
                .any(|source| source == &request.source)
                || self
                    .ordinals
                    .lock()
                    .unwrap()
                    .get(id)
                    .is_some_and(|ordinal| *ordinal < self.fail_before_add);
            let stalled = self
                .stall_sources
                .lock()
                .unwrap()
                .iter()
                .any(|source| source == &request.source);
            let completed = polls > self.complete_after;
            // Healthy transfers make progress on every poll (the stall checker
            // looks at the byte counter, so a flat counter means a dead peer).
            let bytes = if completed {
                1_000
            } else {
                ((polls as u64) * 100).min(900)
            };
            Ok(Transfer {
                id: *id,
                backend: Backend::Soulseek,
                source: request.source.clone(),
                display_name: request.display_name.clone().unwrap_or_default(),
                state: if refused {
                    TransferState::Failed
                } else if completed {
                    TransferState::Completed
                } else {
                    TransferState::Downloading
                },
                progress: if completed {
                    1.0
                } else {
                    bytes as f32 / 1_000.0
                },
                bytes_total: Some(1_000),
                bytes_completed: if stalled { 0 } else { bytes },
                download_rate: None,
                upload_rate: None,
                eta: None,
                destination: request
                    .destination
                    .clone()
                    .unwrap_or_else(|| "staging".into()),
                created_at: Utc::now(),
                started_at: None,
                completed_at: None,
                error: if refused {
                    Some("download refused by peer".into())
                } else {
                    None
                },
                files: Vec::new(),
                postprocess_state: PostprocessState::None,
                metadata: HashMap::new(),
            })
        }

        async fn list(&self) -> Result<Vec<Transfer>, Error> {
            Ok(Vec::new())
        }

        async fn pause(&self, _id: &TransferId) -> Result<(), Error> {
            Ok(())
        }

        async fn resume(&self, _id: &TransferId) -> Result<(), Error> {
            Ok(())
        }

        async fn cancel(&self, id: &TransferId, _delete_data: bool) -> Result<(), Error> {
            self.cancelled.lock().unwrap().push(*id);
            Ok(())
        }

        async fn forget(&self, id: &TransferId) -> Result<(), Error> {
            self.forgotten.lock().unwrap().push(*id);
            Ok(())
        }
    }

    fn search_result(username: &str, filename: &str, duration: u32) -> SearchResult {
        search_result_with(username, filename, duration, Some(true), Some(0))
    }

    /// A result with explicit peer-quality signals (used to control ranking).
    fn search_result_with(
        username: &str,
        filename: &str,
        duration: u32,
        free_upload_slots: Option<bool>,
        queue_length: Option<u32>,
    ) -> SearchResult {
        let mut backend_metadata = HashMap::new();
        backend_metadata.insert(
            "soulseek".to_string(),
            json!({ "username": username, "filename": filename }),
        );
        SearchResult {
            result_id: agpeer_common::ResultId::new(),
            search_id: SearchId::new(),
            username: username.to_string(),
            path: "Music".into(),
            filename: filename.to_string(),
            size: Some(30_000_000),
            extension: Some("flac".into()),
            bitrate: None,
            duration: Some(duration),
            attributes: HashMap::new(),
            queue_length,
            free_upload_slots,
            upload_speed: Some(2_000_000),
            backend_metadata,
        }
    }

    fn test_options() -> PlaylistOptions {
        PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            search_timeout_secs: 1,
            concurrent_downloads: 2,
            ..Default::default()
        }
    }

    struct Harness {
        service: Arc<PlaylistService>,
        repo: Arc<MemRepo>,
        sink: Arc<RecordingSink>,
    }

    fn harness(search: Arc<dyn SearchBackend>, transfer: Arc<dyn TransferBackend>) -> Harness {
        let repo = Arc::new(MemRepo::default());
        let sink = Arc::new(RecordingSink::default());
        let service = PlaylistService::new(
            repo.clone(),
            sink.clone(),
            ServiceLimits {
                poll_interval_secs: 1,
                max_concurrent: 2,
                ..ServiceLimits::default()
            },
        );
        service.set_backends(Some(search), Some(transfer));
        Harness {
            service,
            repo,
            sink,
        }
    }

    async fn wait_until<F: Fn() -> bool>(predicate: F, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        predicate()
    }

    #[tokio::test]
    async fn creating_from_text_resolves_tracks_without_starting() {
        let search = Arc::new(FakeSearch {
            results: Vec::new(),
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\nSara,Burning Up For You\n".into(),
                kind: None,
                name: Some("eurobeat".into()),
                options: test_options(),
                start: false,
            })
            .await
            .unwrap();

        assert_eq!(playlist.name, "eurobeat");
        assert_eq!(playlist.tracks.len(), 2);
        assert_eq!(playlist.state, PlaylistState::Ready);
        assert!(playlist
            .tracks
            .iter()
            .all(|t| t.state == TrackState::Pending));
        assert!(harness
            .sink
            .events
            .lock()
            .unwrap()
            .contains(&"playlist.created".to_string()));
    }

    #[tokio::test]
    async fn a_matched_track_is_downloaded_and_marked_completed() {
        let search = Arc::new(FakeSearch {
            results: vec![
                search_result("peer-a", "Minami - Crying For Rain.flac", 248),
                search_result("peer-b", "Minami - Crying For Rain (Live).flac", 250),
            ],
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        let harness = harness(search, transfer.clone());

        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\n".into(),
                kind: None,
                name: None,
                options: test_options(),
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.state, PlaylistState::Completed);
        assert_eq!(stored.tracks[0].state, TrackState::Completed);
        let file = stored.tracks[0].file.clone().unwrap();
        assert!(
            file.ends_with("Minami - Crying For Rain.flac"),
            "unexpected delivered file: {file}"
        );
        // The chosen candidate is recorded, with its score, for explainability.
        let selected = stored.tracks[0].selected.clone().unwrap();
        assert_eq!(selected.username, "peer-a");
        assert!(selected.score >= 0.9, "score {}", selected.score);

        let events = harness.sink.events.lock().unwrap().clone();
        for expected in [
            "playlist.started",
            "playlist.track.searching",
            "playlist.track.matched",
            "playlist.track.completed",
            "playlist.completed",
        ] {
            assert!(
                events.contains(&expected.to_string()),
                "missing {expected} in {events:?}"
            );
        }

        // The post-process routing hint must ride on the transfer metadata,
        // and the display name must be the real delivered file name (a Soulseek
        // transfer has no file list, so the organizer resolves the file as
        // `<destination>/<display_name>`).
        let added = transfer.added.lock().unwrap().clone();
        assert_eq!(added.len(), 1);
        let metadata = added[0].metadata.get("postprocess").unwrap();
        // One folder for the job (its name), not one per artist.
        assert_eq!(
            metadata["music_path"], playlist.name,
            "the whole job files into the playlist folder"
        );
        assert_eq!(
            added[0].display_name.as_deref(),
            Some("Minami - Crying For Rain.flac")
        );
    }

    #[tokio::test]
    async fn no_candidates_fails_the_track_with_a_readable_reason() {
        let search = Arc::new(FakeSearch {
            results: vec![search_result(
                "peer-a",
                "Someone Else - Another Song.mp3",
                200,
            )],
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\n".into(),
                kind: None,
                name: None,
                options: test_options(),
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|p| p.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.state, PlaylistState::Failed);
        assert_eq!(stored.tracks[0].state, TrackState::Failed);
        let error = stored.tracks[0].error.clone().unwrap();
        assert!(error.contains("no flac match found"), "got {error}");
        assert_eq!(
            stored.tracks[0].attempts, 2,
            "both query variants were tried"
        );
        // No peer was ever blamed, so there is nothing to wait out: a repeat
        // search cannot change "nobody offers this in FLAC".
        assert!(
            !harness
                .sink
                .events
                .lock()
                .unwrap()
                .contains(&"playlist.auto_retry".to_string()),
            "a no-match failure must not trigger the automatic retry"
        );
    }

    #[tokio::test]
    async fn a_refusing_peer_falls_through_to_the_next_candidate() {
        // The refusing peer ranks first (free slots, empty queue), so the retry
        // path — not the ranking — is what this test pins down.
        let bad = search_result_with(
            "peer-bad",
            "Minami - Crying For Rain.flac",
            248,
            Some(true),
            Some(0),
        );
        let good = search_result_with(
            "peer-good",
            "Minami - Crying For Rain.flac",
            247,
            Some(false),
            Some(9),
        );
        let bad_source = format!("soulseek:result:{}", bad.result_id);
        let search = Arc::new(FakeSearch {
            results: vec![bad, good],
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::refusing(bad_source));
        let harness = harness(search, transfer.clone());

        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\n".into(),
                kind: None,
                name: None,
                options: test_options(),
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.tracks[0].state, TrackState::Completed);
        assert_eq!(stored.state, PlaylistState::Completed);
        assert_eq!(
            stored.tracks[0].selected.as_ref().unwrap().username,
            "peer-good"
        );
        assert_eq!(
            transfer.added.lock().unwrap().len(),
            2,
            "both peers were tried"
        );
    }

    #[tokio::test]
    async fn reconcile_resets_a_job_interrupted_by_a_restart() {
        let search = Arc::new(FakeSearch {
            results: Vec::new(),
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let mut playlist = Playlist::new(
            "interrupted".into(),
            "src".into(),
            SourceKind::Text,
            test_options(),
            vec![PlaylistTrack::new(0, "a", "b")],
        );
        playlist.state = PlaylistState::Running;
        playlist.tracks[0].state = TrackState::Downloading;
        harness.repo.upsert(&playlist).await.unwrap();

        let changed = harness.service.reconcile().await.unwrap();
        assert_eq!(changed, 1);
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.state, PlaylistState::Stopped);
        assert_eq!(stored.tracks[0].state, TrackState::Pending);
    }

    #[tokio::test]
    async fn a_peer_that_never_starts_is_abandoned_for_the_next_candidate() {
        // The stalling peer ranks first (free slot, empty queue), so only the
        // stall detector can move the track off it.
        let stuck = search_result_with(
            "peer-stuck",
            "Minami - Crying For Rain.flac",
            248,
            Some(true),
            Some(0),
        );
        let good = search_result_with(
            "peer-good",
            "Minami - Crying For Rain.flac",
            247,
            Some(false),
            Some(9),
        );
        let stuck_source = format!("soulseek:result:{}", stuck.result_id);
        let search = Arc::new(FakeSearch {
            results: vec![stuck, good],
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::stalling(stuck_source));
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        // One poll interval is enough to prove the peer is dead.
        options.peer_timeout_secs = 1;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(
            stored.tracks[0].state,
            TrackState::Completed,
            "the second peer must finish the track: {:?}",
            stored.tracks[0].error
        );
        assert_eq!(
            stored.tracks[0].selected.as_ref().unwrap().username,
            "peer-good"
        );
        {
            let records = harness.repo.inner.lock().unwrap();
            let playlist = records.get(&playlist.id).unwrap();
            let track = &playlist.tracks[0];
            assert_eq!(track.attempts, 1, "one search attempt is enough");
        }
        assert_eq!(transfer.added.lock().unwrap().len(), 2, "both peers tried");
        assert_eq!(
            transfer.cancelled.lock().unwrap().len(),
            1,
            "the stalled transfer is cancelled so it cannot deliver later"
        );
        assert_eq!(transfer.forgotten.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn every_stalled_peer_fails_the_track_with_their_names() {
        let first = search_result_with(
            "peer-one",
            "Minami - Crying For Rain.flac",
            248,
            Some(true),
            Some(0),
        );
        let second = search_result_with(
            "peer-two",
            "Minami - Crying For Rain.flac",
            248,
            Some(true),
            Some(0),
        );
        let sources: Vec<String> = [&first, &second]
            .iter()
            .map(|result| format!("soulseek:result:{}", result.result_id))
            .collect();
        let search = Arc::new(FakeSearch {
            results: vec![first, second],
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        for source in &sources {
            transfer.stall_sources.lock().unwrap().push(source.clone());
        }
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        options.peer_timeout_secs = 1;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(40),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        let track = &stored.tracks[0];
        assert_eq!(track.state, TrackState::Failed);
        let error = track.error.clone().unwrap_or_default();
        assert!(error.contains("peer-one"), "error names the peers: {error}");
        assert!(error.contains("peer-two"), "error names the peers: {error}");
        assert_eq!(transfer.cancelled.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn retry_requeues_failed_tracks_only() {
        let search = Arc::new(FakeSearch {
            results: Vec::new(),
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let mut playlist = Playlist::new(
            "retry".into(),
            "src".into(),
            SourceKind::Text,
            test_options(),
            vec![
                PlaylistTrack::new(0, "a", "b"),
                PlaylistTrack::new(1, "c", "d"),
            ],
        );
        playlist.tracks[0].state = TrackState::Completed;
        playlist.tracks[1].state = TrackState::Failed;
        playlist.tracks[1].error = Some("no flac match found".into());
        playlist.state = PlaylistState::Partial;
        harness.repo.upsert(&playlist).await.unwrap();

        let started = harness
            .service
            .retry(&playlist.id, None, RetryMode::Strict)
            .await
            .unwrap();
        assert_eq!(started.state, PlaylistState::Running);
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.tracks[0].state, TrackState::Completed);
        assert_eq!(stored.tracks[1].state, TrackState::Pending);
        assert!(stored.tracks[1].error.is_none());
    }

    /// A relaxed result: the container is what the job's filter rejects.
    fn lossy_result(username: &str, filename: &str, extension: &str, bitrate: u32) -> SearchResult {
        let mut result = search_result(username, filename, 248);
        result.extension = Some(extension.to_string());
        result.bitrate = Some(bitrate);
        result
    }

    #[tokio::test]
    async fn a_quality_retry_takes_the_best_file_in_any_format() {
        // The network has this track only as lossy files, so the FLAC-only job
        // fails every track — exactly the case the quality retry exists for.
        let ogg = lossy_result("peer-ogg", "Minami - Crying For Rain.ogg", "ogg", 192);
        let mp3 = lossy_result("peer-mp3", "Minami - Crying For Rain.mp3", "mp3", 320);
        let search = Arc::new(FakeSearch {
            results: vec![ogg, mp3],
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        let harness = harness(search, transfer.clone());

        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Minami,Crying For Rain\n".into(),
                kind: None,
                name: None,
                options: test_options(),
                start: true,
            })
            .await
            .unwrap();
        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "strict run did not finish");

        let strict = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(strict.state, PlaylistState::Failed);
        let error = strict.tracks[0].error.clone().unwrap_or_default();
        assert!(error.contains("no flac match found"), "got {error}");
        assert!(
            transfer.added.lock().unwrap().is_empty(),
            "nothing is downloaded without a match"
        );

        // The quality retry: the format filter is dropped for this track.
        let started = harness
            .service
            .retry(&playlist.id, None, RetryMode::Highest)
            .await
            .unwrap();
        assert_eq!(started.state, PlaylistState::Running);
        assert!(
            started.tracks[0].any_format,
            "the retry marks the track as any-format"
        );

        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "quality retry did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(
            stored.tracks[0].state,
            TrackState::Completed,
            "quality retry must complete the track: {:?}",
            stored.tracks[0].error
        );
        assert_eq!(stored.state, PlaylistState::Completed);
        let selected = stored.tracks[0].selected.clone().unwrap();
        assert_eq!(
            selected.username, "peer-mp3",
            "the highest available bitrate wins"
        );
        let added = transfer.added.lock().unwrap().clone();
        assert_eq!(added.len(), 1);
        assert_eq!(
            added[0].display_name.as_deref(),
            Some("Minami - Crying For Rain.mp3"),
            "the delivered file name is the peer's own"
        );
        // The job's own folder hint still travels with the transfer.
        assert_eq!(added[0].metadata["postprocess"]["music_path"], stored.name);
    }

    #[tokio::test]
    async fn a_relaxed_track_that_finds_nothing_says_so_honestly() {
        // Only a different song by the same artist is on the network, so even
        // without the format filter the track must fail — and must not blame a
        // container it no longer asked for.
        let search = Arc::new(FakeSearch {
            results: vec![search_result(
                "peer-other",
                "Minami - Another Song.mp3",
                248,
            )],
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let mut playlist = Playlist::new(
            "relaxed".into(),
            "src".into(),
            SourceKind::Text,
            test_options(),
            vec![PlaylistTrack::new(0, "Minami", "Crying For Rain")],
        );
        playlist.state = PlaylistState::Partial;
        playlist.tracks[0].state = TrackState::Failed;
        playlist.tracks[0].error =
            Some("no flac match found (2 results, 0 passed the filters)".into());
        harness.repo.upsert(&playlist).await.unwrap();

        harness
            .service
            .retry(&playlist.id, None, RetryMode::Highest)
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "relaxed retry did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.tracks[0].state, TrackState::Failed);
        let error = stored.tracks[0].error.clone().unwrap_or_default();
        assert!(
            error.contains("no match found in any format"),
            "the reason must not claim a format the track stopped asking for: {error}"
        );
        assert!(!error.contains("flac"), "no format claim: {error}");
    }

    #[tokio::test]
    async fn a_plain_retry_puts_the_format_requirement_back() {
        let search = Arc::new(FakeSearch {
            results: Vec::new(),
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let mut playlist = Playlist::new(
            "modes".into(),
            "src".into(),
            SourceKind::Text,
            test_options(),
            vec![
                PlaylistTrack::new(0, "a", "b"),
                PlaylistTrack::new(1, "c", "d"),
            ],
        );
        playlist.state = PlaylistState::Partial;
        for track in playlist.tracks.iter_mut() {
            track.state = TrackState::Failed;
            track.error = Some("no flac match found".into());
        }
        playlist.tracks[0].any_format = true;
        harness.repo.upsert(&playlist).await.unwrap();

        // A plain retry re-arms the configured filter, even for a track that
        // was downgraded earlier.
        harness
            .service
            .retry(&playlist.id, None, RetryMode::Strict)
            .await
            .unwrap();
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert!(stored.tracks.iter().all(|track| !track.any_format));

        // And a quality retry relaxes every failed track it touches. The
        // started job fails both tracks again (the fake search finds nothing),
        // so wait for it to settle and re-mark them before retrying.
        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "the strict retry job did not finish");
        let mut failed = harness.repo.get(&id).await.unwrap().unwrap();
        for track in failed.tracks.iter_mut() {
            track.state = TrackState::Failed;
            track.error = Some("no flac match found".into());
        }
        failed.state = PlaylistState::Partial;
        harness.repo.upsert(&failed).await.unwrap();

        harness
            .service
            .retry(&playlist.id, None, RetryMode::Highest)
            .await
            .unwrap();
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert!(stored.tracks.iter().all(|track| track.any_format));
    }

    /// Files one peer offers for one artist. Every candidate carries the artist
    /// and the title, so the only thing separating two peers is the peer
    /// itself (which is what these tests are about).
    fn files_from(username: &str, artist: &str, titles: &[&str]) -> Vec<SearchResult> {
        files_from_queued(username, artist, titles, 0)
    }

    /// Same, with an explicit queue length: a longer queue is the tie-breaker
    /// that makes one peer lead another when the match scores are equal.
    fn files_from_queued(
        username: &str,
        artist: &str,
        titles: &[&str],
        queue: u32,
    ) -> Vec<SearchResult> {
        titles
            .iter()
            .map(|title| {
                search_result_with(
                    username,
                    &format!("{artist} - {title}.flac"),
                    248,
                    Some(true),
                    Some(queue),
                )
            })
            .collect()
    }

    /// Which peer a transfer's `soulseek:result:<id>` source belongs to, so a
    /// test can assert the order peers were asked in.
    fn peer_of(results: &[SearchResult], source: &str) -> String {
        results
            .iter()
            .find(|result| format!("soulseek:result:{}", result.result_id) == source)
            .map(|result| result.username.clone())
            .unwrap_or_else(|| "unknown".into())
    }

    fn refuse_all(transfer: &Arc<FakeTransfer>, results: &[SearchResult]) {
        let mut sources = transfer.fail_sources.lock().unwrap();
        for result in results {
            sources.push(format!("soulseek:result:{}", result.result_id));
        }
    }

    #[tokio::test]
    async fn a_peer_timeout_expires_and_can_be_earned_again() {
        let opts = PlaylistOptions {
            peer_ignore_failures: 1,
            peer_ignore_secs: 1,
            ..Default::default()
        };
        let timeouts = PeerTimeouts::default();

        assert_eq!(
            timeouts.record_failure("peer", &opts, false).await,
            Some(1),
            "the first strike crosses the threshold"
        );
        assert!(timeouts.is_ignored("peer").await);
        assert_eq!(timeouts.ignored().await.len(), 1);

        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert!(!timeouts.is_ignored("peer").await, "the window is over");
        assert!(timeouts.ignored().await.is_empty());

        // And it can be put on a timeout again (the stale window must not
        // block the next one).
        assert_eq!(timeouts.record_failure("peer", &opts, false).await, Some(1));
        assert!(timeouts.is_ignored("peer").await);

        // A peer that delivers is forgotten outright.
        timeouts.record_success("peer").await;
        assert!(!timeouts.is_ignored("peer").await);

        // Zero thresholds disable the mechanism entirely.
        let off = PlaylistOptions {
            peer_ignore_failures: 0,
            ..Default::default()
        };
        assert_eq!(timeouts.record_failure("other", &off, false).await, None);
        assert!(!timeouts.is_ignored("other").await);

        // An unreachable peer is decisive: one of those is enough, whatever
        // the configured strike count says.
        let two = PlaylistOptions {
            peer_ignore_failures: 2,
            peer_ignore_secs: 300,
            ..Default::default()
        };
        assert_eq!(
            timeouts.record_failure("offline", &two, true).await,
            Some(300)
        );
        assert!(timeouts.is_ignored("offline").await);
        // …while an ordinary failure still needs the second strike.
        assert_eq!(timeouts.record_failure("ordinary", &two, false).await, None);
        assert!(!timeouts.is_ignored("ordinary").await);
        assert_eq!(
            timeouts.record_failure("ordinary", &two, false).await,
            Some(300)
        );
        assert!(timeouts.is_ignored("ordinary").await);
    }

    #[tokio::test]
    async fn one_peer_sharing_many_files_does_not_eat_the_peer_budget() {
        // The same user shares four files that match the track. One attempt per
        // peer means the other user still gets asked inside the same budget.
        let bad = files_from(
            "peer-bad",
            "Plavi Orkestar",
            &["Suada", "Suada (Live)", "Suada Remix", "Suada Demo"],
        );
        let good = files_from("peer-good", "Plavi Orkestar", &["Suada"]);
        let results: Vec<SearchResult> = bad.iter().chain(good.iter()).cloned().collect();
        let search = Arc::new(FakeSearch {
            results: results.clone(),
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        refuse_all(&transfer, &bad);
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        options.concurrent_downloads = 1;
        options.max_peer_retries = 4;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Plavi Orkestar,Suada\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(
            stored.tracks[0].state,
            TrackState::Completed,
            "error: {:?}",
            stored.tracks[0].error
        );
        assert_eq!(
            stored.tracks[0].selected.as_ref().unwrap().username,
            "peer-good"
        );
        let asked: Vec<String> = {
            let added = transfer.added.lock().unwrap();
            added
                .iter()
                .map(|request| peer_of(&results, &request.source))
                .collect()
        };
        assert_eq!(
            asked,
            vec!["peer-bad", "peer-good"],
            "one attempt for the bad peer, one for the good one, not five for the bad one"
        );
    }

    #[tokio::test]
    async fn a_peer_that_keeps_failing_is_skipped_for_later_tracks() {
        // Three tracks, run one at a time so the strikes land in order. The bad
        // peer has the shorter queue (so it leads), and refuses everything.
        let bad = files_from_queued(
            "peer-bad",
            "Plavi Orkestar",
            &["Suada", "Odlazim", "Everblue"],
            0,
        );
        let good = files_from_queued(
            "peer-other",
            "Plavi Orkestar",
            &["Suada", "Odlazim", "Everblue"],
            20,
        );
        let results: Vec<SearchResult> = bad.iter().chain(good.iter()).cloned().collect();
        let search = Arc::new(FakeSearch {
            results: results.clone(),
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        refuse_all(&transfer, &bad);
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        options.concurrent_downloads = 1;
        options.max_peer_retries = 1;
        // One strike is enough here: this test pins the *skip*, not the count.
        options.peer_ignore_failures = 1;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Plavi Orkestar,Suada\nPlavi Orkestar,Odlazim\nPlavi Orkestar,Everblue\n"
                    .into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(40),
        )
        .await;
        assert!(done, "playlist job did not finish");

        // Every track completes, with the peer that works.
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(
            stored.counts().completed,
            3,
            "errors: {:?}",
            stored
                .tracks
                .iter()
                .map(|t| t.error.clone())
                .collect::<Vec<_>>()
        );

        // Which peer led each track.
        let first_for = |index: u32| -> String {
            let added = transfer.added.lock().unwrap();
            added
                .iter()
                .find(|request| {
                    request.metadata["playlist"]["track_index"].as_u64() == Some(u64::from(index))
                })
                .map(|request| peer_of(&results, &request.source))
                .unwrap_or_default()
        };
        assert_eq!(first_for(0), "peer-bad", "the first track leans on it");
        assert_eq!(
            first_for(2),
            "peer-other",
            "by the last track the timed-out peer is skipped"
        );

        // And the timeout is visible while it lasts.
        let ignored = harness.service.ignored_peers().await;
        assert_eq!(ignored.len(), 1, "one peer on a timeout: {ignored:?}");
        assert_eq!(ignored[0].username, "peer-bad");
        assert!(ignored[0].remaining_secs > 0);
        assert_eq!(harness.service.clear_ignored_peers().await, 1);
        assert!(harness.service.ignored_peers().await.is_empty());
    }

    #[tokio::test]
    async fn a_job_waits_out_the_failing_peer_and_retries_by_itself() {
        // Round one: both peers refuse. Round two starts only after the peer
        // timeout, and then the same candidate works.
        let results: Vec<SearchResult> = files_from("peer-a", "Plavi Orkestar", &["Suada"])
            .into_iter()
            .chain(files_from("peer-b", "Plavi Orkestar", &["Suada"]))
            .collect();
        let search = Arc::new(FakeSearch {
            results,
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::failing_first(2));
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        options.concurrent_downloads = 1;
        options.max_peer_retries = 1;
        options.peer_ignore_failures = 1;
        // Short, so the test does not sit on the default five minutes.
        options.peer_ignore_secs = 1;
        options.auto_retry_rounds = 1;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Plavi Orkestar,Suada\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(40),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(
            stored.tracks[0].state,
            TrackState::Completed,
            "the automatic retry must complete the track: {:?}",
            stored.tracks[0].error
        );
        assert_eq!(stored.state, PlaylistState::Completed);
        assert!(
            harness
                .sink
                .events
                .lock()
                .unwrap()
                .contains(&"playlist.auto_retry".to_string()),
            "the wait must be visible on the event stream"
        );
        assert_eq!(
            transfer.added.lock().unwrap().len(),
            3,
            "two refused attempts, then the retry"
        );
    }

    #[tokio::test]
    async fn auto_retry_rounds_zero_keeps_the_failure() {
        let results: Vec<SearchResult> = files_from("peer-a", "Plavi Orkestar", &["Suada"])
            .into_iter()
            .chain(files_from("peer-b", "Plavi Orkestar", &["Suada"]))
            .collect();
        let search = Arc::new(FakeSearch {
            results,
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::failing_first(2));
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        options.concurrent_downloads = 1;
        options.max_peer_retries = 1;
        options.peer_ignore_failures = 1;
        options.peer_ignore_secs = 1;
        options.auto_retry_rounds = 0;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Plavi Orkestar,Suada\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.state, PlaylistState::Failed);
        assert!(
            !harness
                .sink
                .events
                .lock()
                .unwrap()
                .contains(&"playlist.auto_retry".to_string()),
            "auto-retry is off, so nothing waited"
        );
        assert_eq!(transfer.added.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_unreachable_peer_is_timed_out_at_once_and_the_search_widens() {
        // The specific query finds only the user who is offline; the widened
        // one finds a user who is actually there.
        let offline = files_from("peer-offline", "Plavi Orkestar", &["Suada"]);
        let live = files_from("peer-live", "Plavi Orkestar", &["Suada"]);
        let offline_source = format!("soulseek:result:{}", offline[0].result_id);
        let search = Arc::new(TwoWaveSearch {
            first: offline.clone(),
            later: live.clone(),
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        transfer.with_unreachable(offline_source);
        let harness = harness(search.clone(), transfer.clone());

        let mut options = test_options();
        options.concurrent_downloads = 1;
        // The default two strikes: an unreachable peer must not need them.
        options.peer_ignore_failures = 2;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Plavi Orkestar,Suada\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(40),
        )
        .await;
        assert!(done, "playlist job did not finish");

        // The widened query rescued the track.
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(
            stored.tracks[0].state,
            TrackState::Completed,
            "error: {:?}",
            stored.tracks[0].error
        );
        assert_eq!(
            stored.tracks[0].selected.as_ref().unwrap().username,
            "peer-live"
        );
        assert_eq!(stored.state, PlaylistState::Completed);

        // Two different queries were asked, in order.
        let queries = search.searches.lock().unwrap().clone();
        assert_eq!(
            queries.len(),
            2,
            "one search per query variant: {queries:?}"
        );
        assert_ne!(queries[0], queries[1], "the second query must differ");

        // One failure was enough to time the offline peer out.
        let ignored = harness.service.ignored_peers().await;
        assert_eq!(ignored.len(), 1, "one peer on a timeout: {ignored:?}");
        assert_eq!(ignored[0].username, "peer-offline");
        assert_eq!(ignored[0].failures, 1);
    }

    #[tokio::test]
    async fn an_offline_peer_is_asked_again_after_its_timeout() {
        // Nothing but the offline peer has the track: the run must fail, but
        // with the peer timed out so the automatic retry has something to wait
        // for — otherwise the job ends with nothing pending and never comes
        // back, which is exactly what a user sees as "stuck".
        let offline = files_from("peer-offline", "Plavi Orkestar", &["Suada"]);
        let offline_source = format!("soulseek:result:{}", offline[0].result_id);
        let search = Arc::new(FakeSearch {
            results: offline,
            searches: StdMutex::new(Vec::new()),
        });
        let transfer = Arc::new(FakeTransfer::new(1));
        transfer.with_unreachable(offline_source);
        let harness = harness(search, transfer.clone());

        let mut options = test_options();
        options.concurrent_downloads = 1;
        options.peer_ignore_secs = 1;
        options.auto_retry_rounds = 1;
        let playlist = harness
            .service
            .create(CreatePlaylistRequest {
                source: "Plavi Orkestar,Suada\n".into(),
                kind: None,
                name: None,
                options,
                start: true,
            })
            .await
            .unwrap();

        let id = playlist.id;
        let done = wait_until(
            || {
                harness
                    .repo
                    .inner
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|playlist| playlist.state.is_terminal())
            },
            Duration::from_secs(40),
        )
        .await;
        assert!(done, "playlist job did not finish");

        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.state, PlaylistState::Failed);
        let error = stored.tracks[0].error.clone().unwrap_or_default();
        assert!(
            error.contains("tried 1 peer: peer-offline"),
            "a single failed peer must still be named: {error}"
        );
        assert!(error.contains("peer unreachable"), "got {error}");

        // The peer was asked once per round, and the job waited the timeout out
        // before the second round (which the fake search refused to satisfy
        // either, because no other peer shares the track).
        assert!(
            harness
                .sink
                .events
                .lock()
                .unwrap()
                .contains(&"playlist.auto_retry".to_string()),
            "the offline peer must trigger the automatic retry"
        );
        assert!(harness
            .sink
            .events
            .lock()
            .unwrap()
            .contains(&"playlist.peer.timed_out".to_string()));
    }

    #[tokio::test]
    async fn start_without_a_backend_is_rejected() {
        let repo = Arc::new(MemRepo::default());
        let service = PlaylistService::new(
            repo.clone(),
            Arc::new(RecordingSink::default()),
            ServiceLimits::default(),
        );
        let playlist = Playlist::new(
            "no backend".into(),
            "src".into(),
            SourceKind::Text,
            test_options(),
            vec![PlaylistTrack::new(0, "a", "b")],
        );
        repo.upsert(&playlist).await.unwrap();
        let err = service.start(&playlist.id).await.unwrap_err();
        assert_eq!(err.code(), "BackendUnavailable");
    }

    #[tokio::test]
    async fn deleting_an_unknown_job_is_not_found() {
        let service = PlaylistService::new(
            Arc::new(MemRepo::default()),
            Arc::new(RecordingSink::default()),
            ServiceLimits::default(),
        );
        let missing = crate::model::new_playlist_id();
        let err = service
            .delete(&missing)
            .await
            .expect_err("deleting a missing job must fail");
        assert_eq!(err.code(), "PlaylistNotFound");
    }

    #[tokio::test]
    async fn stop_marks_a_job_stopped() {
        let search = Arc::new(FakeSearch {
            results: Vec::new(),
            searches: StdMutex::new(Vec::new()),
        });
        let harness = harness(search, Arc::new(FakeTransfer::new(1)));
        let playlist = Playlist::new(
            "stopped".into(),
            "src".into(),
            SourceKind::Text,
            test_options(),
            vec![PlaylistTrack::new(0, "a", "b")],
        );
        harness.repo.upsert(&playlist).await.unwrap();
        let stopped = harness.service.stop(&playlist.id).await.unwrap();
        assert_eq!(stopped.state, PlaylistState::Stopped);
        let stored = harness.repo.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(stored.state, PlaylistState::Stopped);
    }

    #[test]
    fn queries_are_built_from_the_track() {
        let track = PlaylistTrack::new(0, "Leslie Parrish", "Killing My Love");
        assert_eq!(build_query(&track, 0), "Leslie Parrish Killing My Love");
        assert_eq!(build_query(&track, 1), "Killing My Love");

        let anonymous = PlaylistTrack::new(0, "", "One Two Three Four Five");
        assert_eq!(build_query(&anonymous, 0), "One Two Three Four Five");
        assert_eq!(build_query(&anonymous, 1), "One Two Three Four");
        assert_eq!(build_query(&anonymous, 2), "");
    }

    #[test]
    fn metadata_carries_the_music_path_hint() {
        let mut track = PlaylistTrack::new(0, "Minami", "Crying For Rain");
        track.album = Some("Anime Hits".into());
        // The folder is decided by the job, not per track.
        let metadata = build_metadata(
            &crate::model::new_playlist_id(),
            3,
            &track,
            Some("Anime Bangers"),
        );
        assert_eq!(metadata["postprocess"]["music_path"], "Anime Bangers");
        assert_eq!(metadata["playlist"]["track_index"], 3);

        let anonymous = PlaylistTrack::new(0, "", "Untitled");
        let metadata = build_metadata(&crate::model::new_playlist_id(), 0, &anonymous, None);
        assert!(!metadata.contains_key("postprocess"));
    }

    #[test]
    fn the_whole_job_files_into_one_folder() {
        let boss = PlaylistTrack::new(0, "Calvin Harris, Ayah Marar", "Thinking About You");
        let other = PlaylistTrack::new(1, "Aitch", "RMB (Ring My Bell)");

        // Default: one folder per job, named after the playlist — not a folder
        // per artist, which for a playlist is a folder per song.
        assert_eq!(
            folder_for(FolderMode::Playlist, "HOUSE UNRELEASED BANGERS 2026", &boss).as_deref(),
            Some("HOUSE UNRELEASED BANGERS 2026")
        );
        assert_eq!(
            folder_for(
                FolderMode::Playlist,
                "HOUSE UNRELEASED BANGERS 2026",
                &other
            )
            .as_deref(),
            Some("HOUSE UNRELEASED BANGERS 2026")
        );

        // Artist mode still files per artist/album.
        let mut album_track = boss.clone();
        album_track.album = Some("18 Months".into());
        assert_eq!(
            folder_for(FolderMode::Artist, "whatever", &album_track).as_deref(),
            Some("Calvin Harris, Ayah Marar/18 Months")
        );

        // A job name that sanitizes to nothing falls back to the artist rather
        // than dropping the hint (which would leave the file wherever it landed).
        assert_eq!(
            folder_for(FolderMode::Playlist, "///", &other).as_deref(),
            Some("Aitch")
        );
    }

    #[test]
    fn default_names_are_readable_per_source_kind() {
        assert_eq!(
            default_name("https://example.com/playlists/abc?si=1", SourceKind::Url, 3),
            "example.com/abc"
        );
        assert_eq!(
            default_name("C:\\lists\\eurobeat.csv", SourceKind::File, 3),
            "eurobeat.csv"
        );
        assert_eq!(
            default_name("Minami,Crying For Rain", SourceKind::Text, 3),
            "Minami,Crying For Rain +2 more"
        );
        assert_eq!(
            default_name("Minami,Crying For Rain", SourceKind::Text, 1),
            "Minami,Crying For Rain"
        );
    }

    #[test]
    fn scrub_regex_is_validated() {
        assert!(compile_scrub(None).unwrap().is_none());
        assert!(compile_scrub(Some("   ")).unwrap().is_none());
        assert!(compile_scrub(Some("(?i:lyrics)")).unwrap().is_some());
        let err = compile_scrub(Some("(")).unwrap_err();
        assert_eq!(err.code(), "InvalidSetting");
    }
}
