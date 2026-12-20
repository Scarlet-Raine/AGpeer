//! Playlist job model.
//!
//! A playlist job is the unit that maps a *list of wanted tracks* (resolved
//! from a link, a pasted list, or a file) onto concrete Soulseek downloads.
//! The persisted shape is deliberately flat: one `Playlist` row plus one row
//! per track, so an agent can read a job cheaply and a restart can resume it.
//!
//! Track-level pass/fail is per-track, never per-playlist: one unavailable
//! track must not fail the other thirty.

use agpeer_common::{ResultId, TransferId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Opaque, application-owned playlist identifier.
///
/// Deliberately a plain UUID: playlists are an application-owned object like a
/// post-process job, and the id is meaningless outside agpeer.
pub type PlaylistId = Uuid;

/// Generate a fresh playlist identifier.
pub fn new_playlist_id() -> PlaylistId {
    Uuid::new_v4()
}

/// Where a playlist's track list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// Pasted text: CSV, `Artist - Title` lines, or one title per line.
    Text,
    /// A local file containing the same text formats.
    File,
    /// A URL resolved through the configured resolver command.
    Url,
    /// A public Spotify link, listed from its embed payload (metadata only).
    Spotify,
}

impl SourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SourceKind::Text => "text",
            SourceKind::File => "file",
            SourceKind::Url => "url",
            SourceKind::Spotify => "spotify",
        }
    }
}

/// Lifecycle of a playlist job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaylistState {
    /// Track list resolved, nothing queued yet.
    Ready,
    /// Tracks are being searched/downloaded.
    Running,
    /// Every track completed.
    Completed,
    /// Some tracks completed, some failed.
    Partial,
    /// No track completed.
    Failed,
    /// Stopped by the user (in-flight downloads are left alone).
    Stopped,
}

impl PlaylistState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PlaylistState::Ready => "ready",
            PlaylistState::Running => "running",
            PlaylistState::Completed => "completed",
            PlaylistState::Partial => "partial",
            PlaylistState::Failed => "failed",
            PlaylistState::Stopped => "stopped",
        }
    }

    /// Whether no further progress is expected without an explicit start.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            PlaylistState::Completed
                | PlaylistState::Partial
                | PlaylistState::Failed
                | PlaylistState::Stopped
        )
    }
}

impl std::fmt::Display for PlaylistState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a retry treats the configured format requirement.
///
/// The default (strict) retry keeps the job's filter; the alternative drops it
/// so a track that has no file in the wanted format still gets *something*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryMode {
    /// Keep the configured format and bitrate floor (the plain retry).
    #[default]
    Strict,
    /// Drop the format requirement for the retried tracks and take the
    /// highest-quality match on offer, whatever its extension (lossless first,
    /// then the highest bitrate).
    Highest,
}

impl RetryMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RetryMode::Strict => "strict",
            RetryMode::Highest => "highest",
        }
    }

    /// Whether a retry in this mode relaxes a track's format requirement.
    pub fn relaxes_format(&self) -> bool {
        matches!(self, RetryMode::Highest)
    }
}

impl std::fmt::Display for RetryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle of a single track inside a playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackState {
    Pending,
    /// Searching Soulseek and collecting candidates.
    Searching,
    /// A result scored above the threshold and was picked.
    Matched,
    /// The peer transfer was created and is being waited on.
    Downloading,
    Completed,
    Failed,
    /// Deliberately not attempted (for example a duplicate the user dropped).
    Skipped,
}

impl TrackState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TrackState::Pending => "pending",
            TrackState::Searching => "searching",
            TrackState::Matched => "matched",
            TrackState::Downloading => "downloading",
            TrackState::Completed => "completed",
            TrackState::Failed => "failed",
            TrackState::Skipped => "skipped",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TrackState::Completed | TrackState::Failed | TrackState::Skipped
        )
    }
}

impl std::fmt::Display for TrackState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_length_tolerance() -> u32 {
    10
}

fn default_concurrency() -> usize {
    4
}

fn default_search_timeout() -> u64 {
    30
}

fn default_min_score() -> f64 {
    0.6
}

fn default_max_peer_retries() -> u32 {
    4
}

fn default_keep_candidates() -> usize {
    5
}

/// A peer that has not moved a byte in a minute gets abandoned: a working
/// peer starts within seconds, while a dead or saturated one never improves
/// its queue position and blocks every other track behind the same slot.
fn default_peer_timeout() -> u64 {
    60
}

fn default_track_timeout() -> u64 {
    900
}

