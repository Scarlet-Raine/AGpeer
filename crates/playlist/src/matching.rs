//! Candidate scoring: does this search result contain the track we asked for?
//!
//! Scoring is deterministic and explainable — a track's stored candidates carry
//! their score, so "why did it pick that file?" is always answerable:
//!
//! 1. **Hard gates** — format (when `format_strict`), bitrate floor, and
//!    duration tolerance. A candidate that fails a gate is not a match at all.
//! 2. **Title similarity** — the wanted title's tokens inside the peer's path
//!    (or the whole title as a substring).
//! 3. **Artist similarity** — how much of the wanted artist appears.
//! 4. **Peer quality** — free upload slots, queue depth, reported speed.

use crate::model::{FolderMode, PlaylistOptions, PlaylistTrack, TrackCandidate};
use crate::text::{is_subsequence, normalize, strip_brackets, strip_track_number, tokens};
use agpeer_common::SearchResult;
use std::collections::HashSet;

/// Extensions treated as lossless for bitrate-floor purposes.
pub const LOSSLESS_EXTENSIONS: &[&str] = &["flac", "wav", "alac", "ape", "aiff", "aif", "wv"];

pub fn is_lossless(extension: Option<&str>) -> bool {
    extension
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .is_some_and(|e| LOSSLESS_EXTENSIONS.contains(&e.as_str()))
}

/// The peer's own file name (preserving their share-index separators).
pub fn peer_filename(result: &SearchResult) -> String {
    if let Some(name) = result
        .backend_metadata
        .get("soulseek")
        .and_then(|meta| meta.get("filename"))
        .and_then(|value| value.as_str())
    {
        return name.to_string();
    }
    if result.path.is_empty() || result.path == "/" {
        result.filename.clone()
    } else {
        format!("{}/{}", result.path, result.filename)
    }
}

/// Last path component of a peer path (either separator style).
pub fn basename(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// Sanitize one folder-name component: no separators, no traversal, no control
/// characters, bounded length.
pub fn sanitize_component(input: &str) -> Option<String> {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                ' '
            } else {
                c
            }
        })
        .collect();
    // Keep only segments that carry real content, so `.`/`..` and stray
    // separators cannot survive into a library path.
    let parts: Vec<&str> = cleaned
        .split_whitespace()
        .filter(|part| part.chars().any(|c| c.is_alphanumeric()))
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join(" ").chars().take(80).collect())
}

/// Folder for one track under `<library_root>/Music`, according to
/// [`FolderMode`].
///
/// `Playlist` files the whole job together, so a playlist download lands in one
/// folder instead of a directory per artist (which, for a playlist of unrelated
/// songs, is a directory per song). A job whose name sanitizes to nothing falls
/// back to the artist, so a track is never left unfiled.
pub fn folder_for(mode: FolderMode, playlist_name: &str, track: &PlaylistTrack) -> Option<String> {
    match mode {
        FolderMode::Playlist => sanitize_component(playlist_name)
            .or_else(|| music_path_hint(track))
            .map(|folder| folder.to_string()),
        FolderMode::Artist => music_path_hint(track),
    }
}

/// `Artist/Album` (or just `Artist`) for the post-process `music_path` hint.
pub fn music_path_hint(track: &PlaylistTrack) -> Option<String> {
    let artist = sanitize_component(&track.artist)?;
    match track
        .album
        .as_deref()
        .and_then(sanitize_component)
        .filter(|album| crate::text::normalize(album) != crate::text::normalize(&artist))
    {
        Some(album) => Some(format!("{artist}/{album}")),
        None => Some(artist),
    }
}

/// Peer quality in `0.0..=1.0`: free slots are the strongest signal that a
/// download will actually start, queue depth and speed refine it.
fn peer_quality(result: &SearchResult) -> f32 {
    let mut quality = 0.5f32;
    match result.free_upload_slots {
        Some(true) => quality += 0.30,
        Some(false) => quality -= 0.20,
        None => {}
    }
    if let Some(queue_length) = result.queue_length {
        quality -= (queue_length as f32 / 50.0).min(0.40);
    }
    if let Some(speed) = result.upload_speed {
        quality += (speed as f32 / 5_000_000.0).min(0.20);
    }
    quality.clamp(0.0, 1.0)
}

