//! Public Spotify *listing*: a playlist/album/track link becomes a track list.
//!
//! Metadata only. No credentials, no audio, no DRM: this reads the public
//! embed payload that `open.spotify.com` serves to any browser for a public
//! playlist, and hands back `Artist`, `Title`, `Album` and duration so the
//! matcher can look the tracks up on Soulseek.
//!
//! Why not the official Web API: `GET /v1/playlists/{id}` needs a
//! client-credentials token, and Spotify now refuses those tokens unless the
//! app owner has Premium ("Active premium subscription required for the owner
//! of the app"). The token endpoint still succeeds, so the failure only shows
//! up on the first data call. The embed payload has no such requirement and
//! covers the common case, at the cost of a listing ceiling
//! ([`EMBED_TRACK_LIMIT`] tracks, which is where Spotify stops rendering
//! "load more" without a session).
//!
//! [`list`] is the entry point; [`parse_embed_html`] is the pure half so the
//! parser can be tested without network access.

use std::time::Duration;

use agpeer_common::Error;
use serde_json::Value;

/// Most tracks the public embed payload lists for one entity.
pub const EMBED_TRACK_LIMIT: usize = 100;

/// Upper bound on the embed document we are willing to read.
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;

const EMBED_BASE: &str = "https://open.spotify.com/embed";

/// A browser user agent: the embed endpoint serves a plain JSON payload to
/// browsers and an empty shell to obvious scrapers.
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) agpeer/0.1";

/// What a Spotify link points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyEntity {
    Playlist,
    Album,
    Track,
}

impl SpotifyEntity {
    pub fn as_str(&self) -> &'static str {
        match self {
            SpotifyEntity::Playlist => "playlist",
            SpotifyEntity::Album => "album",
            SpotifyEntity::Track => "track",
        }
    }

    fn parse(segment: &str) -> Option<Self> {
        match segment {
            "playlist" => Some(SpotifyEntity::Playlist),
            "album" => Some(SpotifyEntity::Album),
            "track" => Some(SpotifyEntity::Track),
            _ => None,
        }
    }
}

/// A recognised Spotify link: the entity kind plus its base62 id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyRef {
    pub entity: SpotifyEntity,
    pub id: String,
}

impl SpotifyRef {
    fn embed_url(&self) -> String {
        format!("{EMBED_BASE}/{}/{}", self.entity.as_str(), self.id)
    }
}

/// One listed track, before it becomes a [`crate::model::PlaylistTrack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyTrack {
    pub title: String,
    pub artist: String,
    pub duration_secs: Option<u32>,
    /// `spotify:track:…`, kept as the provenance of the entry.
    pub uri: Option<String>,
}

/// The resolved listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyListing {
    /// Playlist / album name.
    pub name: String,
    /// Playlist owner, or the album/track artist.
    pub owner: Option<String>,
    pub tracks: Vec<SpotifyTrack>,
    /// True when the listing hit [`EMBED_TRACK_LIMIT`], so the entity probably
    /// contains more tracks than were returned.
    pub truncated: bool,
}

/// Is this string a Spotify link or URI we can list?
pub fn is_spotify_link(source: &str) -> bool {
    let lowered = source.trim().to_ascii_lowercase();
    lowered.contains("open.spotify.com") || lowered.starts_with("spotify:")
}

/// Parse `open.spotify.com/<kind>/<id>`, locale-prefixed links, the legacy
/// `/user/<user>/playlist/<id>` form, and `spotify:<kind>:<id>` URIs.
pub fn parse_spotify_ref(source: &str) -> Option<SpotifyRef> {
    let trimmed = source.trim();
    let lowered = trimmed.to_ascii_lowercase();

    // spotify:playlist:37i9dQZF1DX... — split the *original* text: Spotify ids
    // are case-sensitive base62, so the kind is lowercased but the id is not.
    if lowered.starts_with("spotify:") {
        let mut parts = trimmed.split(':');
        parts.next()?;
        let entity = SpotifyEntity::parse(&parts.next()?.to_ascii_lowercase())?;
        let id = parts.next()?.to_string();
        return valid_id(&id).then_some(SpotifyRef { entity, id });
    }

    if !lowered.contains("open.spotify.com") {
        return None;
    }

    // Cut the scheme, host and any query/fragment, then look for the last
    // "<kind>/<id>" pair (handles /intl-de/… and /user/x/playlist/… forms).
    let after_host = trimmed.split("open.spotify.com").nth(1)?;
    let path = after_host
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_matches('/');

    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    for pair in segments.windows(2) {
        let Some(entity) = SpotifyEntity::parse(&pair[0].to_ascii_lowercase()) else {
            continue;
        };
        let id = pair[1].to_string();
        if valid_id(&id) {
            return Some(SpotifyRef { entity, id });
        }
    }
    None
}

