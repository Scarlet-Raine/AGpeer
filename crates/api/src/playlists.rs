//! Playlist download endpoints.
//!
//! Thin handlers over [`agpeer_playlist::PlaylistService`]: the service owns
//! resolution, matching, downloading and persistence; the API layer only merges
//! the request's option overrides over the effective runtime defaults, enforces
//! the `playlist.enabled` switch, and maps errors to typed responses.
//!
//! Routes are registered in [`crate::routes::router`].

use std::sync::Arc;

use agpeer_common::{Error, Result as AgpeerResult};
use agpeer_core::state::AppState;
use agpeer_playlist::{
    classify_source, compile_scrub, CreatePlaylistRequest, IgnoredPeer, Playlist, PlaylistId,
    PlaylistOptions, PlaylistService, PlaylistTrack, RetryMode, ServiceLimits, SourceKind,
};
use agpeer_storage::SettingsStore;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::dto::{err_to_response, ApiErrorResponse, MessageResponse};

/// How often a running peer transfer is re-checked while a track downloads.
const PLAYLIST_POLL_SECS: u64 = 3;

/// Per-request overrides for the playlist filter. Every field is optional: what
/// is absent keeps the effective runtime setting.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct PlaylistOptionsUpdate {
    /// Required extension, e.g. `flac`. Empty string clears the requirement.
    pub format: Option<String>,
    /// Reject files without `format` outright.
    pub format_strict: Option<bool>,
    /// Bitrate floor (kbps) for lossy candidates.
    pub min_bitrate: Option<u32>,
    /// Allowed length difference against the source, in seconds.
    pub length_tolerance_secs: Option<u32>,
    /// Tracks processed in parallel (also the global cap). 1..=16.
    pub concurrent_downloads: Option<usize>,
    /// How long to collect peer results per track, in seconds. 1..=600.
    pub search_timeout_secs: Option<u64>,
    /// Minimum match score (0.0..=1.0).
    pub min_score: Option<f64>,
    /// Regex removing site noise from titles. Empty string disables it.
    pub title_scrub_regex: Option<String>,
    /// Absolute staging directory. Empty string uses the Soulseek root.
    pub destination: Option<String>,
    /// Alternative peers to try when one refuses or fails. 0..=10.
    pub max_peer_retries: Option<u32>,
    /// Scored candidates kept per track for inspection. 1..=50.
    pub keep_candidates: Option<usize>,
    /// How long to wait for one peer, in seconds. 30..=86400.
    pub track_timeout_secs: Option<u64>,
    /// Seconds one peer may stall before the next candidate is tried
    /// (`0` disables the check).
    pub peer_timeout_secs: Option<u64>,
    /// `playlist` (one folder per job) or `artist` (per-track
    /// `<artist>/<album>`).
    pub folder_mode: Option<String>,
}

/// Create a playlist job.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreatePlaylistBody {
    /// A link, pasted CSV/`Artist - Title` list, or path to a list file.
    pub source: String,
    /// `auto` (default), `text`, `file`, or `url`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Display name; defaults to something derived from the source.
    #[serde(default)]
    pub name: Option<String>,
    /// Start downloading as soon as the track list is resolved.
    #[serde(default)]
    pub start: Option<bool>,
    #[serde(default)]
    pub options: Option<PlaylistOptionsUpdate>,
}

/// Resolve a source without creating a job.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PreviewPlaylistBody {
    pub source: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub options: Option<PlaylistOptionsUpdate>,
}

/// Result of a dry-run resolution.
///
/// Not part of the OpenAPI component set: it embeds the playlist model
/// (`agpeer-playlist`), which is described in `docs/playlists.md`.
#[derive(Debug, Clone, Serialize)]
pub struct PlaylistPreview {
    pub source_kind: String,
    pub track_count: usize,
    pub tracks: Vec<PlaylistTrack>,
    /// A caveat about the listing the caller should see (for example a
    /// Spotify playlist that is longer than the public embed lists).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Retry failed tracks (all of them, or just one).
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(default)]
pub struct RetryPlaylistBody {
    /// Index of a single failed track to retry; omit for all of them.
    pub track_index: Option<u32>,
    /// `strict` (default) keeps the job's format filter. `highest` drops it for
    /// the retried tracks and takes the best-quality file on the network
    /// (lossless first, then the highest bitrate), whatever its extension.
    pub mode: Option<String>,
}