/// Score one candidate against a track. `None` means "not this track".
pub fn score_candidate(
    track: &PlaylistTrack,
    result: &SearchResult,
    opts: &PlaylistOptions,
) -> Option<f32> {
    let wanted_format = opts.normalized_format();
    let extension = result
        .extension
        .as_deref()
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase());
    let lossless = is_lossless(extension.as_deref());

    // A track the user downgraded to "highest available quality" carries no
    // format requirement at all: the extension gate and the bitrate floor are
    // skipped so a good ogg/wav/mp3 match is still a match. Title and artist
    // still have to line up, so this can never pick a different song.
    let relaxed = track.any_format;
    if !relaxed {
        if let Some(format) = &wanted_format {
            if opts.format_strict && extension.as_deref() != Some(format.as_str()) {
                return None;
            }
        }
        if let Some(min_bitrate) = opts.min_bitrate {
            if !lossless && result.bitrate.unwrap_or(0) < min_bitrate {
                return None;
            }
        }
    }
    if let (Some(wanted), Some(offered)) = (track.duration_secs, result.duration) {
        if wanted > 0 && offered > 0 {
            let delta = (wanted as i64 - offered as i64).abs();
            if delta > opts.length_tolerance_secs as i64 {
                return None;
            }
        }
    }

    let candidate_norm = normalize(&format!("{} {}", result.path, result.filename));
    let candidate_tokens: Vec<String> = candidate_norm
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let candidate_set: HashSet<&str> = candidate_tokens.iter().map(String::as_str).collect();

    let title_norm = normalize(&track.title);
    if title_norm.is_empty() {
        return None;
    }
    // Title evidence comes from the part of the peer's file name that names
    // the track (see `title_subject`), not from the whole path: an album
    // folder or file name carrying the album's name — "OutKast - ATLiens -
    // 01 - You May Die (intro).flac" — puts the title into every sibling's
    // path without any of them being the song.
    let subject = title_subject(&result.filename);
    let subject_norm = normalize(&subject);
    let subject_tokens: Vec<String> = subject_norm
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let subject_set: HashSet<&str> = subject_tokens.iter().map(String::as_str).collect();
    let wanted = tokens(&track.title);
    let mut title_score = if !subject_norm.is_empty() && subject_norm.contains(&title_norm) {
        1.0
    } else if wanted.is_empty() {
        0.0
    } else {
        let matched = wanted
            .iter()
            .filter(|token| subject_set.contains(token.as_str()))
            .count();
        let coverage = matched as f32 / wanted.len() as f32;
        if is_subsequence(&wanted, &subject_tokens) {
            coverage.min(0.95)
        } else {
            (coverage * 0.85).min(0.90)
        }
    };
    // A trailing number the wanted title does not carry marks a sequel: "Late
    // Night Hype 3" contains "Late Night Hype" but is another song, and the
    // plain substring hit cannot tell them apart. Compared against the raw
    // title words, since `tokens` drops single-character words like "3".
    let title_words: Vec<&str> = title_norm.split_whitespace().collect();
    if let Some(last) = subject_tokens.last() {
        if last.chars().all(|c| c.is_ascii_digit()) && !title_words.contains(&last.as_str()) {
            title_score *= 0.4;
        }
    }
    if title_score < 0.45 {
        return None;
    }

    let artist_tokens = tokens(&track.artist);
    let artist_score = if artist_tokens.is_empty() {
        0.0
    } else {
        let matched = artist_tokens
            .iter()
            .filter(|token| candidate_set.contains(token.as_str()))
            .count();
        matched as f32 / artist_tokens.len() as f32
    };
    // A near-exact title hit stands on its own; anything looser must also show
    // a plausible artist, otherwise compilation rips of other artists win.
    if title_score < 0.85 && artist_score < 0.34 {
        return None;
    }

    let mut score = 0.62 * title_score + 0.28 * artist_score + 0.10 * peer_quality(result);
    // A candidate that carries none of the wanted artist is only a same-titled
    // song (a cover, another artist's compilation). Keep it visible for
    // diagnosis but demote it below the default threshold.
    if !artist_tokens.is_empty() && artist_score == 0.0 {
        score *= 0.5;
    }
    if relaxed {
        // Format is no longer the criterion for this track — quality decides
        // (see `select_best`) — so a lossless hit gets a nudge and no container
        // is penalised, which would otherwise push a good lossy match below
        // `min_score`.
        if lossless {
            score += 0.05;
        }
    } else if let Some(format) = &wanted_format {
        if extension.as_deref() == Some(format.as_str()) {
            score += 0.05;
        } else if !opts.format_strict {
            score -= 0.10;
        }
    } else if lossless {
        score += 0.03;
    }
    Some(score.clamp(0.0, 1.0))
}