/// How many failed attempts a peer may accumulate before it is put on a
/// timeout. Two, not one: a single refusal can be about *that one file* (the
/// peer does not share it), while a peer that fails twice running is worth
/// skipping for a while.
fn default_peer_ignore_failures() -> u32 {
    2
}

/// How long a peer that keeps failing is skipped. A peer parked in a queue
/// usually serves later, so the timeout also doubles as the "when is it worth
/// asking again" clock for the automatic retry.
fn default_peer_ignore_secs() -> u64 {
    300
}

/// How many times a finished job retries its failed tracks by itself.
fn default_auto_retry_rounds() -> u32 {
    1
}

/// Filters and knobs for one playlist job.
///
/// The defaults mirror the behaviour of a well-known Soulseek downloader:
/// collect for a bounded window, hard-require the requested format, keep
/// length within a tolerance, and only touch a few peers at a time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaylistOptions {
    /// Required extension, e.g. `flac`. `None` accepts anything.
    pub format: Option<String>,
    /// When true a candidate without `format` is rejected outright.
    pub format_strict: bool,
    /// Bitrate floor in kbps, applied only to lossy candidates.
    pub min_bitrate: Option<u32>,
    /// Allowed difference between the wanted and the offered duration.
    pub length_tolerance_secs: u32,
    /// Tracks processed in parallel within this playlist (and the global cap).
    pub concurrent_downloads: usize,
    /// How long to collect search results before scoring.
    pub search_timeout_secs: u64,
    /// Minimum score for a candidate to be accepted.
    pub min_score: f64,
    /// Optional regex applied to source titles before matching.
    pub title_scrub_regex: Option<String>,
    /// Absolute staging directory; `None` uses the Soulseek download root.
    pub destination: Option<String>,
    /// How many alternative peers to try when a peer refuses/fails.
    pub max_peer_retries: u32,
    /// How many scored candidates to keep per track for inspection.
    pub keep_candidates: usize,
    /// How long to wait for one peer transfer before moving on.
    pub track_timeout_secs: u64,
    /// How long one peer gets to make byte progress before it is abandoned:
    /// the transfer is cancelled (partial data dropped) and the next candidate
    /// is tried. `0` disables the check, leaving `track_timeout_secs` as the
    /// only bound.
    #[serde(default = "default_peer_timeout")]
    pub peer_timeout_secs: u64,
    /// Failed attempts from one peer before it is put on a timeout and stops
    /// being tried first for other tracks. `0` disables peer timeouts.
    #[serde(default = "default_peer_ignore_failures")]
    pub peer_ignore_failures: u32,
    /// How long a timed-out peer is skipped, in seconds. `0` disables the
    /// mechanism (and therefore the automatic retry, which waits it out).
    #[serde(default = "default_peer_ignore_secs")]
    pub peer_ignore_secs: u64,
    /// How many times a job that finished with failures retries those tracks
    /// by itself, once the peers that failed it become eligible again. `0`
    /// keeps the failure and waits for an explicit retry.
    #[serde(default = "default_auto_retry_rounds")]
    pub auto_retry_rounds: u32,
    /// How tracks are filed inside the music library.
    pub folder_mode: FolderMode,
}

/// Where a downloaded track is filed under `<library_root>/Music`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderMode {
    /// One folder per job, named after the playlist
    /// (`<Music>/<playlist name>/<file>`).
    ///
    /// A playlist is a set of unrelated songs — one folder per artist shreds it
    /// into a directory per song, which is what "sort the playlist" means.
    #[default]
    Playlist,
    /// Per-track `<artist>` (or `<artist>/<album>`), for album-style filing.
    Artist,
}

impl FolderMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            FolderMode::Playlist => "playlist",
            FolderMode::Artist => "artist",
        }
    }
}

impl Default for PlaylistOptions {
    fn default() -> Self {
        Self {
            format: None,
            format_strict: false,
            min_bitrate: None,
            length_tolerance_secs: default_length_tolerance(),
            concurrent_downloads: default_concurrency(),
            search_timeout_secs: default_search_timeout(),
            min_score: default_min_score(),
            title_scrub_regex: None,
            destination: None,
            max_peer_retries: default_max_peer_retries(),
            keep_candidates: default_keep_candidates(),
            track_timeout_secs: default_track_timeout(),
            peer_timeout_secs: default_peer_timeout(),
            peer_ignore_failures: default_peer_ignore_failures(),
            peer_ignore_secs: default_peer_ignore_secs(),
            auto_retry_rounds: default_auto_retry_rounds(),
            folder_mode: FolderMode::default(),
        }
    }
}

impl PlaylistOptions {
    /// The `format` value normalized for comparison (`None` when unset/blank).
    pub fn normalized_format(&self) -> Option<String> {
        self.format
            .as_deref()
            .map(|f| f.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|f| !f.is_empty())
    }
}

