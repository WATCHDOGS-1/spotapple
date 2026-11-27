use std::collections::HashSet;

const NOISE_TAGS: &[&str] = &[
    "remaster",
    "remastered",
    "deluxe",
    "explicit",
    "clean",
    "album version",
    "single version",
    "mono",
    "stereo",
    "bonus track",
    "edition",
    "anniversary",
    "motion picture",
    "original soundtrack",
    "soundtrack",
    "official audio",
    "official video",
    "lyric video",
    "spotify singles",
    "colors show",
    "from the",
    "feat",
    "ft",
];

const VARIANT_MARKERS: &[&str] = &[
    "remix",
    "live",
    "acoustic",
    "instrumental",
    "karaoke",
    "sped up",
    "slowed",
    "reverb",
    "unplugged",
    "cover",
    "tribute",
    "demo",
    "a cappella",
    "acapella",
    "mashup",
    "8d",
    "nightcore",
    "take 1",
    "take 2",
    "alternate",
];

fn fold_latin_char(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä'
        | 'Å' | 'Ā' | 'Ă' | 'Ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => 'c',
        'ď' | 'đ' | 'ð' | 'Ď' | 'Đ' | 'Ð' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē'
        | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => 'g',
        'ĥ' | 'ħ' | 'Ĥ' | 'Ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ'
        | 'Ī' | 'Ĭ' | 'Į' | 'İ' => 'i',
        'ĵ' | 'Ĵ' => 'j',
        'ķ' | 'ĸ' | 'Ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' | 'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö'
        | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ß' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => 's',
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù' | 'Ú' | 'Û' | 'Ü'
        | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => 'u',
        'ŵ' | 'Ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => 'y',
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => 'z',
        other => other,
    }
}

pub fn basic_clean(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;

    for ch in input.chars() {
        let folded_unicode = fold_latin_char(ch);
        let folded = match folded_unicode {
            '\u{fffc}' => ' ',
            '’' | '‘' | '\'' => '\'',
            '“' | '”' => '"',
            '–' | '—' => '-',
            '&' => {
                if !prev_space {
                    out.push(' ');
                }
                out.push_str("and");
                prev_space = false;
                continue;
            }
            '$' => 's',
            c if c.is_alphanumeric() => c.to_ascii_lowercase(),
            _ => ' ',
        };

        if folded == ' ' || folded == '\'' || folded == '"' || folded == '-' {
            if (folded == ' ' || folded == '-') && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(folded);
            prev_space = false;
        }
    }

    out.trim().to_string()
}

pub fn normalize_title(raw: &str) -> String {
    let stripped = strip_benign_brackets_and_suffix(raw);
    basic_clean(&stripped)
}

fn is_noise_segment(lower: &str) -> bool {
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return true;
    }
    if VARIANT_MARKERS.iter().any(|m| trimmed.contains(m)) {
        return false;
    }
    NOISE_TAGS.iter().any(|n| trimmed.contains(n))
        || trimmed.starts_with("with ")
        || trimmed.starts_with("from ")
        || trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_whitespace())
}

fn strip_benign_brackets_and_suffix(raw: &str) -> String {
    let cleaned_chars: String = raw.chars().filter(|&c| c != '\u{fffc}').collect();
    let mut result = String::with_capacity(cleaned_chars.len());
    let chars: Vec<char> = cleaned_chars.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '(' || chars[i] == '[' {
            let close = if chars[i] == '(' { ')' } else { ']' };
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == close) {
                let inner: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                let lower = inner.to_ascii_lowercase();
                if is_noise_segment(&lower) {
                    i = i + 1 + end_rel + 1;
                    continue;
                }
            }
        }
        result.push(chars[i]);
        i += 1;
    }

    for sep in [" - ", " – ", " — "] {
        if let Some((head, tail)) = result.rsplit_once(sep) {
            let lower = tail.to_ascii_lowercase();
            if is_noise_segment(&lower) {
                result = head.trim().to_string();
                break;
            }
        }
    }

    for kw in [" feat. ", " ft. ", " featuring "] {
        if let Some(idx) = result.to_ascii_lowercase().find(kw) {
            result = result[..idx].trim().to_string();
        }
    }

    result
}