/// Parse the retry mode, defaulting to the configured filter.
fn parse_retry_mode(mode: Option<&str>) -> Result<RetryMode, ApiErrorResponse> {
    match mode.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("") | Some("strict") => Ok(RetryMode::Strict),
        Some("highest") | Some("quality") | Some("any") => Ok(RetryMode::Highest),
        Some(other) => Err(err_to_response(Error::InvalidSetting(format!(
            "mode: expected strict or highest (got `{other}`)"
        )))),
    }
}

fn parse_source_kind(kind: Option<&str>) -> Result<Option<SourceKind>, ApiErrorResponse> {
    match kind.map(str::trim).filter(|kind| !kind.is_empty()) {
        None => Ok(None),
        Some("auto") => Ok(None),
        Some("text") => Ok(Some(SourceKind::Text)),
        Some("file") => Ok(Some(SourceKind::File)),
        Some("url") => Ok(Some(SourceKind::Url)),
        Some("spotify") => Ok(Some(SourceKind::Spotify)),
        Some(other) => Err(err_to_response(Error::InvalidSetting(format!(
            "kind: expected auto, text, file, url or spotify (got `{other}`)"
        )))),
    }
}

/// Playlist overrides for a non-empty string, or `None` when clearing.
fn optional_text(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Merge a request's overrides over the effective defaults, clamping every
/// value into a sane range instead of rejecting the request.
pub fn merge_options(
    base: PlaylistOptions,
    overrides: Option<PlaylistOptionsUpdate>,
) -> AgpeerResult<PlaylistOptions> {
    let mut merged = base;
    let Some(overrides) = overrides else {
        return Ok(merged);
    };

    if let Some(format) = overrides.format {
        merged.format = optional_text(format);
    }
    if let Some(value) = overrides.format_strict {
        merged.format_strict = value;
    }
    if let Some(value) = overrides.min_bitrate {
        merged.min_bitrate = Some(value);
    }
    if let Some(value) = overrides.length_tolerance_secs {
        merged.length_tolerance_secs = value.min(600);
    }
    if let Some(value) = overrides.concurrent_downloads {
        merged.concurrent_downloads = value.clamp(1, 16);
    }
    if let Some(value) = overrides.search_timeout_secs {
        merged.search_timeout_secs = value.clamp(1, 600);
    }
    if let Some(value) = overrides.min_score {
        merged.min_score = value.clamp(0.0, 1.0);
    }
    if let Some(value) = overrides.title_scrub_regex {
        merged.title_scrub_regex = optional_text(value);
    }
    if let Some(value) = overrides.destination {
        match optional_text(value) {
            Some(path) if !agpeer_common::is_absolute_path(&path) => {
                return Err(Error::InvalidSetting(
                    "destination: must be an absolute path".into(),
                ))
            }
            other => merged.destination = other,
        }
    }
    if let Some(value) = overrides.max_peer_retries {
        merged.max_peer_retries = value.min(10);
    }
    if let Some(value) = overrides.keep_candidates {
        merged.keep_candidates = value.clamp(1, 50);
    }
    if let Some(value) = overrides.track_timeout_secs {
        merged.track_timeout_secs = value.clamp(30, 86_400);
    }
    // A peer timeout of 0 is meaningful ("no stall check"), so only the ceiling
    // is enforced here.
    if let Some(value) = overrides.peer_timeout_secs {
        merged.peer_timeout_secs = value.min(3_600);
    }
    if let Some(value) = overrides.folder_mode {
        merged.folder_mode = match value.trim().to_ascii_lowercase().as_str() {
            "playlist" => agpeer_playlist::FolderMode::Playlist,
            "artist" => agpeer_playlist::FolderMode::Artist,
            other => {
                return Err(Error::InvalidSetting(format!(
                    "folder_mode: expected playlist or artist (got `{other}`)"
                )))
            }
        };
    }
    Ok(merged)
}

/// Effective runtime playlist settings (settings table over config).
async fn effective_settings(
    state: &Arc<AppState>,
) -> Result<agpeer_core::EffectivePlaylistSettings, ApiErrorResponse> {
    let store = SettingsStore::new(&state.db);
    Ok(agpeer_core::effective_settings(&store, &state.config.playlist).await)
}

/// The playlist service, or 503 when the feature is not wired up.
fn service(state: &Arc<AppState>) -> Result<Arc<PlaylistService>, ApiErrorResponse> {
    state
        .playlists()
        .ok_or_else(|| err_to_response(Error::BackendUnavailable))
}

/// Refresh the service's runtime limits from settings, so a concurrency change
/// in the WebUI applies to the next job without a restart.
fn apply_limits(service: &PlaylistService, settings: &agpeer_core::EffectivePlaylistSettings) {
    service.set_limits(ServiceLimits {
        resolver: settings.resolver.clone(),
        max_concurrent: settings.options.concurrent_downloads.max(1),
        poll_interval_secs: PLAYLIST_POLL_SECS,
    });
}

/// `POST /api/v1/playlists/preview` — resolve a source, persist nothing.
pub async fn preview_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Json(body): Json<PreviewPlaylistBody>,
) -> Result<Json<PlaylistPreview>, ApiErrorResponse> {
    let settings = effective_settings(&state).await?;
    let service = service(&state)?;
    let options = merge_options(settings.options.clone(), body.options).map_err(err_to_response)?;
    let scrub = compile_scrub(options.title_scrub_regex.as_deref()).map_err(err_to_response)?;
    let kind =
        parse_source_kind(body.kind.as_deref())?.unwrap_or_else(|| classify_source(&body.source));
    let tracks = service
        .preview(&body.source, kind, scrub.as_ref())
        .await
        .map_err(err_to_response)?;
    // Only a Spotify listing can be cut short by the source itself; say so
    // instead of silently handing back a shorter list.
    let note = if agpeer_playlist::spotify::is_spotify_link(&body.source) {
        agpeer_playlist::spotify::truncation_note(tracks.len())
    } else {
        None
    };
    Ok(Json(PlaylistPreview {
        source_kind: kind.as_str().to_string(),
        track_count: tracks.len(),
        tracks,
        note,
    }))
}

