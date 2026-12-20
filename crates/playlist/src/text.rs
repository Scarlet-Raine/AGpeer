//! Text normalization shared by the resolver and the track matcher.
//!
//! Soulseek peers name files themselves: the same song shows up as
//! `08 - Crying For Rain.flac`, `Minami/Crying For Rain.flac`, or
//! `Minami - Crying For Rain [FLAC]`. Matching therefore compares *folded
//! token sets*, never raw strings.

use regex::Regex;

/// Stop words dropped from comparison tokens: articles plus the noise words
/// that dominate video-site titles. Deliberately conservative — words that can
/// carry meaning ("mix", "version", "live") are kept.
const STOP_WORDS: &[&str] = &[
    "the",
    "and",
    "of",
    "in",
    "to",
    "on",
    "for",
    "with",
    "my",
    "is",
    "it",
    "feat",
    "ft",
    "featuring",
    "official",
    "video",
    "audio",
    "lyrics",
    "lyric",
    "hd",
    "hq",
    "4k",
    "8k",
    "remaster",
    "remastered",
    "visualizer",
    "prod",
    "mv",
];

/// Lowercase and fold common Latin diacritics to ASCII so `Côte d'Azur` and
/// `Cote d Azur` compare equal.
pub fn fold_ascii(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        let mapped = match lower {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' => 'c',
            'ď' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ę' | 'ě' | 'ē' => 'e',
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' => 'i',
            'ł' => 'l',
            'ñ' | 'ń' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
            'ř' => 'r',
            'š' => 's',
            'ß' => 's',
            'ť' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' => 'y',
            'ž' => 'z',
            'đ' | 'ð' => 'd',
            'æ' => 'a',
            'œ' => 'o',
            _ => lower,
        };
        out.push(mapped);
    }
    out
}

/// Folded, punctuation-free, whitespace-collapsed form of `input`.
///
/// `&` becomes `and` so `Drum & Bass` matches `Drum and Bass`; apostrophes are
/// dropped so `Don't` matches `Dont`.
pub fn normalize(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in fold_ascii(input).chars() {
        if ch == '&' {
            out.push_str(" and ");
        } else if ch.is_alphanumeric() {
            out.push(ch);
        } else if ch == '\'' || ch == '\u{2019}' {
            // dropped: apostrophes join letters rather than separate words
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Comparison tokens: normalized words, minus stop words and single letters.
pub fn tokens(input: &str) -> Vec<String> {
    normalize(input)
        .split_whitespace()
        .filter(|w| w.chars().count() >= 2 && !STOP_WORDS.contains(w))
        .map(str::to_string)
        .collect()
}

/// Remove balanced bracket groups (`【…】`, `[…]`, `(…)`) including nesting.
pub fn strip_brackets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    for ch in input.chars() {
        match ch {
            '【' | '[' | '(' => depth += 1,
            '】' | ']' | ')' => {
                depth = depth.saturating_sub(1);
            }
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Strip a leading track number: `08 - `, `8. `, `[08] `.
pub fn strip_track_number(input: &str) -> String {
    let trimmed = input.trim();
    if let Some(close) = trimmed.strip_prefix('[').and_then(|rest| rest.find(']')) {
        let inner = &trimmed[1..close + 1];
        if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
            return trimmed[close + 2..].trim().to_string();
        }
    }
    let digits_then: Vec<char> = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits_then.is_empty() {
        return trimmed.to_string();
    }
    let rest: String = trimmed.chars().skip(digits_then.len()).collect();
    let rest = rest.trim_start();
    if rest.starts_with('.') || rest.starts_with(')') || rest.starts_with('-') {
        return rest.trim_start_matches(['.', ')', '-', ' ']).to_string();
    }
    trimmed.to_string()
}

/// Clean a source title before it is used as a search term: drop user noise
/// (regex), then bracketed groups, then collapse whitespace.
pub fn scrub_title(title: &str, user_noise: Option<&Regex>) -> String {
    let mut out = match user_noise {
        Some(re) => re.replace_all(title, " ").into_owned(),
        None => title.to_string(),
    };
    out = strip_brackets(&out);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Split `Artist - Title` on the first dash separator. Returns `(None, None)`
/// when the line has no separator worth using.
pub fn split_artist_title(line: &str) -> (Option<String>, Option<String>) {
    let line = strip_track_number(line.trim());
    for sep in [" - ", " – ", " — ", " -- "] {
        if let Some((artist, title)) = line.split_once(sep) {
            let artist = artist.trim();
            let title = title.trim();
            if !artist.is_empty() && !title.is_empty() {
                return (Some(artist.to_string()), Some(title.to_string()));
            }
        }
    }
    (None, None)
}

/// Whether `needles` appear in `haystack` in order.
pub fn is_subsequence(needles: &[String], haystack: &[String]) -> bool {
    let mut iter = haystack.iter();
    for needle in needles {
        if !iter.any(|word| word == needle) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diacritics_fold_to_ascii() {
        assert_eq!(normalize("Côte d'Azur"), "cote dazur");
        assert_eq!(normalize("Miyajima"), "miyajima");
        assert_eq!(normalize("maria♂polo"), "maria polo");
        assert_eq!(fold_ascii("Ångström"), "angstrom");
    }

    #[test]
    fn ampersand_becomes_and() {
        assert_eq!(normalize("Drum & Bass"), "drum and bass");
        assert_eq!(tokens("Drum & Bass"), vec!["drum", "bass"]);
    }

    #[test]
    fn stop_words_and_single_letters_are_dropped() {
        let t = tokens("The A-Team - Official Video [HD]");
        assert!(!t.contains(&"official".to_string()));
        assert!(!t.contains(&"hd".to_string()));
        assert!(t.contains(&"team".to_string()));
    }

    #[test]
    fn bracket_groups_are_removed_including_nesting() {
        assert_eq!(
            scrub_title("【MAD】 Song Name (Official) [1080p]", None),
            "Song Name"
        );
        assert_eq!(scrub_title("Title (feat. Someone)", None), "Title");
    }

    #[test]
    fn user_noise_regex_is_applied_before_brackets() {
        let re = Regex::new(r"(?i:game version)|(?i:lyrics)").unwrap();
        assert_eq!(
            scrub_title("Song Name Game Version Lyrics", Some(&re)),
            "Song Name"
        );
    }

    #[test]
    fn artist_title_split_handles_dash_variants() {
        assert_eq!(
            split_artist_title("Leslie Parrish - Killing My Love"),
            (
                Some("Leslie Parrish".into()),
                Some("Killing My Love".into())
            )
        );
        assert_eq!(
            split_artist_title("Gijs Slaghuis – Côte d'Azur"),
            (Some("Gijs Slaghuis".into()), Some("Côte d'Azur".into()))
        );
        assert_eq!(split_artist_title("Just A Title"), (None, None));
    }

    #[test]
    fn track_numbers_are_stripped() {
        assert_eq!(
            strip_track_number("08 - Killing My Love"),
            "Killing My Love"
        );
        assert_eq!(strip_track_number("8. Killing My Love"), "Killing My Love");
        assert_eq!(
            strip_track_number("[08] Killing My Love"),
            "Killing My Love"
        );
        assert_eq!(
            strip_track_number("3L - Night'n'NIGHT"),
            "3L - Night'n'NIGHT"
        );
    }

    #[test]
    fn subsequence_detection() {
        assert!(is_subsequence(
            &tokens("killing love"),
            &tokens("leslie parrish killing my love")
        ));
        // Out of order is not a subsequence.
        assert!(!is_subsequence(
            &tokens("killing love"),
            &tokens("love killing")
        ));
    }
}