pub fn split_artists(raw: &str) -> Vec<String> {
    let normalized = raw
        .replace(" feat. ", ",")
        .replace(" Feat. ", ",")
        .replace(" ft. ", ",")
        .replace(" Ft. ", ",")
        .replace(" featuring ", ",")
        .replace(" & ", ",")
        .replace(" x ", ",")
        .replace(" X ", ",")
        .replace(" / ", ",")
        .replace(";", ",");

    normalized
        .split(',')
        .map(basic_clean)
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn token_jaccard(a: &str, b: &str) -> f64 {
    let ta: HashSet<&str> = a.split_whitespace().collect();
    let tb: HashSet<&str> = b.split_whitespace().collect();
    if ta.is_empty() && tb.is_empty() {
        return 1.0;
    }
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    let union = ta.union(&tb).count() as f64;
    inter / union
}

pub fn score_candidate(
    sp_title_raw: &str,
    sp_artist_raw: &str,
    sp_album_raw: Option<&str>,
    sp_duration_ms: u64,
    cand_title_raw: &str,
    cand_artist_raw: &str,
    cand_album_raw: Option<&str>,
    cand_duration_ms: u64,
) -> f64 {
    let sp_title = normalize_title(sp_title_raw);
    let cand_title = normalize_title(cand_title_raw);
    if sp_title.is_empty() || cand_title.is_empty() {
        return 0.0;
    }

    let title_score = if sp_title == cand_title {
        1.0
    } else if cand_title.starts_with(&sp_title) || sp_title.starts_with(&cand_title) {
        (0.88 * token_jaccard(&sp_title, &cand_title) + 0.12).max(0.76)
    } else {
        token_jaccard(&sp_title, &cand_title)
    };

    let sp_lower = sp_title_raw.to_ascii_lowercase();
    let cand_lower = cand_title_raw.to_ascii_lowercase();
    let mut variant_adj = 0.0;
    for marker in VARIANT_MARKERS {
        let in_sp = sp_lower.contains(marker);
        let in_cand = cand_lower.contains(marker);
        if in_sp != in_cand {
            variant_adj -= 0.35;
        } else if in_sp && in_cand {
            variant_adj += 0.05;
        }
    }

    let sp_artists = split_artists(sp_artist_raw);
    let cand_artists = split_artists(cand_artist_raw);
    let artist_score = if sp_artists.is_empty() || cand_artists.is_empty() {
        0.5
    } else {
        let mut best_primary = 0.0_f64;
        for sa in &sp_artists {
            for ca in &cand_artists {
                if sa == ca {
                    best_primary = 1.0;
                    break;
                }
                if !sa.is_empty() && !ca.is_empty() && (sa.contains(ca) || ca.contains(sa)) {
                    let overlap = token_jaccard(sa, ca).max(0.82);
                    if overlap > best_primary {
                        best_primary = overlap;
                    }
                    continue;
                }
                let j = token_jaccard(sa, ca);
                if j > best_primary {
                    best_primary = j;
                }
            }
            if best_primary >= 1.0 {
                break;
            }
        }
        best_primary
    };

    let duration_score = if sp_duration_ms > 0 && cand_duration_ms > 0 {
        let diff_ms = sp_duration_ms.abs_diff(cand_duration_ms);
        if diff_ms <= 2_500 {
            1.0
        } else if diff_ms <= 6_000 {
            0.8
        } else if diff_ms <= 15_000 {
            0.4
        } else {
            0.0
        }
    } else {
        0.65
    };

    let album_bonus = match (sp_album_raw, cand_album_raw) {
        (Some(sa), Some(ca)) if !sa.is_empty() && !ca.is_empty() => {
            let nsa = normalize_title(sa);
            let nca = normalize_title(ca);
            if !nsa.is_empty() && (nsa == nca || nsa.contains(&nca) || nca.contains(&nsa)) {
                0.05
            } else {
                0.0
            }
        }
        _ => 0.0,
    };

    let raw = 0.48 * title_score
        + 0.37 * artist_score
        + 0.15 * duration_score
        + variant_adj
        + album_bonus;
    raw.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_remaster_feat_from_and_diacritics() {
        assert_eq!(
            normalize_title("Get Lucky (feat. Pharrell Williams) - 2013 Remaster"),
            "get lucky"
        );
        assert_eq!(
            normalize_title("Bohemian Rhapsody - Remastered 2011"),
            "bohemian rhapsody"
        );
        assert_eq!(
            normalize_title("Aayi Nai (From \"Stree 2\")"),
            "aayi nai"
        );
        assert_eq!(normalize_title("ROSÉ & Café"), "rose and cafe");
    }

    #[test]
    fn penalizes_remix_or_karaoke_mismatch() {
        let studio = score_candidate(
            "Blinding Lights",
            "The Weeknd",
            Some("After Hours"),
            200_000,
            "Blinding Lights",
            "The Weeknd",
            Some("After Hours"),
            200_500,
        );
        let remix = score_candidate(
            "Blinding Lights",
            "The Weeknd",
            Some("After Hours"),
            200_000,
            "Blinding Lights (Remix)",
            "The Weeknd",
            Some("After Hours"),
            200_500,
        );
        assert!(studio > 0.95);
        assert!(remix < 0.70);
    }
}