/// Spotify ids are base62; anything else is a stale or malformed link.
fn valid_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// A note to show when the listing stopped at the embed ceiling.
pub fn truncation_note(track_count: usize) -> Option<String> {
    (track_count >= EMBED_TRACK_LIMIT).then(|| {
        format!(
            "Spotify's public embed lists at most {EMBED_TRACK_LIMIT} tracks, so this may be \
             shorter than the real playlist; paste the remaining tracks, or point \
             [playlist].resolver_command at another tool, to cover the rest"
        )
    })
}

/// Fetch and parse a public Spotify entity into a track list.
pub async fn list(source: &str, timeout: Duration) -> Result<SpotifyListing, Error> {
    let reference = parse_spotify_ref(source).ok_or_else(|| {
        Error::ResolverFailed(format!(
            "spotify: could not read a playlist, album or track id out of `{}`",
            source.trim()
        ))
    })?;

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| Error::ResolverFailed(format!("spotify: http client: {e}")))?;

    let url = reference.embed_url();
    let response = client.get(&url).send().await.map_err(|e| {
        Error::ResolverFailed(format!("spotify: could not reach open.spotify.com: {e}"))
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(Error::ResolverFailed(format!(
            "spotify: open.spotify.com answered {status} for this {} (is it public?)",
            reference.entity.as_str()
        )));
    }

    let body = response
        .bytes()
        .await
        .map_err(|e| Error::ResolverFailed(format!("spotify: could not read the page: {e}")))?;
    if body.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::ResolverFailed(
            "spotify: embed document is unexpectedly large; refusing to parse it".into(),
        ));
    }
    let html = String::from_utf8_lossy(&body);
    parse_embed_html(&html)
}

/// Pull the track list out of an embed document. Pure, so it is testable.
pub fn parse_embed_html(html: &str) -> Result<SpotifyListing, Error> {
    let payload = extract_next_data(html).ok_or_else(|| {
        Error::ResolverFailed(
            "spotify: the embed payload carried no listing (private playlist, or Spotify changed \
             the page)"
                .into(),
        )
    })?;

    let name = payload
        .get("name")
        .or_else(|| payload.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("spotify")
        .to_string();
    let owner = payload
        .get("subtitle")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string);

    let entries = find_track_list(&payload).ok_or_else(|| {
        Error::ResolverFailed(
            "spotify: the embed payload carried no track list (playlist may be empty)".into(),
        )
    })?;

    let mut tracks: Vec<SpotifyTrack> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for entry in entries {
        // Only audio tracks: a playlist may also hold podcast episodes.
        if let Some(kind) = entry.get("entityType").and_then(Value::as_str) {
            if !kind.eq_ignore_ascii_case("track") {
                continue;
            }
        }
        let Some(title) = entry.get("title").and_then(Value::as_str) else {
            continue;
        };
        if title.trim().is_empty() {
            continue;
        }
        let uri = entry
            .get("uri")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string);
        if let Some(uri) = &uri {
            if seen.iter().any(|known| known == uri) {
                continue;
            }
            seen.push(uri.clone());
        }
        tracks.push(SpotifyTrack {
            title: clean_text(title),
            artist: clean_text(
                entry
                    .get("subtitle")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            // The embed reports milliseconds.
            duration_secs: entry
                .get("duration")
                .and_then(Value::as_u64)
                .filter(|ms| *ms > 0)
                .map(|ms| (ms / 1000) as u32),
            uri,
        });
    }

    if tracks.is_empty() {
        return Err(Error::ResolverFailed(
            "spotify: the listing contained no playable tracks".into(),
        ));
    }

    let truncated = tracks.len() >= EMBED_TRACK_LIMIT;
    Ok(SpotifyListing {
        name,
        owner,
        tracks,
        truncated,
    })
}

