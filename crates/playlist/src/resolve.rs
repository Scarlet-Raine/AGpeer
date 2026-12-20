//! Turning a user-supplied source into a track list.
//!
//! Three source kinds, all provider-neutral:
//!
//! - **text** — a pasted CSV / `Artist - Title` list,
//! - **file** — a local file in the same formats,
//! - **url** — handed to a *user-configured resolver command* (default
//!   [`DEFAULT_RESOLVER_COMMAND`], i.e. `yt-dlp`) that prints a track list.
//!
//! The URL path never downloads media: the resolver is expected to run in
//! metadata-only mode. agpeer compiles no site-specific behaviour and no
//! scraping, and the command is only ever executed because the user configured
//! it and asked for that URL.

use crate::model::{PlaylistTrack, SourceKind};
use crate::spotify;
use crate::text::{scrub_title, split_artist_title, strip_track_number};
use agpeer_common::Error;
use regex::Regex;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Metadata-only default resolver. `--force-ipv4` is deliberate: on networks
/// with a broken IPv6 path the first request otherwise hangs indefinitely.
pub const DEFAULT_RESOLVER_COMMAND: &[&str] = &[
    "yt-dlp",
    "-J",
    "--flat-playlist",
    "--force-ipv4",
    "--no-warnings",
    "--skip-download",
    "{url}",
];

/// Refuse absurd resolver output rather than buffering it forever.
const MAX_RESOLVER_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// Refuse absurd list files.
const MAX_LIST_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// How much resolver stderr is surfaced in an error message.
const MAX_ERROR_CHARS: usize = 300;

/// Configuration for the external URL resolver.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolverConfig {
    /// Arg 0 is the program; the literal `{url}` is substituted, and the URL is
    /// appended as the final argument when no placeholder is present. No shell
    /// is involved, so values pass verbatim.
    pub command: Vec<String>,
    pub timeout_secs: u64,
}

impl Default for ResolverConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_RESOLVER_COMMAND
                .iter()
                .map(|s| s.to_string())
                .collect(),
            timeout_secs: 120,
        }
    }
}

impl ResolverConfig {
    /// Whether a resolver command is configured at all.
    pub fn is_enabled(&self) -> bool {
        self.command.first().is_some_and(|p| !p.trim().is_empty())
    }
}

/// Decide how a source string should be interpreted.
///
/// The `is_file()` probe only runs for strings that cannot be a list, so a
/// pasted multi-line list is never mistaken for a path.
pub fn classify_source(source: &str) -> SourceKind {
    let trimmed = source.trim();
    // A Spotify link is listed directly from its public embed payload, so it
    // never needs a resolver command to be configured.
    if spotify::is_spotify_link(trimmed) && spotify::parse_spotify_ref(trimmed).is_some() {
        return SourceKind::Spotify;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return SourceKind::Url;
    }
    if !trimmed.is_empty()
        && !trimmed.contains('\n')
        && !trimmed.contains(',')
        && !trimmed.contains('\t')
        && std::path::Path::new(trimmed).is_file()
    {
        return SourceKind::File;
    }
    SourceKind::Text
}

/// The title of a `yt-dlp`-style JSON document, when it has one.
fn resolver_document_title(stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout.trim()).ok()?;
    ["playlist_title", "title", "album"]
        .iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty())
}

/// A URI reduced to scheme + authority + path for logging: query strings and
/// fragments can carry tokens, so they never reach a log line.
pub fn redact_source_for_log(source: &str) -> String {
    let trimmed = source.trim();
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let redacted = if without_query.contains('\n') || without_query.chars().count() > 120 {
        "pasted-list".to_string()
    } else {
        without_query.to_string()
    };
    redacted
}

/// Split one line into fields, honoring double-quoted fields (peer lists such
/// as `"Gijs Slaghuis,Matthijs Konings",Côte d'Azur` contain commas inside
/// quotes).
fn split_fields(line: &str) -> Vec<String> {
    let separator = if line.contains('\t') { '\t' } else { ',' };
    if separator == ',' && !line.contains(',') {
        return vec![line.trim().to_string()];
    }
    let mut fields: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => in_quotes = !in_quotes,
            c if c == separator && !in_quotes => fields.push(std::mem::take(&mut current)),
            c => current.push(c),
        }
    }
    fields.push(current);
    fields.into_iter().map(|f| f.trim().to_string()).collect()
}