/// `POST /api/v1/playlists` — resolve a source and create a job.
pub async fn create_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Json(body): Json<CreatePlaylistBody>,
) -> Result<(StatusCode, Json<Playlist>), ApiErrorResponse> {
    let settings = effective_settings(&state).await?;
    if !settings.enabled {
        return Err(err_to_response(Error::InvalidSetting(
            "playlist downloads are disabled (`playlist.enabled` is false)".into(),
        )));
    }
    let service = service(&state)?;
    apply_limits(&service, &settings);

    let options = merge_options(settings.options.clone(), body.options).map_err(err_to_response)?;
    // Validate the regex before a job exists, so a bad pattern is a 400 rather
    // than a failed job.
    compile_scrub(options.title_scrub_regex.as_deref()).map_err(err_to_response)?;
    let kind = parse_source_kind(body.kind.as_deref())?;

    let playlist = service
        .create(CreatePlaylistRequest {
            source: body.source,
            kind,
            name: body.name,
            options,
            start: body.start.unwrap_or(false),
        })
        .await
        .map_err(err_to_response)?;
    Ok((StatusCode::CREATED, Json(playlist)))
}

/// `GET /api/v1/playlists` — list jobs with their tracks.
pub async fn list_playlists(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
) -> Result<Json<Vec<Playlist>>, ApiErrorResponse> {
    let playlists = service(&state)?.list().await.map_err(err_to_response)?;
    Ok(Json(playlists))
}

