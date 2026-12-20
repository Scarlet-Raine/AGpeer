//! Playlist job persistence.
//!
//! One row per playlist plus one row per track. Tracks are rewritten as a set
//! on every upsert (the same approach as `transfer_files`): the in-memory job is
//! the authoritative copy while it runs, and a single transaction keeps the
//! playlist row and its tracks consistent.

use crate::{dt_to_text, text_to_dt, Database};
use agpeer_common::{Error, Result, TransferId};
use agpeer_playlist::{
    Playlist, PlaylistId, PlaylistOptions, PlaylistRepo, PlaylistState, PlaylistTrack, SourceKind,
    TrackCandidate, TrackState,
};
use async_trait::async_trait;
use sqlx::FromRow;
use std::collections::HashMap;
use std::str::FromStr;

/// Raw database row for a playlist.
#[derive(Debug, Clone, FromRow)]
pub struct PlaylistRow {
    pub id: String,
    pub name: String,
    pub source: String,
    pub source_kind: String,
    pub state: String,
    pub options: String,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Raw database row for one track.
#[derive(Debug, Clone, FromRow)]
pub struct PlaylistTrackRow {
    pub playlist_id: String,
    pub track_index: i64,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration: Option<i64>,
    pub source_url: Option<String>,
    pub state: String,
    pub query: Option<String>,
    pub attempts: i64,
    pub candidates: String,
    pub selected: Option<String>,
    /// 0/1 flag: the track's format requirement was dropped by a quality retry.
    pub any_format: i64,
    pub transfer_id: Option<String>,
    pub file: Option<String>,
    pub error: Option<String>,
    pub updated_at: String,
}

fn parse_source_kind(value: &str) -> SourceKind {
    match value {
        "file" => SourceKind::File,
        "url" => SourceKind::Url,
        "spotify" => SourceKind::Spotify,
        _ => SourceKind::Text,
    }
}

fn parse_playlist_state(value: &str) -> PlaylistState {
    match value {
        "running" => PlaylistState::Running,
        "completed" => PlaylistState::Completed,
        "partial" => PlaylistState::Partial,
        "failed" => PlaylistState::Failed,
        "stopped" => PlaylistState::Stopped,
        _ => PlaylistState::Ready,
    }
}

fn parse_track_state(value: &str) -> TrackState {
    match value {
        "searching" => TrackState::Searching,
        "matched" => TrackState::Matched,
        "downloading" => TrackState::Downloading,
        "completed" => TrackState::Completed,
        "failed" => TrackState::Failed,
        "skipped" => TrackState::Skipped,
        _ => TrackState::Pending,
    }
}

impl PlaylistTrackRow {
    fn into_track(self) -> Result<PlaylistTrack> {
        let candidates: Vec<TrackCandidate> = serde_json::from_str(&self.candidates)
            .map_err(|e| Error::Database(format!("playlist track candidates: {e}")))?;
        let selected: Option<TrackCandidate> = match &self.selected {
            Some(raw) => Some(
                serde_json::from_str(raw)
                    .map_err(|e| Error::Database(format!("playlist track selection: {e}")))?,
            ),
            None => None,
        };
        let transfer_id = match &self.transfer_id {
            Some(raw) => Some(TransferId::from_str(raw)?),
            None => None,
        };
        Ok(PlaylistTrack {
            index: self.track_index.max(0) as u32,
            artist: self.artist,
            title: self.title,
            album: self.album,
            duration_secs: self.duration.map(|d| d.max(0) as u32),
            source_url: self.source_url,
            state: parse_track_state(&self.state),
            query: self.query,
            attempts: self.attempts.max(0) as u32,
            candidates,
            selected,
            any_format: self.any_format != 0,
            transfer_id,
            file: self.file,
            error: self.error,
            updated_at: text_to_dt(&self.updated_at)?,
        })
    }
}

impl PlaylistRow {
    fn into_playlist(self, tracks: Vec<PlaylistTrack>) -> Result<Playlist> {
        let options: PlaylistOptions = serde_json::from_str(&self.options)
            .map_err(|e| Error::Database(format!("playlist options: {e}")))?;
        Ok(Playlist {
            id: PlaylistId::from_str(&self.id)?,
            name: self.name,
            source: self.source,
            source_kind: parse_source_kind(&self.source_kind),
            state: parse_playlist_state(&self.state),
            options,
            tracks,
            error: self.error,
            created_at: text_to_dt(&self.created_at)?,
            updated_at: text_to_dt(&self.updated_at)?,
        })
    }
}

const PLAYLIST_COLUMNS: &str =
    "id, name, source, source_kind, state, options, error, created_at, updated_at";

const TRACK_COLUMNS: &str = "playlist_id, track_index, artist, title, album, duration, \
     source_url, state, query, attempts, candidates, selected, any_format, transfer_id, file, \
     error, updated_at";

/// SQLite-backed playlist storage.
///
/// Owns a [`Database`] handle (a cheap pool clone) rather than borrowing one:
/// the playlist service holds this store behind a `dyn PlaylistRepo` for the
/// whole process lifetime, so it must not borrow a caller's stack.
pub struct PlaylistStore {
    db: Database,
}

impl PlaylistStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }
}

