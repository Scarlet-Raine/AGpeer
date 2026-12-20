//! `agpeer-playlist` — turn a *list of wanted tracks* into Soulseek downloads.
//!
//! Layers, each independently testable:
//!
//! - [`resolve`] turns a source (link, pasted list, or file) into tracks,
//! - [`matching`] scores peer search results against a wanted track,
//! - [`service`] drives the job: search, pick, download, retry, persist,
//! - [`model`] is the persisted shape the API and the UI speak.
//!
//! The crate knows nothing about HTTP, SQLite, or the desktop UI: it takes a
//! [`service::PlaylistRepo`] and an [`service::EventSink`], and drives the
//! backend traits from `agpeer-common`. That keeps the whole pipeline testable
//! without a live Soulseek connection.

pub mod matching;
pub mod model;
pub mod resolve;
pub mod service;
pub mod spotify;
pub mod text;

pub use matching::{is_lossless, music_path_hint, peer_filename, select_best, Selection};
pub use model::{
    new_playlist_id, FolderMode, IgnoredPeer, Playlist, PlaylistId, PlaylistOptions, PlaylistState,
    PlaylistTrack, RetryMode, SourceKind, TrackCandidate, TrackCounts, TrackState,
};
pub use resolve::{
    classify_source, parse_track_list, redact_source_for_log, resolve, ResolverConfig,
    DEFAULT_RESOLVER_COMMAND,
};
pub use service::{
    compile_scrub, CreatePlaylistRequest, EventSink, PlaylistRepo, PlaylistService, ServiceLimits,
};
pub use text::{normalize, scrub_title};