/// `GET /api/v1/playlists/{id}` — one job with its tracks and candidates.
pub async fn get_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Playlist>, ApiErrorResponse> {
    let playlist = service(&state)?
        .get(&(id as PlaylistId))
        .await
        .map_err(err_to_response)?;
    Ok(Json(playlist))
}

/// `POST /api/v1/playlists/{id}/start` — (re)start a job.
pub async fn start_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Playlist>, ApiErrorResponse> {
    let settings = effective_settings(&state).await?;
    if !settings.enabled {
        return Err(err_to_response(Error::InvalidSetting(
            "playlist downloads are disabled (`playlist.enabled` is false)".into(),
        )));
    }
    let service = service(&state)?;
    apply_limits(&service, &settings);
    let playlist = service
        .start(&(id as PlaylistId))
        .await
        .map_err(err_to_response)?;
    Ok(Json(playlist))
}

/// `POST /api/v1/playlists/{id}/stop` — stop scheduling; in-flight downloads
/// are left running.
pub async fn stop_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Playlist>, ApiErrorResponse> {
    let playlist = service(&state)?
        .stop(&(id as PlaylistId))
        .await
        .map_err(err_to_response)?;
    Ok(Json(playlist))
}

/// `POST /api/v1/playlists/{id}/retry` — requeue failed tracks and start.
pub async fn retry_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Path(id): Path<Uuid>,
    body: Option<Json<RetryPlaylistBody>>,
) -> Result<Json<Playlist>, ApiErrorResponse> {
    let settings = effective_settings(&state).await?;
    if !settings.enabled {
        return Err(err_to_response(Error::InvalidSetting(
            "playlist downloads are disabled (`playlist.enabled` is false)".into(),
        )));
    }
    let service = service(&state)?;
    apply_limits(&service, &settings);
    let (only, mode) = match body {
        Some(Json(body)) => (body.track_index, parse_retry_mode(body.mode.as_deref())?),
        None => (None, RetryMode::Strict),
    };
    let playlist = service
        .retry(&(id as PlaylistId), only, mode)
        .await
        .map_err(err_to_response)?;
    Ok(Json(playlist))
}

/// `GET /api/v1/playlists/peers` — peers currently on a timeout.
///
/// A peer that keeps failing is skipped for `playlist.peer_ignore_secs`; this
/// is what the agent and the UI read to say *why* a job is waiting.
pub async fn list_peer_timeouts(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
) -> Result<Json<Vec<IgnoredPeer>>, ApiErrorResponse> {
    let peers = service(&state)?.ignored_peers().await;
    Ok(Json(peers))
}

/// `DELETE /api/v1/playlists/peers` — forget every peer timeout.
pub async fn clear_peer_timeouts(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
) -> Result<Json<MessageResponse>, ApiErrorResponse> {
    let cleared = service(&state)?.clear_ignored_peers().await;
    Ok(Json(MessageResponse {
        message: format!("{cleared} peer timeout(s) cleared"),
    }))
}