#[async_trait]
impl PlaylistRepo for PlaylistStore {
    async fn upsert(&self, playlist: &Playlist) -> Result<()> {
        let options = serde_json::to_string(&playlist.options)
            .map_err(|e| Error::Database(format!("playlist options: {e}")))?;
        let mut tx = self
            .db
            .pool()
            .begin()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        sqlx::query(
            r#"INSERT INTO playlists (id, name, source, source_kind, state, options, error, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name,
                 source = excluded.source,
                 source_kind = excluded.source_kind,
                 state = excluded.state,
                 options = excluded.options,
                 error = excluded.error,
                 updated_at = excluded.updated_at"#,
        )
        .bind(playlist.id.to_string())
        .bind(&playlist.name)
        .bind(&playlist.source)
        .bind(playlist.source_kind.as_str())
        .bind(playlist.state.as_str())
        .bind(options)
        .bind(&playlist.error)
        .bind(dt_to_text(playlist.created_at))
        .bind(dt_to_text(playlist.updated_at))
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::Database(e.to_string()))?;

        // Tracks are rewritten as a set: the job always owns the full list.
        sqlx::query("DELETE FROM playlist_tracks WHERE playlist_id = ?")
            .bind(playlist.id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        for track in &playlist.tracks {
            let candidates = serde_json::to_string(&track.candidates)
                .map_err(|e| Error::Database(format!("playlist candidates: {e}")))?;
            let selected = match &track.selected {
                Some(candidate) => Some(
                    serde_json::to_string(candidate)
                        .map_err(|e| Error::Database(format!("playlist selection: {e}")))?,
                ),
                None => None,
            };
            sqlx::query(
                r#"INSERT INTO playlist_tracks
                     (playlist_id, track_index, artist, title, album, duration, source_url,
                      state, query, attempts, candidates, selected, any_format, transfer_id, file,
                      error, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            )
            .bind(playlist.id.to_string())
            .bind(track.index as i64)
            .bind(&track.artist)
            .bind(&track.title)
            .bind(&track.album)
            .bind(track.duration_secs.map(|d| d as i64))
            .bind(&track.source_url)
            .bind(track.state.as_str())
            .bind(&track.query)
            .bind(track.attempts as i64)
            .bind(candidates)
            .bind(selected)
            .bind(i64::from(track.any_format))
            .bind(track.transfer_id.map(|id| id.to_string()))
            .bind(&track.file)
            .bind(&track.error)
            .bind(dt_to_text(track.updated_at))
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        Ok(())
    }

    async fn get(&self, id: &PlaylistId) -> Result<Option<Playlist>> {
        let row: Option<PlaylistRow> = sqlx::query_as(&format!(
            "SELECT {PLAYLIST_COLUMNS} FROM playlists WHERE id = ?"
        ))
        .bind(id.to_string())
        .fetch_optional(self.db.pool())
        .await
        .map_err(|e| Error::Database(e.to_string()))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let track_rows: Vec<PlaylistTrackRow> = sqlx::query_as(&format!(
            "SELECT {TRACK_COLUMNS} FROM playlist_tracks WHERE playlist_id = ? ORDER BY track_index"
        ))
        .bind(id.to_string())
        .fetch_all(self.db.pool())
        .await
        .map_err(|e| Error::Database(e.to_string()))?;
        let tracks = track_rows
            .into_iter()
            .map(PlaylistTrackRow::into_track)
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(row.into_playlist(tracks)?))
    }

    async fn list(&self) -> Result<Vec<Playlist>> {
        let rows: Vec<PlaylistRow> = sqlx::query_as(&format!(
            "SELECT {PLAYLIST_COLUMNS} FROM playlists ORDER BY updated_at DESC"
        ))
        .fetch_all(self.db.pool())
        .await
        .map_err(|e| Error::Database(e.to_string()))?;
        let track_rows: Vec<PlaylistTrackRow> = sqlx::query_as(&format!(
            "SELECT {TRACK_COLUMNS} FROM playlist_tracks ORDER BY playlist_id, track_index"
        ))
        .fetch_all(self.db.pool())
        .await
        .map_err(|e| Error::Database(e.to_string()))?;

        let mut by_playlist: HashMap<String, Vec<PlaylistTrack>> = HashMap::new();
        for row in track_rows {
            let playlist_id = row.playlist_id.clone();
            by_playlist
                .entry(playlist_id)
                .or_default()
                .push(row.into_track()?);
        }

        rows.into_iter()
            .map(|row| {
                let tracks = by_playlist.remove(&row.id).unwrap_or_default();
                row.into_playlist(tracks)
            })
            .collect()
    }

    async fn delete(&self, id: &PlaylistId) -> Result<()> {
        let mut tx = self
            .db
            .pool()
            .begin()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        sqlx::query("DELETE FROM playlist_tracks WHERE playlist_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        sqlx::query("DELETE FROM playlists WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agpeer_playlist::{TrackCandidate, TrackState};
    use chrono::Utc;

    fn sample_playlist() -> Playlist {
        let mut track = PlaylistTrack::new(0, "Minami", "Crying For Rain");
        track.album = Some("Anime Hits".into());
        track.duration_secs = Some(248);
        track.state = TrackState::Completed;
        track.query = Some("Minami Crying For Rain".into());
        track.attempts = 1;
        track.file = Some("Minami - Crying For Rain.flac".into());
        track.candidates = vec![TrackCandidate {
            result_id: agpeer_common::ResultId::new(),
            username: "peer-a".into(),
            filename: "Minami\\Anime Hits\\Minami - Crying For Rain.flac".into(),
            size: Some(30_000_000),
            extension: Some("flac".into()),
            bitrate: None,
            duration: Some(248),
            free_upload_slots: Some(true),
            queue_length: Some(0),
            score: 0.94,
        }];
        track.selected = track.candidates.first().cloned();
        track.transfer_id = Some(TransferId::new());

        let mut second = PlaylistTrack::new(1, "Sara", "Burning Up For You");
        second.state = TrackState::Failed;
        second.error = Some("no flac match found".into());
        // Downgraded to "highest available quality", as a quality retry does.
        second.any_format = true;

        let mut playlist = Playlist::new(
            "eurobeat".into(),
            "Minami,Crying For Rain\n".into(),
            SourceKind::Text,
            PlaylistOptions {
                format: Some("flac".into()),
                format_strict: true,
                ..Default::default()
            },
            vec![track, second],
        );
        playlist.state = PlaylistState::Partial;
        playlist
    }

    #[tokio::test]
    async fn upsert_get_roundtrip_preserves_everything() {
        let db = crate::mem_db().await;
        let store = PlaylistStore::new(db.clone());
        let playlist = sample_playlist();
        store.upsert(&playlist).await.unwrap();

        let got = store.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(got.id, playlist.id);
        assert_eq!(got.name, "eurobeat");
        assert_eq!(got.source_kind, SourceKind::Text);
        assert_eq!(got.state, PlaylistState::Partial);
        assert_eq!(got.options.format.as_deref(), Some("flac"));
        assert!(got.options.format_strict);
        assert_eq!(got.created_at, playlist.created_at);

        assert_eq!(got.tracks.len(), 2);
        let first = &got.tracks[0];
        assert_eq!(first.index, 0);
        assert_eq!(first.artist, "Minami");
        assert_eq!(first.album.as_deref(), Some("Anime Hits"));
        assert_eq!(first.duration_secs, Some(248));
        assert_eq!(first.state, TrackState::Completed);
        assert_eq!(first.file.as_deref(), Some("Minami - Crying For Rain.flac"));
        assert_eq!(first.transfer_id, playlist.tracks[0].transfer_id);
        assert_eq!(first.candidates.len(), 1);
        assert_eq!(first.candidates[0].username, "peer-a");
        assert_eq!(
            first.selected.as_ref().unwrap().filename,
            "Minami\\Anime Hits\\Minami - Crying For Rain.flac"
        );
        assert!(
            !got.tracks[0].any_format,
            "the default track keeps its format requirement"
        );
        let second = &got.tracks[1];
        assert_eq!(second.state, TrackState::Failed);
        assert_eq!(second.error.as_deref(), Some("no flac match found"));
        assert!(second.any_format, "the relaxed flag survives a round trip");
    }

    #[tokio::test]
    async fn upsert_updates_in_place_and_rewrites_tracks() {
        let db = crate::mem_db().await;
        let store = PlaylistStore::new(db.clone());
        let mut playlist = sample_playlist();
        store.upsert(&playlist).await.unwrap();

        playlist.tracks.truncate(1);
        playlist.tracks[0].state = TrackState::Downloading;
        playlist.state = PlaylistState::Running;
        playlist.updated_at = Utc::now();
        store.upsert(&playlist).await.unwrap();

        let got = store.get(&playlist.id).await.unwrap().unwrap();
        assert_eq!(got.tracks.len(), 1);
        assert_eq!(got.tracks[0].state, TrackState::Downloading);
        assert_eq!(got.state, PlaylistState::Running);
        assert_eq!(store.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn list_returns_tracks_grouped_per_playlist() {
        let db = crate::mem_db().await;
        let store = PlaylistStore::new(db.clone());
        let first = sample_playlist();
        let second = Playlist::new(
            "other".into(),
            "src".into(),
            SourceKind::Url,
            PlaylistOptions::default(),
            vec![PlaylistTrack::new(0, "a", "b")],
        );
        store.upsert(&first).await.unwrap();
        store.upsert(&second).await.unwrap();

        let all = store.list().await.unwrap();
        assert_eq!(all.len(), 2);
        let eurobeat = all.iter().find(|p| p.name == "eurobeat").unwrap();
        assert_eq!(eurobeat.tracks.len(), 2);
        let other = all.iter().find(|p| p.name == "other").unwrap();
        assert_eq!(other.tracks.len(), 1);
    }

    #[tokio::test]
    async fn delete_removes_the_playlist_and_its_tracks() {
        let db = crate::mem_db().await;
        let store = PlaylistStore::new(db.clone());
        let playlist = sample_playlist();
        store.upsert(&playlist).await.unwrap();
        store.delete(&playlist.id).await.unwrap();
        assert!(store.get(&playlist.id).await.unwrap().is_none());
        let leftover: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playlist_tracks")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(leftover, 0);
    }

    #[tokio::test]
    async fn get_missing_returns_none() {
        let db = crate::mem_db().await;
        let store = PlaylistStore::new(db.clone());
        assert!(store
            .get(&agpeer_playlist::new_playlist_id())
            .await
            .unwrap()
            .is_none());
    }
}