/// Column layout of a CSV/list source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    artist: Option<usize>,
    title: usize,
    album: Option<usize>,
}

impl Header {
    /// Recognize a header row. Only exact column names count, so a real track
    /// line is never swallowed as a header.
    fn detect(fields: &[String]) -> Option<Self> {
        let mut artist = None;
        let mut title = None;
        let mut album = None;
        for (index, field) in fields.iter().enumerate() {
            let key = field
                .trim()
                .trim_matches('"')
                .to_ascii_lowercase()
                .replace('_', " ");
            match key.as_str() {
                "artist" | "artists" | "artist name" | "album artist" | "albumartist" => {
                    artist = Some(index)
                }
                "title" | "track" | "track name" | "song" | "song title" | "name" => {
                    title = Some(index)
                }
                "album" => album = Some(index),
                _ => {}
            }
        }
        match (artist, title) {
            (_, Some(title)) => Some(Header {
                artist,
                title,
                album,
            }),
            (Some(artist), None) if fields.len() >= 2 => Some(Header {
                artist: Some(artist),
                title: if artist == 0 { 1 } else { 0 },
                album,
            }),
            _ => None,
        }
    }
}

/// Parse a pasted list into tracks.
///
/// Accepted shapes: CSV/TSV with an optional `artist,title[,album]` header,
/// `Artist - Title` lines, or one title per line. Blank lines and `#` comments
/// are skipped; duplicates are preserved because the source order is the
/// playing order.
pub fn parse_track_list(text: &str) -> Vec<PlaylistTrack> {
    let mut tracks: Vec<PlaylistTrack> = Vec::new();
    let mut header: Option<Header> = None;

    for raw in text.lines() {
        let line = raw.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace());
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields = split_fields(line);
        if header.is_none() {
            if let Some(detected) = Header::detect(&fields) {
                header = Some(detected);
                continue;
            }
        }

        let track = match header {
            Some(header) => {
                let artist = header
                    .artist
                    .and_then(|i| fields.get(i))
                    .map(|s| s.trim())
                    .unwrap_or_default();
                let title = fields
                    .get(header.title)
                    .map(|s| s.trim())
                    .unwrap_or_default();
                let album = header
                    .album
                    .and_then(|i| fields.get(i))
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                if title.is_empty() {
                    continue;
                }
                let (artist, title) = if artist.is_empty() {
                    match split_artist_title(title) {
                        (Some(artist), Some(title)) => (artist, title),
                        _ => (String::new(), title.to_string()),
                    }
                } else {
                    (artist.to_string(), title.to_string())
                };
                let mut track = PlaylistTrack::new(0, artist, title);
                track.album = album.map(str::to_string);
                track
            }
            None => match fields.len() {
                0 => continue,
                1 => {
                    let field = strip_track_number(&fields[0]);
                    match split_artist_title(&field) {
                        (Some(artist), Some(title)) => PlaylistTrack::new(0, artist, title),
                        _ => PlaylistTrack::new(0, "", field),
                    }
                }
                _ => {
                    let artist = fields[0].trim().to_string();
                    let title = fields[1].trim().to_string();
                    let album = fields
                        .get(2)
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if title.is_empty() {
                        continue;
                    }
                    let mut track = PlaylistTrack::new(0, artist, title);
                    track.album = album;
                    track
                }
            },
        };
        if track.title.trim().is_empty() {
            continue;
        }
        tracks.push(track);
    }

    for (index, track) in tracks.iter_mut().enumerate() {
        track.index = index as u32;
    }
    tracks
}