/// Collapse the whitespace the embed payload uses: artist lists are joined
/// with non-breaking spaces, which would otherwise reach the Soulseek query
/// and the UI table verbatim.
fn clean_text(text: &str) -> String {
    text.replace('\u{a0}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `entity` object of the Next.js state blob the embed page ships.
fn extract_next_data(html: &str) -> Option<Value> {
    let marker = "id=\"__NEXT_DATA__\"";
    let start = html.find(marker)?;
    let json_start = html[start..].find('>')? + start + 1;
    let json_end = html[json_start..].find("</script>")? + json_start;
    let document: Value = serde_json::from_str(html[json_start..json_end].trim()).ok()?;
    document
        .get("props")
        .and_then(|props| props.get("pageProps"))
        .and_then(|page| page.get("state"))
        .and_then(|state| state.get("data"))
        .and_then(|data| data.get("entity"))
        .cloned()
        .or(Some(document))
}

/// Depth-first search for the first `trackList` array of objects.
///
/// The key path differs between entity kinds (`state.data.entity.trackList`
/// for a playlist, nested payloads for an album), so we look for the shape
/// rather than a fixed path.
fn find_track_list(value: &Value) -> Option<&Vec<Value>> {
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("trackList") {
                if items.iter().any(|item| item.is_object()) {
                    return Some(items);
                }
            }
            map.values().find_map(find_track_list)
        }
        Value::Array(items) => items.iter().find_map(find_track_list),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMBED_FIXTURE: &str = r#"<!DOCTYPE html><html><body>
<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{
  "type":"playlist","name":"HOUSE UNRELEASED BANGERS 2026","subtitle":"Talermo",
  "trackList":[
    {"uri":"spotify:track:1xFuZRggcE0h4b4TpqwWZh","title":"DAWNLINE Better Than Me - Unreleased","subtitle":"Night Nyx","duration":73271,"entityType":"track"},
    {"uri":"spotify:track:0F1inu4eXPPDixzrBkdEi7","title":"Renegade Master - Remix","subtitle":"Vermont","duration":64753,"entityType":"track"},
    {"uri":"spotify:episode:abc","title":"An episode","subtitle":"Someone","duration":600000,"entityType":"episode"},
    {"uri":"spotify:track:1xFuZRggcE0h4b4TpqwWZh","title":"duplicate","subtitle":"Night Nyx","duration":73271,"entityType":"track"}
  ]}}}}}}</script></body></html>"#;

    #[test]
    fn links_are_recognised() {
        let expected = |entity, id: &str| SpotifyRef {
            entity,
            id: id.to_string(),
        };
        let id = "3b28XK3cQxgAuPO1R3Fsn9";
        for source in [
            format!("https://open.spotify.com/playlist/{id}"),
            format!("https://open.spotify.com/playlist/{id}?si=abc123"),
            format!("open.spotify.com/intl-de/playlist/{id}"),
            format!("https://open.spotify.com/user/someone/playlist/{id}"),
            format!("spotify:playlist:{id}"),
            format!("  https://open.spotify.com/playlist/{id}  "),
        ] {
            assert_eq!(
                parse_spotify_ref(&source),
                Some(expected(SpotifyEntity::Playlist, id)),
                "{source}"
            );
        }
        assert_eq!(
            parse_spotify_ref("https://open.spotify.com/album/1DFixLWuPkv3KT3TnV35m3"),
            Some(expected(SpotifyEntity::Album, "1DFixLWuPkv3KT3TnV35m3"))
        );
        assert!(is_spotify_link("https://open.spotify.com/playlist/x"));
        assert!(!is_spotify_link("https://example.com/playlist/x"));
        // A spotify host without a usable id must not resolve.
        assert_eq!(
            parse_spotify_ref("https://open.spotify.com/artist/xyz"),
            None
        );
    }

    #[test]
    fn the_embed_payload_is_mapped() {
        let listing = parse_embed_html(EMBED_FIXTURE).unwrap();
        assert_eq!(listing.name, "HOUSE UNRELEASED BANGERS 2026");
        assert_eq!(listing.owner.as_deref(), Some("Talermo"));
        assert!(!listing.truncated);
        assert_eq!(listing.tracks.len(), 2, "episode + duplicate dropped");
        assert_eq!(
            listing.tracks[0].title,
            "DAWNLINE Better Than Me - Unreleased"
        );
        assert_eq!(listing.tracks[0].artist, "Night Nyx");
        assert_eq!(listing.tracks[0].duration_secs, Some(73));
        assert_eq!(listing.tracks[1].artist, "Vermont");
        assert_eq!(
            listing.tracks[0].uri.as_deref(),
            Some("spotify:track:1xFuZRggcE0h4b4TpqwWZh")
        );
    }

    #[test]
    fn a_payload_without_tracks_is_an_error() {
        let empty = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"empty","trackList":[]}}}}}}</script>"#;
        let err = parse_embed_html(empty).unwrap_err();
        assert_eq!(err.code(), "ResolverFailed");

        let shell = "<html><body>nothing here</body></html>";
        assert!(parse_embed_html(shell).is_err());
    }

    #[test]
    fn non_breaking_spaces_are_normalised() {
        let fixture = EMBED_FIXTURE.replace("Night Nyx", "Night\u{a0}Nyx");
        let listing = parse_embed_html(&fixture).unwrap();
        assert_eq!(listing.tracks[0].artist, "Night Nyx");
    }

    #[test]
    fn hitting_the_ceiling_is_reported() {
        assert!(truncation_note(EMBED_TRACK_LIMIT).is_some());
        assert!(truncation_note(EMBED_TRACK_LIMIT + 5).is_some());
        assert!(truncation_note(3).is_none());
    }
}