/// A scored search result considered for a track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackCandidate {
    pub result_id: ResultId,
    pub username: String,
    /// Peer-side path (their share-index separators preserved).
    pub filename: String,
    pub size: Option<u64>,
    pub extension: Option<String>,
    pub bitrate: Option<u32>,
    pub duration: Option<u32>,
    pub free_upload_slots: Option<bool>,
    pub queue_length: Option<u32>,
    /// 0.0..=1.0 match confidence.
    pub score: f32,
}

/// One wanted track and everything known about its search/download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistTrack {
    /// Position in the source list (also the stable per-playlist key).
    pub index: u32,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    /// Expected duration in seconds, when the source provides it.
    pub duration_secs: Option<u32>,
    /// Track page on the source site, when known.
    pub source_url: Option<String>,
    pub state: TrackState,
    /// The most recent Soulseek query used for this track.
    pub query: Option<String>,
    /// How many query variants were tried.
    pub attempts: u32,
    /// Scored candidates, best first (bounded by `keep_candidates`).
    pub candidates: Vec<TrackCandidate>,
    /// The candidate being used (or last used).
    pub selected: Option<TrackCandidate>,
    /// Set by a "highest available quality" retry: the configured format and
    /// bitrate floor no longer gate this track, and the best-quality match on
    /// offer wins whatever its extension. Persisted, so a resumed job keeps the
    /// relaxed filter for exactly the tracks the user asked it for.
    #[serde(default)]
    pub any_format: bool,
    /// Transfer created for this track.
    pub transfer_id: Option<TransferId>,
    /// File name the track was delivered as (basename).
    pub file: Option<String>,
    /// Human-readable failure reason, never a secret.
    pub error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

impl PlaylistTrack {
    pub fn new(index: u32, artist: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            index,
            artist: artist.into(),
            title: title.into(),
            album: None,
            duration_secs: None,
            source_url: None,
            state: TrackState::Pending,
            query: None,
            attempts: 0,
            candidates: Vec::new(),
            selected: None,
            any_format: false,
            transfer_id: None,
            file: None,
            error: None,
            updated_at: Utc::now(),
        }
    }

    /// `Artist - Title` (or just the title when no artist is known).
    pub fn label(&self) -> String {
        let artist = self.artist.trim();
        let title = self.title.trim();
        if artist.is_empty() {
            title.to_string()
        } else {
            format!("{artist} - {title}")
        }
    }
}

/// A peer the service is currently skipping because it kept failing.
///
/// The timeout is agpeer-owned state (it lives in the running service, not in
/// the database): it is a reaction to how the network behaves right now, not
/// part of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoredPeer {
    pub username: String,
    /// Failed attempts recorded inside the current timeout window.
    pub failures: u32,
    /// Seconds until this peer is tried again.
    pub remaining_secs: u64,
}