/// `DELETE /api/v1/playlists/{id}` — remove the job. Downloaded files are never
/// touched.
pub async fn delete_playlist(
    State(state): State<Arc<AppState>>,
    _auth: crate::auth::BearerAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<MessageResponse>, ApiErrorResponse> {
    service(&state)?
        .delete(&(id as PlaylistId))
        .await
        .map_err(err_to_response)?;
    Ok(Json(MessageResponse {
        message: "playlist removed".into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> PlaylistOptions {
        PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            length_tolerance_secs: 10,
            concurrent_downloads: 4,
            search_timeout_secs: 30,
            min_score: 0.6,
            ..Default::default()
        }
    }

    #[test]
    fn absent_overrides_keep_the_effective_defaults() {
        let merged = merge_options(defaults(), None).unwrap();
        assert_eq!(merged, defaults());
    }

    #[test]
    fn overrides_win_and_are_clamped() {
        let merged = merge_options(
            defaults(),
            Some(PlaylistOptionsUpdate {
                format: Some("mp3".into()),
                format_strict: Some(false),
                min_score: Some(5.0),
                concurrent_downloads: Some(99),
                search_timeout_secs: Some(0),
                length_tolerance_secs: Some(10_000),
                max_peer_retries: Some(500),
                keep_candidates: Some(0),
                track_timeout_secs: Some(1),
                min_bitrate: Some(320),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(merged.format.as_deref(), Some("mp3"));
        assert!(!merged.format_strict);
        assert!((merged.min_score - 1.0).abs() < f64::EPSILON);
        assert_eq!(merged.concurrent_downloads, 16);
        assert_eq!(merged.search_timeout_secs, 1);
        assert_eq!(merged.length_tolerance_secs, 600);
        assert_eq!(merged.max_peer_retries, 10);
        assert_eq!(merged.keep_candidates, 1);
        assert_eq!(merged.track_timeout_secs, 30);
        assert_eq!(merged.min_bitrate, Some(320));
    }

    #[test]
    fn empty_strings_clear_string_options() {
        let merged = merge_options(
            defaults(),
            Some(PlaylistOptionsUpdate {
                format: Some("   ".into()),
                title_scrub_regex: Some("".into()),
                destination: Some("".into()),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(merged.format, None);
        assert_eq!(merged.title_scrub_regex, None);
        assert_eq!(merged.destination, None);
    }

    #[test]
    fn a_relative_destination_is_rejected() {
        let err = merge_options(
            defaults(),
            Some(PlaylistOptionsUpdate {
                destination: Some("downloads/music".into()),
                ..Default::default()
            }),
        )
        .unwrap_err();
        assert_eq!(err.code(), "InvalidSetting");
    }

    #[test]
    fn source_kinds_parse_and_unknown_kinds_are_rejected() {
        assert_eq!(parse_source_kind(None).unwrap(), None);
        assert_eq!(parse_source_kind(Some("auto")).unwrap(), None);
        assert_eq!(parse_source_kind(Some("")).unwrap(), None);
        assert_eq!(
            parse_source_kind(Some("url")).unwrap(),
            Some(SourceKind::Url)
        );
        assert_eq!(
            parse_source_kind(Some("text")).unwrap(),
            Some(SourceKind::Text)
        );
        assert_eq!(
            parse_source_kind(Some("file")).unwrap(),
            Some(SourceKind::File)
        );
        assert!(parse_source_kind(Some("csv")).is_err());
    }

    #[test]
    fn retry_modes_parse_and_unknown_ones_are_rejected() {
        assert_eq!(parse_retry_mode(None).unwrap(), RetryMode::Strict);
        assert_eq!(parse_retry_mode(Some("")).unwrap(), RetryMode::Strict);
        assert_eq!(parse_retry_mode(Some("strict")).unwrap(), RetryMode::Strict);
        assert_eq!(
            parse_retry_mode(Some(" HIGHEST ")).unwrap(),
            RetryMode::Highest
        );
        let err = parse_retry_mode(Some("fastest")).unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    /// The retry body is the wire contract for the separate "best quality"
    /// button: both fields are optional, so an empty body stays the plain retry.
    #[test]
    fn retry_body_accepts_track_index_and_mode_independently() {
        let empty: RetryPlaylistBody = serde_json::from_str("{}").unwrap();
        assert!(empty.track_index.is_none() && empty.mode.is_none());

        let single: RetryPlaylistBody =
            serde_json::from_str(r#"{"track_index":3,"mode":"highest"}"#).unwrap();
        assert_eq!(single.track_index, Some(3));
        assert_eq!(
            parse_retry_mode(single.mode.as_deref()).unwrap(),
            RetryMode::Highest
        );
    }

    #[test]
    fn peer_timeout_is_bounded_but_keeps_zero() {
        let bounded = merge_options(
            PlaylistOptions::default(),
            Some(PlaylistOptionsUpdate {
                peer_timeout_secs: Some(99_999),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(bounded.peer_timeout_secs, 3_600);

        let disabled = merge_options(
            PlaylistOptions::default(),
            Some(PlaylistOptionsUpdate {
                peer_timeout_secs: Some(0),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(disabled.peer_timeout_secs, 0, "0 means 'no stall check'");
    }
}