/// Order the candidates we will actually try, best first.
///
/// The best-scoring candidate always leads, but candidates within
/// [`TRY_MARGIN`] of it are reordered so a peer that can upload right now
/// (free slot, short queue) is tried before one that would park the track in
/// its queue. Match quality still decides; availability only breaks near-ties.
pub fn order_tries(mut candidates: Vec<TrackCandidate>) -> Vec<TrackCandidate> {
    let Some(top) = candidates.first().map(|candidate| candidate.score) else {
        return candidates;
    };
    candidates.sort_by(|a, b| {
        let bucket = |candidate: &TrackCandidate| u8::from(top - candidate.score > TRY_MARGIN);
        bucket(a)
            .cmp(&bucket(b))
            .then_with(|| availability(a).cmp(&availability(b)))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    candidates
}

/// Score margin inside which availability outranks the score difference.
const TRY_MARGIN: f32 = 0.05;

/// The part of a peer's *file name* that names the track itself.
///
/// Peers name files every which way — `Artist - Album - 07 - Title.flac`,
/// `01. Artist - Title (Remastered).flac`, `Title [FLAC 16bit].flac` — but
/// once bracketed extras are dropped the title is the last ` - `-separated
/// segment. Matching against the whole path instead lets an album that
/// carries the title vouch for a different song of its own.
pub fn title_subject(filename: &str) -> String {
    let name = basename(filename);
    // Drop the extension only when it looks like one, so a title such as
    // "Mr. Big" is not cut down to "Mr".
    let stem: &str = match name.rfind('.') {
        Some(i)
            if i > 0
                && name[i + 1..].chars().count() <= 5
                && name[i + 1..].chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            &name[..i]
        }
        _ => &name,
    };
    let cleaned = strip_brackets(stem);
    let unified = cleaned.replace(['–', '—'], " - ");
    let last = unified.rsplit(" - ").next().unwrap_or("").trim();
    strip_track_number(last)
}

/// Audio-quality rank of a candidate, best first: lossless containers beat
/// lossy ones, and among equals the higher bitrate wins. Used to order the
/// candidates of a track whose format requirement was dropped.
fn quality_rank(candidate: &TrackCandidate) -> (u8, u32) {
    (
        u8::from(is_lossless(candidate.extension.as_deref())),
        candidate.bitrate.unwrap_or(0),
    )
}

/// `(needs to queue, queue length)`, lower is better.
fn availability(candidate: &TrackCandidate) -> (u8, u32) {
    (
        u8::from(candidate.free_upload_slots != Some(true)),
        candidate.queue_length.unwrap_or(u32::MAX),
    )
}

/// The outcome of scoring every result of one search.
#[derive(Debug, Clone)]
pub struct Selection {
    /// Best-first candidates, capped at `keep_candidates`.
    pub candidates: Vec<TrackCandidate>,
    /// The candidate to download, present only when it clears `min_score`.
    pub best: Option<TrackCandidate>,
    /// How many results were examined and how many passed the gates.
    pub considered: usize,
    pub accepted: usize,
}

/// Score and rank every result of a search for one track.
pub fn select_best(
    track: &PlaylistTrack,
    results: &[SearchResult],
    opts: &PlaylistOptions,
) -> Selection {
    let mut candidates: Vec<TrackCandidate> = Vec::new();
    for result in results {
        if let Some(score) = score_candidate(track, result, opts) {
            candidates.push(TrackCandidate {
                result_id: result.result_id,
                username: result.username.clone(),
                filename: peer_filename(result),
                size: result.size,
                extension: result.extension.clone(),
                bitrate: result.bitrate,
                duration: result.duration,
                free_upload_slots: result.free_upload_slots,
                queue_length: result.queue_length,
                score,
            });
        }
    }
    let considered = results.len();
    let accepted = candidates.len();

    // A track whose format requirement was dropped is ordered by audio quality
    // first (lossless, then bitrate) with the match score breaking ties among
    // equals; everything else still ranks on the match score, which keeps the
    // configured-filter behaviour byte-for-byte identical.
    let relaxed = track.any_format;
    candidates.sort_by(|a, b| {
        let order = if relaxed {
            quality_rank(b).cmp(&quality_rank(a)).then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        } else {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        };
        order
            .then_with(|| {
                b.free_upload_slots
                    .unwrap_or(false)
                    .cmp(&a.free_upload_slots.unwrap_or(false))
            })
            .then_with(|| {
                a.queue_length
                    .unwrap_or(u32::MAX)
                    .cmp(&b.queue_length.unwrap_or(u32::MAX))
            })
    });

    // The best candidate that clears `min_score`. In the score-ordered case that
    // is the first entry whenever any entry qualifies; in the quality-ordered
    // case it skips a high-bitrate file whose title match is too weak.
    let best = candidates
        .iter()
        .find(|candidate| f64::from(candidate.score) >= opts.min_score)
        .cloned();
    candidates.truncate(opts.keep_candidates.max(1));

    Selection {
        candidates,
        best,
        considered,
        accepted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TrackState;
    use agpeer_common::{ResultId, SearchId};
    use chrono::Utc;
    use std::collections::HashMap;

    fn result(
        path: &str,
        filename: &str,
        extension: Option<&str>,
        duration: Option<u32>,
    ) -> SearchResult {
        SearchResult {
            result_id: ResultId::new(),
            search_id: SearchId::new(),
            username: "peer".into(),
            path: path.into(),
            filename: filename.into(),
            size: Some(30_000_000),
            extension: extension.map(str::to_string),
            bitrate: None,
            duration,
            attributes: HashMap::new(),
            queue_length: Some(0),
            free_upload_slots: Some(true),
            upload_speed: Some(1_000_000),
            backend_metadata: HashMap::new(),
        }
    }

    fn track(artist: &str, title: &str, duration: Option<u32>) -> PlaylistTrack {
        let mut t = PlaylistTrack::new(0, artist, title);
        t.duration_secs = duration;
        t.state = TrackState::Pending;
        t.updated_at = Utc::now();
        t
    }

    fn flac_options() -> PlaylistOptions {
        PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            ..Default::default()
        }
    }

    #[test]
    fn exact_flac_match_scores_high() {
        let track = track("Minami", "Crying For Rain", Some(248));
        let hit = result(
            "Minami/Anime Hits",
            "Minami - Crying For Rain.flac",
            Some("flac"),
            Some(246),
        );
        let score = score_candidate(&track, &hit, &flac_options()).expect("match");
        assert!(score > 0.9, "expected a strong score, got {score}");
    }

    #[test]
    fn strict_format_rejects_lossy_candidates() {
        let track = track("Minami", "Crying For Rain", None);
        let mp3 = result("Minami", "Minami - Crying For Rain.mp3", Some("mp3"), None);
        assert!(score_candidate(&track, &mp3, &flac_options()).is_none());

        // Non-strict still rejects nothing but ranks the flac higher.
        let lenient = PlaylistOptions {
            format: Some("flac".into()),
            format_strict: false,
            ..Default::default()
        };
        let flac = result(
            "Minami",
            "Minami - Crying For Rain.flac",
            Some("flac"),
            None,
        );
        let mp3_score = score_candidate(&track, &mp3, &lenient).expect("mp3 considered");
        let flac_score = score_candidate(&track, &flac, &lenient).expect("flac considered");
        assert!(flac_score > mp3_score);
    }

    #[test]
    fn duration_outside_tolerance_is_rejected() {
        let track = track("Sara", "Burning Up For You", Some(240));
        let wrong = result(
            "Sara",
            "Sara - Burning Up For You.flac",
            Some("flac"),
            Some(300),
        );
        assert!(score_candidate(&track, &wrong, &flac_options()).is_none());

        let right = result(
            "Sara",
            "Sara - Burning Up For You.flac",
            Some("flac"),
            Some(246),
        );
        assert!(score_candidate(&track, &right, &flac_options()).is_some());

        // Unknown durations are not a reason to reject.
        let unknown = result("Sara", "Sara - Burning Up For You.flac", Some("flac"), None);
        assert!(score_candidate(&track, &unknown, &flac_options()).is_some());
    }

    #[test]
    fn different_song_with_same_artist_is_not_a_match() {
        let track = track("Leslie Parrish", "Killing My Love", None);
        let other = result(
            "Leslie Parrish",
            "Leslie Parrish - Remember Summer Days.flac",
            Some("flac"),
            None,
        );
        assert!(score_candidate(&track, &other, &flac_options()).is_none());
    }

    #[test]
    fn same_title_by_another_artist_is_demoted() {
        let wanted = track("Delta Queens", "Dance Around The World", None);
        let cover = result(
            "Some Cover Band",
            "Some Cover Band - Dance Around The World.flac",
            Some("flac"),
            None,
        );
        let options = flac_options();
        // The title matches exactly, but not one artist token does, so the hit
        // must not clear the acceptance threshold.
        let score = score_candidate(&wanted, &cover, &options).expect("candidate is reported");
        assert!(
            f64::from(score) < options.min_score,
            "wrong-artist hit must not clear min_score, got {score}"
        );
        // With the artist present it is a normal, accepted hit.
        let real = result(
            "Delta Queens",
            "Delta Queens - Dance Around The World.flac",
            Some("flac"),
            None,
        );
        assert!(f64::from(score_candidate(&wanted, &real, &options).unwrap()) > options.min_score);
    }

    /// Build a candidate directly: `order_tries` only looks at score and peer
    /// availability, so no search round-trip is needed.
    fn candidate(username: &str, score: f32, free_slot: bool, queue: u32) -> TrackCandidate {
        TrackCandidate {
            result_id: ResultId::new(),
            username: username.to_string(),
            filename: "Minami - Crying For Rain.flac".to_string(),
            size: Some(1_000),
            extension: Some("flac".into()),
            bitrate: None,
            duration: Some(248),
            free_upload_slots: Some(free_slot),
            queue_length: Some(queue),
            score,
        }
    }

    #[test]
    fn near_ties_prefer_a_peer_that_can_serve_now() {
        // Within the margin: the peer with a free slot and an empty queue goes
        // first even though its match score is slightly lower.
        let queued = candidate("peer-queued", 0.90, false, 40);
        let ready = candidate("peer-ready", 0.88, true, 0);
        let ordered = order_tries(vec![queued, ready]);
        assert_eq!(ordered[0].username, "peer-ready");
        assert_eq!(ordered[1].username, "peer-queued");

        // Outside the margin the better match still leads: availability only
        // breaks near-ties.
        let better = candidate("peer-better", 0.99, false, 50);
        let ready = candidate("peer-ready", 0.88, true, 0);
        let ordered = order_tries(vec![better, ready]);
        assert_eq!(ordered[0].username, "peer-better");

        // A single candidate, and an empty list, must not panic.
        assert_eq!(order_tries(Vec::new()).len(), 0);
        let only = candidate("peer-only", 0.5, false, 900);
        assert_eq!(order_tries(vec![only])[0].username, "peer-only");
    }

    #[test]
    fn diacritics_and_ampersands_match() {
        let azure = track("Gijs Slaghuis", "Côte d'Azur", None);
        let hit = result(
            "Various Artists/Deep House",
            "Gijs Slaghuis - Cote d'Azur.flac",
            Some("flac"),
            None,
        );
        assert!(score_candidate(&azure, &hit, &flac_options()).is_some());

        let ampersand_track = track("Chase & Status", "Blind Faith", None);
        let hit = result(
            "DnB",
            "Chase and Status - Blind Faith.flac",
            Some("flac"),
            None,
        );
        assert!(score_candidate(&ampersand_track, &hit, &flac_options()).is_some());
    }

    #[test]
    fn bitrate_floor_only_affects_lossy() {
        let opts = PlaylistOptions {
            min_bitrate: Some(320),
            ..Default::default()
        };
        let track = track("Someone", "A Song", None);
        let mut low = result("x", "Someone - A Song.mp3", Some("mp3"), None);
        low.bitrate = Some(128);
        assert!(score_candidate(&track, &low, &opts).is_none());

        let mut ok = result("x", "Someone - A Song.mp3", Some("mp3"), None);
        ok.bitrate = Some(320);
        assert!(score_candidate(&track, &ok, &opts).is_some());

        // Lossless has no bitrate field; it must never be filtered out.
        let flac = result("x", "Someone - A Song.flac", Some("flac"), None);
        assert!(score_candidate(&track, &flac, &opts).is_some());
    }

    /// Build a candidate with an explicit container and bitrate.
    fn quality_result(username: &str, filename: &str, bitrate: Option<u32>) -> SearchResult {
        let mut r = result(
            "Music",
            filename,
            Some(filename.rsplit('.').next().unwrap()),
            None,
        );
        r.username = username.to_string();
        r.bitrate = bitrate;
        r
    }

    #[test]
    fn a_relaxed_track_matches_any_container() {
        let mut track = track("Minami", "Crying For Rain", None);
        let mp3 = result("Minami", "Minami - Crying For Rain.mp3", Some("mp3"), None);
        // Still strict: the format filter applies and rejects the mp3.
        assert!(score_candidate(&track, &mp3, &flac_options()).is_none());

        // Relaxed: the same file is a candidate now, while the title and artist
        // gates still hold, so a wrapper track is no excuse to grab any file
        // this peer happens to share.
        track.any_format = true;
        assert!(score_candidate(&track, &mp3, &flac_options()).is_some());
        let different_song = result("Minami", "Minami - Another Song.mp3", Some("mp3"), None);
        assert!(score_candidate(&track, &different_song, &flac_options()).is_none());
    }

    #[test]
    fn a_relaxed_track_takes_the_highest_bitrate_then_lossless() {
        let mut track = track("Minami", "Crying For Rain", None);
        track.any_format = true;
        let opts = PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            // A bitrate floor must not survive the downgrade either.
            min_bitrate: Some(320),
            min_score: 0.0,
            ..Default::default()
        };

        // Lossless first, even when a lossy file claims a higher number.
        let flac = quality_result("peer-flac", "Minami - Crying For Rain.flac", None);
        let mp3_320 = quality_result("peer-mp3", "Minami - Crying For Rain.mp3", Some(320));
        let ogg_192 = quality_result("peer-ogg", "Minami - Crying For Rain.ogg", Some(192));
        let selection = select_best(
            &track,
            &[ogg_192.clone(), mp3_320.clone(), flac.clone()],
            &opts,
        );
        assert_eq!(selection.accepted, 3, "every container is considered");
        let names: Vec<&str> = selection
            .candidates
            .iter()
            .map(|c| c.username.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["peer-flac", "peer-mp3", "peer-ogg"],
            "lossless, then the highest bitrate"
        );
        // The bitrate floor no longer applies, or the ogg would be gone.
        assert_eq!(selection.best.unwrap().username, "peer-flac");

        // Without the lossless file the 320 kbps mp3 wins over the 192 kbps ogg.
        let selection = select_best(&track, &[ogg_192, mp3_320], &opts);
        assert_eq!(selection.best.unwrap().username, "peer-mp3");
        assert!(
            selection.candidates[0].bitrate.unwrap() > selection.candidates[1].bitrate.unwrap()
        );
    }

    #[test]
    fn an_album_folder_name_does_not_outrank_the_real_file() {
        // Real shape from the network: the album folder is named after the
        // track, so every sibling file "contains" the title through its path.
        let track = track("Lepa Brena", "Čačak, Čačak", None);
        let album = "Q:/narodna/Lepa Brena/1980 Lepa Brena - Čačak, Čačak";
        let wanted = result(
            album,
            "01 Lepa Brena & Slatki Greh - Čačak, Čačak.mp3",
            Some("mp3"),
            None,
        );
        let sibling = result(
            album,
            "02 Lepa Brena & Slatki Greh - Otišla Si Sa Salaša.mp3",
            Some("mp3"),
            None,
        );

        let opts = PlaylistOptions {
            format: None,
            min_score: 0.6,
            ..Default::default()
        };
        let wanted_score = score_candidate(&track, &wanted, &opts).expect("the real file matches");
        assert!(
            f64::from(wanted_score) > opts.min_score,
            "the file that IS the track must clear the threshold, got {wanted_score}"
        );
        assert!(
            score_candidate(&track, &sibling, &opts).is_none(),
            "an album-mate is not the track even when the folder carries its title"
        );
        // And the ordering survives selection, so a sibling cannot be picked
        // over the real file.
        let selection = select_best(&track, &[sibling, wanted], &opts);
        assert!(selection
            .best
            .expect("a match")
            .filename
            .contains("Čačak, Čačak"));
    }

    #[test]
    fn a_title_only_in_the_folder_is_not_enough() {
        // An album folder named after the song is not evidence: every file in
        // it "contains" the title through its path. The file itself has to
        // name the track, or an album-mate (intro, sibling song) gets picked.
        let track = track("Minami", "Crying For Rain", None);
        let folder = "Minami/Anime Hits/Crying For Rain";
        let unhelpful = result(folder, "01 track.flac", Some("flac"), None);
        assert!(
            score_candidate(&track, &unhelpful, &flac_options()).is_none(),
            "a folder-only hit must not match"
        );
        let named = result(
            folder,
            "01 Minami - Crying For Rain.flac",
            Some("flac"),
            None,
        );
        assert!(score_candidate(&track, &named, &flac_options()).is_some());
    }

    #[test]
    fn an_album_named_after_the_track_does_not_vouch_for_its_other_songs() {
        let track = track("Outkast", "ATLiens", None);
        let intro = result(
            "OutKast/ATLiens",
            "OutKast - ATLiens - 01 - You May Die (intro).flac",
            Some("flac"),
            None,
        );
        assert!(
            score_candidate(&track, &intro, &flac_options()).is_none(),
            "the album name repeated in the file name is not the track title"
        );
        let real = result(
            "OutKast/ATLiens",
            "OutKast - ATLiens - 13 - ATLiens (FLAC 16bit - 44.1kHz - 900 kbps).flac",
            Some("flac"),
            None,
        );
        assert!(score_candidate(&track, &real, &flac_options()).is_some());
    }

    #[test]
    fn a_sequel_number_the_title_does_not_carry_is_not_the_track() {
        let wanted_track = track("Compton's Most Wanted", "Late Night Hype", None);
        let sequel = result(
            "Compton's Most Wanted/Music to Gang Bang",
            "Compton’s Most Wanted - Music to Gang Bang - 15 - Late Night Hype 3.flac",
            Some("flac"),
            None,
        );
        assert!(
            score_candidate(&wanted_track, &sequel, &flac_options()).is_none(),
            "Late Night Hype 3 is a different song"
        );
        let real = result(
            "Compton's Most Wanted/It's a Compton Thang",
            "Compton’s Most Wanted_It’s a Compton Thang_08_Late Night Hype.flac",
            Some("flac"),
            None,
        );
        assert!(score_candidate(&wanted_track, &real, &flac_options()).is_some());

        // A number the title itself carries stays fine.
        let part2 = track("Someone", "Song Part 2", None);
        let file = result("Someone", "Someone - Song Part 2.flac", Some("flac"), None);
        assert!(score_candidate(&part2, &file, &flac_options()).is_some());
    }

    #[test]
    fn title_subject_takes_the_title_segment_of_a_file_name() {
        assert_eq!(
            title_subject("OutKast - ATLiens - 01 - You May Die (intro).flac"),
            "You May Die"
        );
        assert_eq!(
            title_subject("01. Minami - Crying For Rain (Remastered).flac"),
            "Crying For Rain"
        );
        assert_eq!(title_subject("08 - Title.flac"), "Title");
        assert_eq!(
            title_subject("2-01 - Can't C Me (feat. George Clinton).flac"),
            "Can't C Me"
        );
        assert_eq!(
            title_subject("Notorious B.I.G., The - Ready to Die - 01x13 - Big Poppa (FLAC 16bit - 44.1kHz - 961 kbps).flac"),
            "Big Poppa"
        );
    }

    #[test]
    fn a_relaxed_track_still_honours_min_score() {
        let mut track = track("Minami", "Crying For Rain", None);
        track.any_format = true;
        let opts = PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            min_score: 0.99,
            ..Default::default()
        };
        // A high-bitrate file whose title match is weak must not be handed over
        // just because the container is right.
        let weak = quality_result(
            "peer-weak",
            "Some Cover Band - Crying For Rain.mp3",
            Some(320),
        );
        let selection = select_best(&track, &[weak], &opts);
        assert!(selection.best.is_none());
        assert_eq!(selection.accepted, 1, "still reported for diagnosis");
    }

    #[test]
    fn selection_prefers_free_slots_then_shorter_queue() {
        let opts = PlaylistOptions {
            min_score: 0.0,
            format: Some("flac".into()),
            format_strict: true,
            ..Default::default()
        };
        let track = track("Sara", "Burning Up For You", None);
        let mut queued = result("a", "Sara - Burning Up For You.flac", Some("flac"), None);
        queued.username = "queued".into();
        queued.free_upload_slots = Some(false);
        queued.queue_length = Some(80);
        let mut free = result("a", "Sara - Burning Up For You.flac", Some("flac"), None);
        free.username = "free".into();
        free.free_upload_slots = Some(true);
        free.queue_length = Some(0);

        let selection = select_best(&track, &[queued, free], &opts);
        assert_eq!(selection.accepted, 2);
        assert_eq!(selection.best.unwrap().username, "free");
        assert!(selection.candidates[0].score >= selection.candidates[1].score);
    }

    #[test]
    fn min_score_gate_blocks_weak_candidates_but_keeps_them_visible() {
        let opts = PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            min_score: 0.99,
            ..Default::default()
        };
        let track = track("Minami", "Crying For Rain", None);
        let weak = result(
            "compilation",
            "VA - Various Anime Songs - Crying For Rain Mix.flac",
            Some("flac"),
            None,
        );
        let selection = select_best(&track, &[weak], &opts);
        assert!(selection.best.is_none());
        assert_eq!(
            selection.accepted, 1,
            "a rejected-by-threshold hit is still reported"
        );
        assert!(!selection.candidates.is_empty());
    }

    #[test]
    fn candidates_are_capped_to_keep_candidates() {
        let opts = PlaylistOptions {
            format: Some("flac".into()),
            format_strict: true,
            min_score: 0.0,
            keep_candidates: 2,
            ..Default::default()
        };
        let track = track("Sara", "Burning Up For You", None);
        let results: Vec<SearchResult> = (0..5)
            .map(|_| result("a", "Sara - Burning Up For You.flac", Some("flac"), None))
            .collect();
        let selection = select_best(&track, &results, &opts);
        assert_eq!(selection.considered, 5);
        assert_eq!(selection.candidates.len(), 2);
    }

    #[test]
    fn peer_filename_prefers_backend_metadata() {
        let mut r = result("Minami", "song.flac", Some("flac"), None);
        r.backend_metadata.insert(
            "soulseek".into(),
            serde_json::json!({"filename": "Minami\\Album\\song.flac"}),
        );
        assert_eq!(peer_filename(&r), "Minami\\Album\\song.flac");
        assert_eq!(basename(&peer_filename(&r)), "song.flac");
        assert_eq!(basename("a/b/c.mp3"), "c.mp3");
    }

    #[test]
    fn music_path_hint_uses_album_and_sanitizes() {
        let mut t = track("Minami", "Crying For Rain", None);
        assert_eq!(music_path_hint(&t).as_deref(), Some("Minami"));

        t.album = Some("Anime Hits".into());
        assert_eq!(music_path_hint(&t).as_deref(), Some("Minami/Anime Hits"));

        t.album = Some("../../etc".into());
        assert_eq!(music_path_hint(&t).as_deref(), Some("Minami/etc"));

        t.album = Some("Minami".into());
        assert_eq!(music_path_hint(&t).as_deref(), Some("Minami"));

        let mut anonymous = track("", "Crying For Rain", None);
        assert_eq!(music_path_hint(&anonymous), None);
        anonymous.artist = "  ".into();
        assert_eq!(music_path_hint(&anonymous), None);
    }
}