/// Per-state track tallies, precomputed for clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrackCounts {
    pub total: usize,
    pub pending: usize,
    pub searching: usize,
    pub downloading: usize,
    pub completed: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// A playlist job as persisted and returned by the API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: PlaylistId,
    pub name: String,
    /// The exact source the user supplied (link, path, or pasted list).
    pub source: String,
    pub source_kind: SourceKind,
    pub state: PlaylistState,
    pub options: PlaylistOptions,
    pub tracks: Vec<PlaylistTrack>,
    /// Job-level error (a resolution failure or a crash inside the job).
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Playlist {
    /// Build a playlist shell around an already-resolved track list.
    pub fn new(
        name: String,
        source: String,
        source_kind: SourceKind,
        options: PlaylistOptions,
        tracks: Vec<PlaylistTrack>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: new_playlist_id(),
            name,
            source,
            source_kind,
            state: PlaylistState::Ready,
            options,
            tracks,
            error: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn counts(&self) -> TrackCounts {
        let mut counts = TrackCounts {
            total: self.tracks.len(),
            ..Default::default()
        };
        for track in &self.tracks {
            match track.state {
                TrackState::Pending => counts.pending += 1,
                TrackState::Searching | TrackState::Matched => counts.searching += 1,
                TrackState::Downloading => counts.downloading += 1,
                TrackState::Completed => counts.completed += 1,
                TrackState::Failed => counts.failed += 1,
                TrackState::Skipped => counts.skipped += 1,
            }
        }
        counts
    }
}

/// Job state derived from its tracks (and whether the user stopped it).
pub fn summarize(tracks: &[PlaylistTrack], stopped: bool) -> PlaylistState {
    if stopped {
        return PlaylistState::Stopped;
    }
    if tracks.is_empty() {
        return PlaylistState::Completed;
    }
    let completed = tracks
        .iter()
        .filter(|t| t.state == TrackState::Completed)
        .count();
    let failed = tracks
        .iter()
        .filter(|t| t.state == TrackState::Failed)
        .count();
    if failed == 0 && completed == tracks.len() {
        PlaylistState::Completed
    } else if completed > 0 {
        PlaylistState::Partial
    } else {
        PlaylistState::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_defaults_match_reference_behaviour() {
        let opts = PlaylistOptions::default();
        assert_eq!(opts.length_tolerance_secs, 10);
        assert_eq!(opts.concurrent_downloads, 4);
        assert_eq!(opts.search_timeout_secs, 30);
        // Peers that queue and never start are the common case, so more peers
        // are tried by default now that one dead peer costs a window rather
        // than the whole track budget.
        assert_eq!(opts.max_peer_retries, 4);
        assert_eq!(opts.peer_timeout_secs, 60);
        assert_eq!(opts.track_timeout_secs, 900);
        // A peer gets one more chance before it is skipped, and the timeout is
        // also the clock the automatic retry waits out.
        assert_eq!(opts.peer_ignore_failures, 2);
        assert_eq!(opts.peer_ignore_secs, 300);
        assert_eq!(opts.auto_retry_rounds, 1);
        assert!(opts.format.is_none());
        assert!(!opts.format_strict);
    }

    #[test]
    fn options_roundtrip_through_json_fills_defaults() {
        // A partial document (as an API caller or an old row may produce) must
        // still deserialize into a complete option set.
        let opts: PlaylistOptions =
            serde_json::from_str(r#"{"format":"flac","format_strict":true}"#).unwrap();
        assert_eq!(opts.normalized_format().as_deref(), Some("flac"));
        assert!(opts.format_strict);
        assert_eq!(opts.concurrent_downloads, 4);
        assert_eq!(opts.search_timeout_secs, 30);
    }

    #[test]
    fn format_normalization_strips_dot_and_case() {
        let opts = PlaylistOptions {
            format: Some(" .FLAC ".into()),
            ..Default::default()
        };
        assert_eq!(opts.normalized_format().as_deref(), Some("flac"));
        let blank = PlaylistOptions {
            format: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(blank.normalized_format(), None);
    }

    #[test]
    fn track_label_handles_missing_artist() {
        let mut t = PlaylistTrack::new(0, "", "Untitled");
        assert_eq!(t.label(), "Untitled");
        t.artist = "Minami".into();
        t.title = "Crying For Rain".into();
        assert_eq!(t.label(), "Minami - Crying For Rain");
    }

    #[test]
    fn counts_tally_every_state() {
        let mut playlist = Playlist::new(
            "p".into(),
            "src".into(),
            SourceKind::Text,
            PlaylistOptions::default(),
            vec![
                PlaylistTrack::new(0, "a", "b"),
                PlaylistTrack::new(1, "c", "d"),
                PlaylistTrack::new(2, "e", "f"),
            ],
        );
        playlist.tracks[0].state = TrackState::Completed;
        playlist.tracks[1].state = TrackState::Downloading;
        let counts = playlist.counts();
        assert_eq!(counts.total, 3);
        assert_eq!(counts.completed, 1);
        assert_eq!(counts.downloading, 1);
        assert_eq!(counts.pending, 1);
    }

    #[test]
    fn summarize_distinguishes_partial_and_failed() {
        let mut tracks = vec![
            PlaylistTrack::new(0, "a", "b"),
            PlaylistTrack::new(1, "c", "d"),
        ];
        tracks[0].state = TrackState::Completed;
        assert_eq!(summarize(&tracks, true), PlaylistState::Stopped);

        tracks[1].state = TrackState::Failed;
        assert_eq!(summarize(&tracks, false), PlaylistState::Partial);

        tracks[0].state = TrackState::Failed;
        assert_eq!(summarize(&tracks, false), PlaylistState::Failed);

        tracks[0].state = TrackState::Completed;
        tracks[1].state = TrackState::Completed;
        assert_eq!(summarize(&tracks, false), PlaylistState::Completed);
    }

    #[test]
    fn state_names_are_stable_strings() {
        assert_eq!(PlaylistState::Partial.as_str(), "partial");
        assert_eq!(TrackState::Downloading.as_str(), "downloading");
        assert_eq!(SourceKind::Url.as_str(), "url");
        assert!(PlaylistState::Stopped.is_terminal());
        assert!(!TrackState::Searching.is_terminal());
    }
}