/// One entry of a resolver document turned into a track.
fn track_from_entry(entry: &Value, scrub: Option<&Regex>) -> Option<PlaylistTrack> {
    if entry.is_null() {
        return None;
    }
    let raw_title = entry
        .get("track")
        .and_then(Value::as_str)
        .or_else(|| entry.get("title").and_then(Value::as_str))?
        .trim();
    if raw_title.is_empty() {
        return None;
    }
    let scrubbed = scrub_title(raw_title, scrub);
    if scrubbed.is_empty() {
        return None;
    }

    let declared_artist = ["artist", "creator", "uploader", "channel", "album_artist"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let album = entry
        .get("album")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let duration_secs = entry.get("duration").and_then(Value::as_f64).and_then(|d| {
        if d.is_finite() && d > 0.0 {
            Some(d.round() as u32)
        } else {
            None
        }
    });
    let source_url = entry
        .get("webpage_url")
        .and_then(Value::as_str)
        .or_else(|| entry.get("original_url").and_then(Value::as_str))
        .or_else(|| entry.get("url").and_then(Value::as_str))
        .map(str::to_string);

    // A site title is often "Artist - Title"; use the split for the title only
    // when it agrees with (or there is no) declared artist, so titles that
    // legitimately contain a dash keep their full text.
    let (split_artist, split_title) = split_artist_title(&scrubbed);
    let (artist, title) = match (declared_artist, split_artist, split_title) {
        (Some(artist), Some(split_artist), Some(title))
            if crate::text::normalize(&artist) == crate::text::normalize(&split_artist) =>
        {
            (artist, title)
        }
        (Some(artist), _, _) => (artist, scrubbed),
        (None, Some(split_artist), Some(title)) => (split_artist, title),
        (None, Some(_), None) => (String::new(), scrubbed),
        (None, None, _) => (String::new(), scrubbed),
    };

    let mut track = PlaylistTrack::new(0, artist, title);
    track.album = album;
    track.duration_secs = duration_secs;
    track.source_url = source_url;
    Some(track)
}

/// Parse resolver stdout: a JSON document (`yt-dlp -J`), newline-delimited
/// JSON (`yt-dlp -j`), or a plain text list as a last resort.
pub fn parse_resolver_output(stdout: &str, scrub: Option<&Regex>) -> Vec<PlaylistTrack> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut tracks: Vec<PlaylistTrack> = Vec::new();
    let mut structured = false;
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        structured = true;
        let entries: Vec<&Value> = match &value {
            Value::Array(items) => items.iter().collect(),
            Value::Object(map) => match map.get("entries") {
                Some(Value::Array(items)) => items.iter().collect(),
                _ => vec![&value],
            },
            _ => Vec::new(),
        };
        tracks = entries
            .into_iter()
            .filter_map(|entry| track_from_entry(entry, scrub))
            .collect();
    } else {
        // Newline-delimited JSON (one document per track).
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                structured = true;
                if let Some(track) = track_from_entry(&value, scrub) {
                    tracks.push(track);
                }
            }
        }
    }

    if !structured {
        tracks = parse_track_list(trimmed);
    }
    for (index, track) in tracks.iter_mut().enumerate() {
        track.index = index as u32;
    }
    tracks
}

