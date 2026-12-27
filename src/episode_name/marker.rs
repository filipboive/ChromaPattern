//! Explicit episode markers in a video, subtitle or directory name.
//! Read the original spelling. Unicode case folding can move the boundaries.

pub(super) const SEPARATORS: [char; 4] = [' ', '.', '_', '-'];

pub(crate) struct EpisodeMarker<'a> {
    pub prefix: &'a str,
    pub season: Option<u32>,
    pub episode: u32,
    /// Byte offset just past the digits, before any revision or language tags.
    pub end: usize,
}

impl<'a> EpisodeMarker<'a> {
    /// A video can be filed under the first of several episodes.
    pub(super) fn first(stem: &'a str) -> Option<Self> {
        stem.char_indices().find_map(|(start, ch)| {
            if !matches!(ch, 's' | 'S' | 'e' | 'E' | '0'..='9') {
                return None;
            }
            let (prefix, token) = stem.split_at(start);
            if prefix.ends_with(char::is_alphanumeric) {
                return None;
            }
            let (season, rest) = match ch {
                's' | 'S' => {
                    let (season, rest) = digits(&token[1..], 4)?;
                    let rest = strip(rest.trim_start_matches(SEPARATORS), "e")?;
                    (Some(season), rest)
                }
                'e' | 'E' => {
                    let rest = strip(token, "episode")
                        .or_else(|| strip(token, "ep"))
                        .or_else(|| {
                            // A short E needs an adjacent digit and a real
                            // separator. [E1234567] can be a release checksum.
                            ((prefix.is_empty() || prefix.ends_with(SEPARATORS))
                                && token.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
                            .then_some(&token[1..])
                        })?;
                    (None, rest)
                }
                _ => {
                    let (season, rest) = digits(token, 3)?;
                    // Leave image sizes such as 640x480 alone.
                    if season >= 100 {
                        return None;
                    }
                    (Some(season), strip(rest, "x")?)
                }
            };
            let (episode, suffix) = digits(rest.trim_start_matches(SEPARATORS), usize::MAX)?;
            Some(Self {
                prefix,
                season,
                episode,
                end: stem.len() - suffix.len(),
            })
        })
    }

    /// Inferring a subtitle by number requires a single episode. A second
    /// E-number disqualifies the whole marker, even if a later one is single.
    pub(crate) fn single(stem: &'a str) -> Option<Self> {
        let marker = Self::first(stem)?;
        let suffix = stem[marker.end..].trim_start_matches(SEPARATORS);
        if let Some(rest) = strip(suffix, "e")
            && rest
                .trim_start_matches(SEPARATORS)
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
        Some(marker)
    }
}

fn strip<'a>(text: &'a str, literal: &str) -> Option<&'a str> {
    let (start, rest) = text.split_at_checked(literal.len())?;
    start.eq_ignore_ascii_case(literal).then_some(rest)
}

/// `max` limits the token width, e.g. three digits for the season in 2x03.
pub(super) fn digits(text: &str, max: usize) -> Option<(u32, &str)> {
    let len = text
        .bytes()
        .take(max)
        .take_while(u8::is_ascii_digit)
        .count();
    let (number, rest) = text.split_at(len);
    Some((number.parse().ok()?, rest))
}