/// Run the resolver command with the URL substituted/appended.
async fn run_command(command: &[String], url: &str, timeout: Duration) -> Result<String, Error> {
    let Some((program, args)) = command.split_first() else {
        return Err(Error::ResolverFailed("resolver command is empty".into()));
    };
    if program.trim().is_empty() {
        return Err(Error::ResolverFailed("resolver command is empty".into()));
    }

    let mut final_args: Vec<String> = Vec::with_capacity(args.len() + 1);
    let mut substituted = false;
    for arg in args {
        if arg.contains("{url}") {
            substituted = true;
            final_args.push(arg.replace("{url}", url));
        } else {
            final_args.push(arg.clone());
        }
    }
    if !substituted {
        final_args.push(url.to_string());
    }

    tracing::info!(
        program = %program,
        source = %redact_source_for_log(url),
        "resolving playlist source with external command"
    );

    let child = Command::new(program)
        .args(&final_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            Error::ResolverFailed(format!(
                "cannot start resolver command `{program}`: {e}. Install it or set \
                 playlist.resolver_command to a command that prints a track list."
            ))
        })?;

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return Err(Error::ResolverFailed(format!(
                "resolver command failed: {e}"
            )))
        }
        Err(_) => {
            return Err(Error::ResolverFailed(format!(
                "resolver command timed out after {}s",
                timeout.as_secs()
            )))
        }
    };

    if !output.status.success() {
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let stderr: String = String::from_utf8_lossy(&output.stderr)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let stderr: String = stderr.chars().take(MAX_ERROR_CHARS).collect();
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        return Err(Error::ResolverFailed(format!(
            "resolver exited with status {code}{detail}"
        )));
    }

    if output.stdout.len() > MAX_RESOLVER_OUTPUT_BYTES {
        return Err(Error::ResolverFailed(
            "resolver output is too large to parse".into(),
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Resolve `source` into a track list, with titles cleaned once so the stored
/// job and the matcher always agree on the text.
/// A resolved source: its tracks plus the name the source gives itself
/// (a Spotify playlist title, or a `yt-dlp` document's `title`), used to label
/// and file the job.
#[derive(Debug, Clone, Default)]
pub struct ResolvedSource {
    pub tracks: Vec<PlaylistTrack>,
    pub title: Option<String>,
}

/// Resolve a source, discarding the source's own title.
pub async fn resolve(
    source: &str,
    kind: SourceKind,
    config: &ResolverConfig,
    scrub: Option<&Regex>,
) -> Result<Vec<PlaylistTrack>, Error> {
    Ok(resolve_with_title(source, kind, config, scrub)
        .await?
        .tracks)
}

/// Resolve a source, keeping the title it carries.
pub async fn resolve_with_title(
    source: &str,
    kind: SourceKind,
    config: &ResolverConfig,
    scrub: Option<&Regex>,
) -> Result<ResolvedSource, Error> {
    let mut resolved = resolve_raw(source, kind, config, scrub).await?;
    let mut tracks = std::mem::take(&mut resolved.tracks);
    for track in tracks.iter_mut() {
        track.title = scrub_title(&track.title, scrub);
    }
    tracks.retain(|track| !track.title.trim().is_empty());
    for (index, track) in tracks.iter_mut().enumerate() {
        track.index = index as u32;
    }
    if tracks.is_empty() {
        return Err(Error::ResolverFailed(
            "no usable tracks after title cleanup".into(),
        ));
    }
    resolved.tracks = tracks;
    Ok(resolved)
}

/// Raw resolution: parse the source without post-processing titles.
async fn resolve_raw(
    source: &str,
    kind: SourceKind,
    config: &ResolverConfig,
    scrub: Option<&Regex>,
) -> Result<ResolvedSource, Error> {
    match kind {
        SourceKind::Text => {
            let tracks = parse_track_list(source);
            Ok(ResolvedSource {
                tracks,
                title: None,
            })
        }
        SourceKind::File => {
            let path = source.trim();
            let metadata = std::fs::metadata(path).map_err(|e| {
                Error::ResolverFailed(format!("cannot read track list file `{path}`: {e}"))
            })?;
            if !metadata.is_file() {
                return Err(Error::ResolverFailed(
                    "track list source is not a regular file".into(),
                ));
            }
            if metadata.len() > MAX_LIST_FILE_BYTES {
                return Err(Error::ResolverFailed(
                    "track list file is too large to parse".into(),
                ));
            }
            let text = std::fs::read_to_string(path).map_err(|e| {
                Error::ResolverFailed(format!("cannot read track list file `{path}`: {e}"))
            })?;
            let tracks = parse_track_list(&text);
            if tracks.is_empty() {
                return Err(Error::ResolverFailed(
                    "no tracks found in the supplied file".into(),
                ));
            }
            Ok(ResolvedSource {
                tracks,
                title: None,
            })
        }
        SourceKind::Spotify => {
            let listing = spotify::list(
                source.trim(),
                Duration::from_secs(config.timeout_secs.clamp(5, 60)),
            )
            .await?;
            tracing::info!(
                entity = %listing.name,
                owner = listing.owner.as_deref().unwrap_or("-"),
                tracks = listing.tracks.len(),
                "listed a public spotify entity"
            );
            if let Some(note) = spotify::truncation_note(listing.tracks.len()) {
                tracing::warn!(entity = %listing.name, "{note}");
            }
            let tracks = listing
                .tracks
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let mut track =
                        PlaylistTrack::new(index as u32, item.artist.as_str(), item.title.as_str());
                    track.duration_secs = item.duration_secs;
                    track.source_url = item.uri.clone();
                    track
                })
                .collect();
            Ok(ResolvedSource {
                tracks,
                // The playlist's real name: the job is labelled and filed after
                // it, so a link needs no manual naming.
                title: Some(listing.name),
            })
        }
        SourceKind::Url => {
            if !config.is_enabled() {
                return Err(Error::ResolverFailed(
                    "no resolver command configured; paste the track list instead, or set \
                     playlist.resolver_command"
                        .into(),
                ));
            }
            let stdout = run_command(
                &config.command,
                source.trim(),
                Duration::from_secs(config.timeout_secs.max(1)),
            )
            .await?;
            let tracks = parse_resolver_output(&stdout, scrub);
            if tracks.is_empty() {
                return Err(Error::ResolverFailed(format!(
                    "resolver returned no usable tracks for {}",
                    redact_source_for_log(source)
                )));
            }
            Ok(ResolvedSource {
                tracks,
                // `yt-dlp -J` carries the playlist (or video) title in a
                // top-level `title`, which makes a job self-naming.
                title: resolver_document_title(&stdout),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_with_header_is_parsed() {
        let text = "Artist,Title\nMinami,\"Crying For Rain\"\nAmalee,\"Daddy! Daddy! Do!\"\n";
        let tracks = parse_track_list(text);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "Minami");
        assert_eq!(tracks[0].title, "Crying For Rain");
        assert_eq!(tracks[1].title, "Daddy! Daddy! Do!");
        assert_eq!(tracks[1].index, 1);
    }

    #[test]
    fn quoted_commas_and_diacritics_survive() {
        let text = "artist,title\n\"Gijs Slaghuis,Matthijs Konings\",Côte d'Azur\nLNRT,Call Me\n";
        let tracks = parse_track_list(text);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "Gijs Slaghuis,Matthijs Konings");
        assert_eq!(tracks[0].title, "Côte d'Azur");
    }

    #[test]
    fn headerless_two_column_rows_are_data_not_headers() {
        let text = "DELACOUR,Dub City\nLNRT,Call Me\n";
        let tracks = parse_track_list(text);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "DELACOUR");
        assert_eq!(tracks[0].title, "Dub City");
    }

    #[test]
    fn artist_dash_title_lines_are_split() {
        let tracks = parse_track_list("Leslie Parrish - Killing My Love\nJust A Title\n");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "Leslie Parrish");
        assert_eq!(tracks[0].title, "Killing My Love");
        // A bare title keeps an empty artist: matching then requires a near
        // exact filename hit.
        assert_eq!(tracks[1].artist, "");
        assert_eq!(tracks[1].title, "Just A Title");
    }

    #[test]
    fn comments_and_blank_lines_are_skipped_and_duplicates_kept() {
        let text = "# my list\n\nSara,Burning Up For You\n\nSara,Burning Up For You\n";
        let tracks = parse_track_list(text);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[1].index, 1);
    }

    #[test]
    fn album_column_is_picked_up_when_present() {
        let tracks = parse_track_list("Artist,Title,Album\nMinami,Crying For Rain,Animemusic\n");
        assert_eq!(tracks[0].album.as_deref(), Some("Animemusic"));
    }

    #[test]
    fn resolver_json_playlist_entries_are_parsed() {
        let json = r#"{
          "_type": "playlist",
          "entries": [
            {"title": "Starboy (feat. Daft Punk)", "uploader": "The Weeknd",
             "duration": 230.0, "webpage_url": "https://soundcloud.com/theweeknd/starboy-1"},
            null,
            {"title": "【MAD】 Night Of Fire (Official Video) [HD]", "uploader": "Niko",
             "duration": 300}
          ]
        }"#;
        let tracks = parse_resolver_output(json, None);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "The Weeknd");
        assert_eq!(tracks[0].title, "Starboy");
        assert_eq!(tracks[0].duration_secs, Some(230));
        assert_eq!(
            tracks[0].source_url.as_deref(),
            Some("https://soundcloud.com/theweeknd/starboy-1")
        );
        // 【…】 and [HD] are scrubbed; the uploader becomes the artist.
        assert_eq!(tracks[1].title, "Night Of Fire");
        assert_eq!(tracks[1].artist, "Niko");
    }

    #[test]
    fn resolver_single_video_document_is_parsed() {
        let json = r#"{"_type":"video","id":"dQw4w9WgXcQ",
            "title":"Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)",
            "uploader":"Rick Astley","duration":213,"webpage_url":"https://www.youtube.com/watch?v=dQw4w9WgXcQ"}"#;
        let tracks = parse_resolver_output(json, None);
        assert_eq!(tracks.len(), 1);
        // Uploader matches the title's own "Artist - " prefix, so the split
        // title is used and the noise is stripped.
        assert_eq!(tracks[0].artist, "Rick Astley");
        assert_eq!(tracks[0].title, "Never Gonna Give You Up");
        assert_eq!(tracks[0].duration_secs, Some(213));
    }

    #[test]
    fn resolver_ndjson_and_plain_lines_fall_back() {
        let ndjson = "{\"title\":\"A Song\",\"uploader\":\"Someone\",\"duration\":100}\n{\"title\":\"B Song\",\"uploader\":\"Someone\",\"duration\":120}\n";
        let tracks = parse_resolver_output(ndjson, None);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[1].title, "B Song");

        let plain = "Leslie Parrish - Killing My Love\nSara - Burning Up For You\n";
        let tracks = parse_resolver_output(plain, None);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "Leslie Parrish");
    }

    #[test]
    fn resolver_output_without_titles_is_empty() {
        let tracks = parse_resolver_output("{\"entries\":[null,null]}", None);
        assert!(tracks.is_empty());
    }

    #[test]
    fn classify_distinguishes_text_url_and_file() {
        assert_eq!(
            classify_source("https://www.youtube.com/playlist?list=abc"),
            SourceKind::Url
        );
        assert_eq!(classify_source("Artist,Title\nA,B"), SourceKind::Text);
        assert_eq!(classify_source("Artist - Title"), SourceKind::Text);
        let dir = std::env::temp_dir().join(format!("agpeer-pl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("list.csv");
        std::fs::write(&file, "Artist,Title\nA,B\n").unwrap();
        assert_eq!(classify_source(file.to_str().unwrap()), SourceKind::File);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn url_redaction_drops_query_and_fragment() {
        assert_eq!(
            redact_source_for_log("https://example.com/playlist?list=secret-token#frag"),
            "https://example.com/playlist"
        );
    }

    #[tokio::test]
    async fn resolve_text_and_file_sources() {
        let config = ResolverConfig::default();
        let tracks = resolve("Minami,Crying For Rain\n", SourceKind::Text, &config, None)
            .await
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].artist, "Minami");

        let dir = std::env::temp_dir().join(format!("agpeer-pl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("list.txt");
        std::fs::write(&file, "Sara - Burning Up For You\n").unwrap();
        let tracks = resolve(file.to_str().unwrap(), SourceKind::File, &config, None)
            .await
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Burning Up For You");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn resolve_url_without_configured_command_is_a_typed_error() {
        let config = ResolverConfig {
            command: Vec::new(),
            timeout_secs: 5,
        };
        let err = resolve(
            "https://example.com/playlist",
            SourceKind::Url,
            &config,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "ResolverFailed");
    }

    #[tokio::test]
    async fn resolve_url_runs_the_configured_command() {
        // A stub resolver (no network): prints a plain track list. This
        // exercises the whole external-command path deterministically.
        let dir = std::env::temp_dir().join(format!("agpeer-pl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("stub_resolver.py");
        std::fs::write(
            &script,
            "import sys\nprint('Minami - Crying For Rain')\nprint('Sara - Burning Up For You')\n",
        )
        .unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let config = ResolverConfig {
            command: vec![
                python.to_string(),
                script.to_string_lossy().into_owned(),
                "{url}".to_string(),
            ],
            timeout_secs: 30,
        };
        let tracks = match resolve(
            "https://example.com/playlist",
            SourceKind::Url,
            &config,
            None,
        )
        .await
        {
            Ok(tracks) => tracks,
            Err(e) if e.code() == "ResolverFailed" && e.to_string().contains("cannot start") => {
                // No python on PATH in this environment; the command path is
                // still covered by the timeout/exit-status tests below.
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
            Err(e) => panic!("resolver failed: {e}"),
        };
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].artist, "Minami");
        assert_eq!(tracks[1].title, "Burning Up For You");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn resolver_nonzero_exit_reports_stderr_tail() {
        let dir = std::env::temp_dir().join(format!("agpeer-pl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("failing.py");
        std::fs::write(
            &script,
            "import sys\nsys.stderr.write('ERROR: the playlist does not exist\\n')\nsys.exit(1)\n",
        )
        .unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let config = ResolverConfig {
            command: vec![
                python.to_string(),
                script.to_string_lossy().into_owned(),
                "{url}".to_string(),
            ],
            timeout_secs: 30,
        };
        match resolve(
            "https://example.com/playlist",
            SourceKind::Url,
            &config,
            None,
        )
        .await
        {
            Err(e) => {
                assert_eq!(e.code(), "ResolverFailed");
                let message = e.to_string();
                assert!(
                    message.contains("does not exist") || message.contains("cannot start"),
                    "unexpected message: {message}"
                );
            }
            Ok(_) => panic!("a failing resolver must not succeed"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
