//! LRCLIB HTTP client and lyric record decoder for JAMeWi.
//!
//! Fetches track lyrics from `https://lrclib.net` on a background thread via `curl`
//! and decodes them in preference order:
//! 1. Lyricsfile 1.0 YAML (`lyricsfile`) with word/subword-level timings when present,
//! 2. Standard or Enhanced LRC (`syncedLyrics`),
//! 3. Plain unsynchronized lyrics (`plainLyrics` / `lyricsfile.plain`),
//! 4. `Lyrics::Unavailable` for instrumental, empty, cancelled, or unmatched tracks.

use std::collections::BTreeSet;
use std::fmt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde::de::{Deserializer, Visitor};

use crate::captions::{Cue, MediaInfo, TimedSpan, run_output};

const LRCLIB_BASE_URL: &str = "https://lrclib.net";
const USER_AGENT: &str = concat!(
    "JAMeWi v",
    env!("CARGO_PKG_VERSION"),
    " (https://rekosk.dev)"
);

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LYRICSFILE_BYTES: usize = 1024 * 1024;
const MAX_LRC_BYTES: usize = 512 * 1024;
const MAX_PLAIN_BYTES: usize = 256 * 1024;
const MAX_SEARCH_RESULTS: usize = 32;
const MAX_CUES: usize = 4_096;
const MAX_CUE_TEXT_BYTES: usize = 8_192;
const MAX_WORDS_PER_LINE: usize = 512;
const MAX_TIMESTAMP_MS: u64 = 24 * 3600 * 1_000;
const MAX_TIMESTAMP_US: u64 = MAX_TIMESTAMP_MS * 1_000;
const MAX_TRACK_DURATION_SECS: u64 = 10 * 3600;
const MAX_LRC_OFFSET_MS: i64 = 60_000;

const DEFAULT_FINAL_CUE_DURATION_US: u64 = 6_000_000;
const DEFAULT_FINAL_WORD_PAD_US: u64 = 1_500_000;
const MIN_CUE_DURATION_US: u64 = 250_000;

const GET_DURATION_TOLERANCE_SECS: f64 = 4.0;
const SEARCH_DURATION_TOLERANCE_SECS: f64 = 3.0;
const ARTISTLESS_DURATION_TOLERANCE_SECS: f64 = 2.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Lyrics {
    Timed(Vec<Cue>),
    Plain(String),
    Unavailable,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LookupResult {
    pub lyrics: Lyrics,
    /// Verified single-track catalog duration in microseconds from the matched LRCLIB record.
    pub duration_us: Option<u64>,
}

#[cfg(test)]
pub fn lookup(info: &MediaInfo, cancelled: &AtomicBool) -> Lyrics {
    lookup_detailed(info, cancelled).lyrics
}

/// Look up lyrics and matched catalog track duration for `info` from LRCLIB.
pub fn lookup_detailed(info: &MediaInfo, cancelled: &AtomicBool) -> LookupResult {
    if cancelled.load(Ordering::Relaxed) {
        return LookupResult {
            lyrics: Lyrics::Unavailable,
            duration_us: None,
        };
    }

    let Some(query) = QueryTrack::from_media_info(info) else {
        return LookupResult {
            lyrics: Lyrics::Unavailable,
            duration_us: None,
        };
    };
    let track_duration_us = info
        .length_us
        .filter(|&us| us > 0 && us <= MAX_TRACK_DURATION_SECS * 1_000_000);

    let mut plain_fallback: Option<(String, Option<u64>)> = None;

    // 1. Exact signature match via GET /api/get when artist is explicitly provided.
    if query.has_explicit_artist {
        let get_url = build_get_url(
            &query.api_title,
            &query.api_artist,
            (!query.api_album.is_empty()).then_some(query.api_album.as_str()),
            query.duration_secs,
        );
        if let Some(body) = http_get_json(&get_url, cancelled) {
            if let Ok(record) = serde_json::from_slice::<LrclibRecord>(&body) {
                if record.is_valid_record() && validate_get_record(&record, &query) {
                    let (decoded, rec_dur) = decode_record_and_duration(&record, track_duration_us);
                    if record.is_instrumental() {
                        return LookupResult {
                            lyrics: Lyrics::Unavailable,
                            duration_us: rec_dur,
                        };
                    }
                    match decoded {
                        Lyrics::Timed(cues) => {
                            return LookupResult {
                                lyrics: Lyrics::Timed(cues),
                                duration_us: rec_dur,
                            };
                        }
                        Lyrics::Plain(text) => {
                            plain_fallback = Some((text, rec_dur));
                        }
                        Lyrics::Unavailable => {}
                    }
                }
            }
        }
    }

    if cancelled.load(Ordering::Relaxed) {
        return LookupResult {
            lyrics: Lyrics::Unavailable,
            duration_us: None,
        };
    }

    let into_plain_or_unavail = |fb: Option<(String, Option<u64>)>| match fb {
        Some((text, duration_us)) => LookupResult {
            lyrics: Lyrics::Plain(text),
            duration_us,
        },
        None => LookupResult {
            lyrics: Lyrics::Unavailable,
            duration_us: None,
        },
    };

    // 2. Conservative /api/search fallback for incomplete metadata, album mismatches,
    //    or finding a timed copy when /api/get only had plain lyrics.
    if !query.can_search() {
        return into_plain_or_unavail(plain_fallback);
    }

    let search_url = build_search_url(
        &query.search_title,
        (!query.search_artist.is_empty()).then_some(query.search_artist.as_str()),
        (query.search_artist.is_empty() && !query.api_album.is_empty())
            .then_some(query.api_album.as_str()),
    );
    let Some(body) = http_get_json(&search_url, cancelled) else {
        return into_plain_or_unavail(plain_fallback);
    };
    let Ok(records) = serde_json::from_slice::<Vec<LrclibRecord>>(&body) else {
        return into_plain_or_unavail(plain_fallback);
    };

    let mut outcome = select_best_search_match(&records, &query, track_duration_us);
    if matches!(outcome, SearchOutcome::None)
        && plain_fallback.is_none()
        && info.local_path().is_none()
    {
        // 3. Streamed MSE stitched-buffer fallback (e.g. Apple Music Web reporting 8:05 or
        //    13:41 across concatenated tracks while the individual song is 4:10).
        outcome = select_stitched_search_fallback(&records, &query);
    }

    match outcome {
        SearchOutcome::Matched(Lyrics::Timed(cues), duration_us) => LookupResult {
            lyrics: Lyrics::Timed(cues),
            duration_us,
        },
        SearchOutcome::Instrumental(duration_us) => LookupResult {
            lyrics: Lyrics::Unavailable,
            duration_us,
        },
        SearchOutcome::Matched(Lyrics::Plain(text), duration_us) => match plain_fallback {
            Some((fb_text, fb_dur)) => LookupResult {
                lyrics: Lyrics::Plain(fb_text),
                duration_us: fb_dur.or(duration_us),
            },
            None => LookupResult {
                lyrics: Lyrics::Plain(text),
                duration_us,
            },
        },
        SearchOutcome::Matched(Lyrics::Unavailable, _) | SearchOutcome::None => {
            into_plain_or_unavail(plain_fallback)
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP transport & URL building
// ---------------------------------------------------------------------------

fn http_get_json(url: &str, cancelled: &AtomicBool) -> Option<Vec<u8>> {
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let mut cmd = Command::new("curl");
    cmd.args([
        "-q",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "5",
        "--max-time",
        "8",
        "--max-filesize",
        "2097152",
        "-A",
        USER_AGENT,
        "-H",
        "Accept: application/json",
        "--",
        url,
    ]);
    run_output(&mut cmd, cancelled, HTTP_TIMEOUT, MAX_RESPONSE_BYTES)
}

fn build_get_url(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    duration_secs: Option<u64>,
) -> String {
    let mut url = format!(
        "{LRCLIB_BASE_URL}/api/get?track_name={}&artist_name={}",
        percent_encode(track_name),
        percent_encode(artist_name),
    );
    if let Some(album) = album_name.filter(|s| !s.is_empty()) {
        url.push_str("&album_name=");
        url.push_str(&percent_encode(album));
    }
    if let Some(secs) = duration_secs {
        url.push_str("&duration=");
        url.push_str(&secs.to_string());
    }
    url
}

fn build_search_url(
    track_name: &str,
    artist_name: Option<&str>,
    album_name: Option<&str>,
) -> String {
    let mut url = format!(
        "{LRCLIB_BASE_URL}/api/search?track_name={}",
        percent_encode(track_name),
    );
    if let Some(artist) = artist_name.filter(|s| !s.is_empty()) {
        url.push_str("&artist_name=");
        url.push_str(&percent_encode(artist));
    }
    if let Some(album) = album_name.filter(|s| !s.is_empty()) {
        url.push_str("&album_name=");
        url.push_str(&percent_encode(album));
    }
    url
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// LRCLIB JSON & Lyricsfile 1.0 YAML schemas
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibRecord {
    #[serde(default)]
    status_code: Option<u16>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: Option<bool>,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default, alias = "lyricsFile")]
    lyricsfile: Option<String>,
}

impl LrclibRecord {
    fn is_valid_record(&self) -> bool {
        if let Some(code) = self.status_code {
            if code != 200 {
                return false;
            }
        }
        self.title().is_some()
            || self.lyricsfile.is_some()
            || self.synced_lyrics.is_some()
            || self.plain_lyrics.is_some()
            || self.instrumental == Some(true)
    }

    fn title(&self) -> Option<&str> {
        self.track_name
            .as_deref()
            .or(self.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn artist(&self) -> Option<&str> {
        self.artist_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn album(&self) -> Option<&str> {
        self.album_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn valid_duration_secs(&self) -> Option<f64> {
        self.duration
            .filter(|d| d.is_finite() && *d > 0.0 && *d <= MAX_TRACK_DURATION_SECS as f64)
    }

    fn is_instrumental(&self) -> bool {
        self.instrumental == Some(true)
    }
}

/// Lyricsfile 1.0 YAML document (`https://github.com/tranxuanthang/lyricsfile`).
///
/// Note: `metadata.offset_ms` is intentionally not applied because the Lyricsfile 1.0
/// draft specification states that its sign/meaning is not settled yet.
#[derive(Debug, Deserialize)]
struct LyricsfileDoc {
    #[serde(default)]
    metadata: Option<LyricsfileMetadata>,
    #[serde(default)]
    lines: Option<Vec<LyricsfileLine>>,
    #[serde(default, deserialize_with = "deserialize_opt_yaml_text")]
    plain: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LyricsfileMetadata {
    #[serde(default, deserialize_with = "deserialize_opt_ms")]
    duration_ms: Option<u64>,
    #[serde(default)]
    instrumental: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct LyricsfileLine {
    #[serde(default, deserialize_with = "deserialize_opt_yaml_text")]
    text: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_ms")]
    start_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_ms")]
    end_ms: Option<u64>,
    #[serde(default)]
    words: Option<Vec<LyricsfileWord>>,
}

#[derive(Debug, Deserialize)]
struct LyricsfileWord {
    #[serde(default, deserialize_with = "deserialize_opt_yaml_text")]
    text: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_ms")]
    start_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_ms")]
    end_ms: Option<u64>,
}

/// Accepts YAML strings, unquoted numbers, booleans, or null as optional text so
/// unquoted lyrics like `1999` or `true` do not fail YAML deserialization.
fn deserialize_opt_yaml_text<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptTextVisitor;

    impl<'de> Visitor<'de> for OptTextVisitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string, scalar, or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(if v { "true" } else { "false" }.to_owned()))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
            if v.is_finite() {
                Ok(Some(v.to_string()))
            } else {
                Ok(None)
            }
        }
    }

    deserializer.deserialize_option(OptTextVisitor)
}

/// Accepts non-negative integer, float, or numeric-string millisecond timestamps
/// bounded to `[0, MAX_TIMESTAMP_MS]`. Negative or out-of-range values yield `None`.
fn deserialize_opt_ms<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptMsVisitor;

    fn clamp_ms(v: f64) -> Option<u64> {
        if !v.is_finite() || v < 0.0 || v > MAX_TIMESTAMP_MS as f64 {
            return None;
        }
        let rounded = v.round();
        if rounded < 0.0 || rounded > MAX_TIMESTAMP_MS as f64 {
            return None;
        }
        Some(rounded as u64)
    }

    impl<'de> Visitor<'de> for OptMsVisitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a non-negative millisecond timestamp or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok((v <= MAX_TIMESTAMP_MS).then_some(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            if v < 0 {
                Ok(None)
            } else {
                let u = v as u64;
                Ok((u <= MAX_TIMESTAMP_MS).then_some(u))
            }
        }

        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
            Ok(clamp_ms(v))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            let trimmed = v.trim();
            if let Ok(u) = trimmed.parse::<u64>() {
                return Ok((u <= MAX_TIMESTAMP_MS).then_some(u));
            }
            if let Ok(f) = trimmed.parse::<f64>() {
                return Ok(clamp_ms(f));
            }
            Ok(None)
        }
    }

    deserializer.deserialize_option(OptMsVisitor)
}

fn parse_lyricsfile_yaml(raw: &str) -> Option<LyricsfileDoc> {
    if raw.is_empty() || raw.len() > MAX_LYRICSFILE_BYTES {
        return None;
    }
    let cleaned = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    serde_yaml::from_str::<LyricsfileDoc>(cleaned).ok()
}

// ---------------------------------------------------------------------------
// Record decoding (Lyricsfile YAML -> LRC/Enhanced LRC -> Plain -> Unavailable)
// ---------------------------------------------------------------------------

fn decode_record_and_duration(
    record: &LrclibRecord,
    track_duration_us: Option<u64>,
) -> (Lyrics, Option<u64>) {
    let mut rec_dur = record
        .valid_duration_secs()
        .map(|s| (s * 1_000_000.0).round() as u64);
    let parsed_yaml = if rec_dur.is_none() || !record.is_instrumental() {
        record
            .lyricsfile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(parse_lyricsfile_yaml)
    } else {
        None
    };
    if rec_dur.is_none() {
        rec_dur = parsed_yaml
            .as_ref()
            .and_then(|doc| doc.metadata.as_ref())
            .and_then(|m| m.duration_ms)
            .filter(|&ms| ms > 0 && ms <= MAX_TRACK_DURATION_SECS * 1_000)
            .map(|ms| ms.saturating_mul(1_000));
    }
    let decoded = decode_record_with_doc(record, track_duration_us, parsed_yaml);
    (decoded, rec_dur)
}

#[cfg_attr(not(test), allow(dead_code))]
fn decode_record(record: &LrclibRecord, track_duration_us: Option<u64>) -> Lyrics {
    let parsed_yaml = record
        .lyricsfile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(parse_lyricsfile_yaml);
    decode_record_with_doc(record, track_duration_us, parsed_yaml)
}

fn decode_record_with_doc(
    record: &LrclibRecord,
    track_duration_us: Option<u64>,
    parsed_yaml: Option<LyricsfileDoc>,
) -> Lyrics {
    if record.is_instrumental() {
        return Lyrics::Unavailable;
    }

    let record_duration_us = track_duration_us.or_else(|| {
        record
            .valid_duration_secs()
            .map(|s| (s * 1_000_000.0).round() as u64)
    });

    let mut lyricsfile_cues: Option<Vec<Cue>> = None;
    let mut lyricsfile_corrupt = false;
    let mut lyricsfile_plain: Option<String> = None;

    if let Some(doc) = parsed_yaml {
        if doc.metadata.as_ref().and_then(|m| m.instrumental) == Some(true) {
            return Lyrics::Unavailable;
        }
        let effective_dur = record_duration_us.or_else(|| {
            doc.metadata
                .as_ref()
                .and_then(|m| m.duration_ms)
                .filter(|&ms| ms > 0)
                .map(|ms| ms.saturating_mul(1_000))
        });
        if let Some(lines) = doc.lines {
            let cues = decode_lyricsfile_lines(&lines, effective_dur);
            if !cues.is_empty() {
                let corrupt = lyricsfile_cues_look_corrupt(&cues);
                if cues_have_word_spans(&cues) && !corrupt {
                    return Lyrics::Timed(cues);
                }
                lyricsfile_corrupt = corrupt;
                lyricsfile_cues = Some(cues);
            }
        }
        if let Some(plain) = doc.plain.as_deref().and_then(normalize_plain_lyrics) {
            lyricsfile_plain = Some(plain);
        }
    }

    // Check syncedLyrics (either as primary fallback, when lyricsfile appears corrupt,
    // or if lyricsfile had line-only cues while syncedLyrics happens to carry clean
    // Enhanced LRC word timings).
    if let Some(lrc) = record.synced_lyrics.as_deref() {
        let cues = parse_lrc(lrc, record_duration_us);
        let prefer_lrc = lyricsfile_cues.is_none()
            || lyricsfile_corrupt
            || (cues_have_word_spans(&cues) && !lyricsfile_cues_look_corrupt(&cues));
        if !cues.is_empty() && prefer_lrc {
            return Lyrics::Timed(cues);
        }
    }

    if let Some(cues) = lyricsfile_cues {
        return Lyrics::Timed(cues);
    }

    if let Some(plain) = record
        .plain_lyrics
        .as_deref()
        .and_then(normalize_plain_lyrics)
        .or(lyricsfile_plain)
    {
        return Lyrics::Plain(plain);
    }

    Lyrics::Unavailable
}

fn cues_have_word_spans(cues: &[Cue]) -> bool {
    cues.iter().any(|c| !c.spans.is_empty())
}

fn lyricsfile_cues_look_corrupt(cues: &[Cue]) -> bool {
    cues.iter().any(|cue| {
        let word_count = cue.text.split_whitespace().count();
        if word_count < 5 {
            return false;
        }
        if cue.spans.len() >= 5 {
            if let (Some(first), Some(last)) = (cue.spans.first(), cue.spans.last()) {
                let intervals = (cue.spans.len() - 1) as u64;
                if last.start_us.saturating_sub(first.start_us) <= intervals.saturating_mul(35_000)
                {
                    return true;
                }
            }
        }
        cue.end_us.saturating_sub(cue.start_us) <= (word_count as u64).saturating_mul(35_000)
    })
}

fn normalize_plain_lyrics(raw: &str) -> Option<String> {
    if raw.len() > MAX_PLAIN_BYTES {
        return None;
    }
    let normalized = raw
        .strip_prefix('\u{FEFF}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Shared timed-line & word-span pipeline
// ---------------------------------------------------------------------------

struct RawSpan {
    start_us: u64,
    explicit_end_us: Option<u64>,
    bytes: std::ops::Range<usize>,
}

struct RawLine {
    start_us: u64,
    explicit_end_us: Option<u64>,
    text: String,
    spans: Vec<RawSpan>,
}

fn decode_lyricsfile_lines(lines: &[LyricsfileLine], track_duration_us: Option<u64>) -> Vec<Cue> {
    let mut raw_lines: Vec<RawLine> = Vec::new();
    let mut gap_markers: Vec<u64> = Vec::new();

    for line in lines.iter().take(MAX_CUES) {
        let start_ms = match line.start_ms {
            Some(ms) => ms,
            None => match line
                .words
                .as_ref()
                .and_then(|ws| ws.iter().find_map(|w| w.start_ms))
            {
                Some(ms) => ms,
                None => continue,
            },
        };
        let start_us = start_ms.saturating_mul(1_000).min(MAX_TIMESTAMP_US);
        let mut explicit_end_us = line
            .end_ms
            .map(|ms| ms.saturating_mul(1_000).min(MAX_TIMESTAMP_US))
            .filter(|&end| end > start_us);

        let line_text_raw = line.text.as_deref().unwrap_or("");
        let words_slice = line.words.as_deref().unwrap_or(&[]);

        if words_slice.is_empty() {
            let trimmed = line_text_raw.trim();
            if trimmed.is_empty() {
                gap_markers.push(start_us);
            } else {
                raw_lines.push(RawLine {
                    start_us,
                    explicit_end_us,
                    text: trimmed.to_owned(),
                    spans: Vec::new(),
                });
            }
            continue;
        }

        let built = build_spans_from_lyricsfile_words(line_text_raw, words_slice, start_us);
        let Some((trimmed_text, spans, inferred_end_us)) = built else {
            let trimmed = line_text_raw.trim();
            if trimmed.is_empty() {
                gap_markers.push(start_us);
            } else {
                raw_lines.push(RawLine {
                    start_us,
                    explicit_end_us,
                    text: trimmed.to_owned(),
                    spans: Vec::new(),
                });
            }
            continue;
        };

        if explicit_end_us.is_none() {
            explicit_end_us = inferred_end_us.filter(|&e| e > start_us);
        }

        raw_lines.push(RawLine {
            start_us,
            explicit_end_us,
            text: trimmed_text,
            spans,
        });
    }

    finalize_timed_lines(raw_lines, gap_markers, track_duration_us)
}

fn build_spans_from_lyricsfile_words(
    line_text_raw: &str,
    words: &[LyricsfileWord],
    line_start_us: u64,
) -> Option<(String, Vec<RawSpan>, Option<u64>)> {
    struct WordPiece<'a> {
        text: &'a str,
        start_us: u64,
        explicit_end_us: Option<u64>,
    }

    let mut pieces: Vec<WordPiece<'_>> = Vec::with_capacity(words.len().min(MAX_WORDS_PER_LINE));
    let mut trailing_end_us: Option<u64> = None;

    for w in words.iter().take(MAX_WORDS_PER_LINE) {
        let Some(start_ms) = w.start_ms else {
            continue;
        };
        let w_start = start_ms.saturating_mul(1_000).min(MAX_TIMESTAMP_US);
        let w_end = w
            .end_ms
            .map(|ms| ms.saturating_mul(1_000).min(MAX_TIMESTAMP_US))
            .filter(|&end| end >= w_start);
        let w_text = w.text.as_deref().unwrap_or("");

        if w_text.is_empty() {
            // An empty timed marker after words acts as an explicit end boundary.
            if let Some(prev) = pieces.last_mut() {
                if prev.explicit_end_us.is_none() && w_start >= prev.start_us {
                    prev.explicit_end_us = Some(w_start);
                }
            }
            if w_start > line_start_us {
                trailing_end_us = Some(trailing_end_us.map_or(w_start, |prev| prev.max(w_start)));
            }
            continue;
        }

        pieces.push(WordPiece {
            text: w_text,
            start_us: w_start,
            explicit_end_us: w_end,
        });
    }

    if pieces.is_empty() {
        return None;
    }

    let mut joined = String::new();
    for p in &pieces {
        joined.push_str(p.text);
    }

    // Choose base text and map word pieces to exact UTF-8 byte ranges.
    let (base_text, raw_ranges): (&str, Vec<std::ops::Range<usize>>) =
        if line_text_raw.trim().is_empty() || joined.trim() == line_text_raw.trim() {
            let mut cursor = 0usize;
            let mut ranges = Vec::with_capacity(pieces.len());
            for p in &pieces {
                let end = cursor + p.text.len();
                ranges.push(cursor..end);
                cursor = end;
            }
            (&joined, ranges)
        } else if let Some(ranges) = match_words_sequentially(line_text_raw, &pieces, |p| p.text) {
            (line_text_raw, ranges)
        } else {
            // Word pieces diverge from line_text; keep line-only cue safely.
            return None;
        };

    let (trimmed, trim_start) = trim_with_offset(base_text);
    if trimmed.is_empty() {
        return None;
    }
    let trim_len = trimmed.len();

    let mut spans = Vec::with_capacity(pieces.len());
    for (piece, range) in pieces.iter().zip(raw_ranges) {
        let s = range.start.saturating_sub(trim_start).min(trim_len);
        let e = range.end.saturating_sub(trim_start).min(trim_len);
        if s < e && trimmed.is_char_boundary(s) && trimmed.is_char_boundary(e) {
            spans.push(RawSpan {
                start_us: piece.start_us,
                explicit_end_us: piece.explicit_end_us,
                bytes: s..e,
            });
        }
    }

    let last_explicit_end = spans
        .last()
        .and_then(|s| s.explicit_end_us)
        .or(trailing_end_us);

    Some((trimmed.to_owned(), spans, last_explicit_end))
}

fn match_words_sequentially<'a, T, F>(
    haystack: &str,
    items: &'a [T],
    text_of: F,
) -> Option<Vec<std::ops::Range<usize>>>
where
    F: Fn(&'a T) -> &'a str,
{
    let mut cursor = 0usize;
    let mut ranges = Vec::with_capacity(items.len());
    for item in items {
        let needle = text_of(item);
        let rel = haystack[cursor..].find(needle)?;
        let start = cursor + rel;
        let end = start + needle.len();
        ranges.push(start..end);
        cursor = end;
    }
    Some(ranges)
}

fn trim_with_offset(s: &str) -> (&str, usize) {
    let trimmed_start = s.trim_start();
    let offset = s.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    (trimmed, offset)
}

fn finalize_timed_lines(
    mut raw_lines: Vec<RawLine>,
    mut gap_markers: Vec<u64>,
    track_duration_us: Option<u64>,
) -> Vec<Cue> {
    if raw_lines.is_empty() {
        return Vec::new();
    }

    raw_lines.sort_by_key(|line| line.start_us);
    gap_markers.sort_unstable();
    gap_markers.dedup();

    let mut cues = Vec::with_capacity(raw_lines.len());

    for idx in 0..raw_lines.len() {
        let start_us = raw_lines[idx].start_us;

        // First subsequent cue with strictly later start timestamp (handles simultaneous lines).
        let next_line_start = raw_lines[idx + 1..]
            .iter()
            .find(|l| l.start_us > start_us)
            .map(|l| l.start_us);

        // First explicit gap marker strictly after this cue's start.
        let gap_pos = gap_markers.partition_point(|&g| g <= start_us);
        let next_gap = gap_markers.get(gap_pos).copied();

        let next_boundary = match (next_line_start, next_gap) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let explicit_end = raw_lines[idx].explicit_end_us.filter(|&e| e > start_us);
        let max_word_end = raw_lines[idx]
            .spans
            .iter()
            .filter_map(|s| s.explicit_end_us)
            .max();
        let last_word_start = raw_lines[idx].spans.last().map(|s| s.start_us);

        let adjust_explicit_end = |exp: u64| -> u64 {
            let mut adjusted = max_word_end
                .filter(|&w| w > exp && w.saturating_sub(exp) <= 250_000)
                .unwrap_or(exp);
            if let Some(lws) = last_word_start.filter(|&s| s >= adjusted) {
                adjusted = adjusted.max(lws.saturating_add(400_000));
            }
            adjusted
        };

        let end_us = match (explicit_end, next_boundary) {
            (Some(exp), Some(nb)) => {
                // Honor explicit end (preserves silent gap before next cue),
                // but never overshoot the next cue or explicit gap.
                adjust_explicit_end(exp).min(nb)
            }
            (Some(exp), None) => {
                let adjusted = adjust_explicit_end(exp);
                match track_duration_us {
                    Some(dur) if dur > start_us && adjusted > dur.saturating_add(2_000_000) => dur,
                    _ => adjusted,
                }
            }
            (None, Some(nb)) => nb,
            (None, None) => {
                reasonable_final_end(start_us, &raw_lines[idx].spans, track_duration_us)
            }
        };

        let end_us = end_us.max(start_us.saturating_add(1)).min(MAX_TIMESTAMP_US);
        let text = &raw_lines[idx].text;
        if text.is_empty() || text.len() > MAX_CUE_TEXT_BYTES {
            continue;
        }
        let spans = finalize_spans(&raw_lines[idx].spans, text, start_us, end_us);

        cues.push(Cue {
            start_us,
            end_us,
            text: text.clone(),
            spans,
        });
    }

    cues
}

fn reasonable_final_end(start_us: u64, spans: &[RawSpan], track_duration_us: Option<u64>) -> u64 {
    let from_words = spans
        .last()
        .map(|last| {
            last.explicit_end_us
                .filter(|&e| e > start_us)
                .unwrap_or_else(|| last.start_us.saturating_add(DEFAULT_FINAL_WORD_PAD_US))
        })
        .unwrap_or(0);

    let default_end = start_us
        .saturating_add(DEFAULT_FINAL_CUE_DURATION_US)
        .max(from_words);

    let bounded = match track_duration_us {
        Some(dur) if dur > start_us => default_end.min(dur),
        _ => default_end,
    };

    bounded
        .max(
            start_us.saturating_add(
                MIN_CUE_DURATION_US.min(
                    track_duration_us
                        .and_then(|d| d.checked_sub(start_us))
                        .filter(|&rem| rem > 0)
                        .unwrap_or(MIN_CUE_DURATION_US),
                ),
            ),
        )
        .min(MAX_TIMESTAMP_US)
}

fn finalize_spans(
    raw_spans: &[RawSpan],
    text: &str,
    cue_start_us: u64,
    cue_end_us: u64,
) -> Vec<TimedSpan> {
    if raw_spans.is_empty() || cue_end_us <= cue_start_us {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(raw_spans.len());
    let mut last_time = cue_start_us;
    let mut prev_byte_end = 0usize;

    for (i, span) in raw_spans.iter().enumerate() {
        if span.bytes.start >= span.bytes.end
            || span.bytes.end > text.len()
            || span.bytes.start < prev_byte_end
            || !text.is_char_boundary(span.bytes.start)
            || !text.is_char_boundary(span.bytes.end)
        {
            return Vec::new();
        }

        let start_us = span.start_us.clamp(last_time, cue_end_us);
        let next_start = raw_spans
            .get(i + 1)
            .map(|n| n.start_us.clamp(start_us, cue_end_us));

        let end_us = match span.explicit_end_us {
            Some(exp) => {
                let mut e = exp.clamp(start_us, cue_end_us);
                // Keep spans non-overlapping in time so Timeline::new accepts them.
                if let Some(ns) = next_start {
                    if ns > start_us {
                        e = e.min(ns);
                    }
                }
                e
            }
            None => next_start.unwrap_or(cue_end_us),
        };

        if end_us <= start_us {
            return Vec::new();
        }

        out.push(TimedSpan {
            start_us,
            end_us,
            bytes: span.bytes.clone(),
        });
        last_time = end_us;
        prev_byte_end = span.bytes.end;
    }

    out
}

// ---------------------------------------------------------------------------
// Standard LRC & Enhanced LRC parser
// ---------------------------------------------------------------------------

fn parse_lrc(raw: &str, track_duration_us: Option<u64>) -> Vec<Cue> {
    if raw.is_empty() || raw.len() > MAX_LRC_BYTES {
        return Vec::new();
    }

    let cleaned = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut offset_ms: i64 = 0;
    let mut raw_lines: Vec<RawLine> = Vec::new();
    let mut gap_markers: Vec<u64> = Vec::new();

    for line in cleaned.lines() {
        if raw_lines.len() >= MAX_CUES {
            break;
        }
        let line = line.trim_end_matches('\r').trim_start();
        if line.is_empty() {
            continue;
        }

        let mut rest = line;
        let mut timestamps: Vec<u64> = Vec::new();
        let mut saw_metadata_tag = false;

        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                break;
            };
            let inside = &rest[1..close];
            if let Some(ts_us) = parse_lrc_timestamp(inside) {
                timestamps.push(ts_us);
                rest = &rest[close + 1..];
            } else if timestamps.is_empty() {
                if let Some(parsed_offset) = parse_lrc_offset_tag(inside) {
                    offset_ms = parsed_offset;
                    saw_metadata_tag = true;
                    break;
                } else if is_lrc_metadata_tag(inside) {
                    saw_metadata_tag = true;
                    break;
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        if saw_metadata_tag || timestamps.is_empty() {
            continue;
        }

        let body = rest.trim();
        if body.is_empty() {
            for ts in timestamps {
                gap_markers.push(apply_lrc_offset(ts, offset_ms));
            }
            continue;
        }

        let enhanced = parse_enhanced_lrc_body(body, offset_ms);

        for &ts in &timestamps {
            if raw_lines.len() >= MAX_CUES {
                break;
            }
            let start_us = apply_lrc_offset(ts, offset_ms);

            if let Some(ref enh) = enhanced {
                if enh.text.is_empty() {
                    gap_markers.push(start_us);
                    continue;
                }
                let spans_match_occurrence = timestamps.len() == 1
                    || enh
                        .spans
                        .first()
                        .is_some_and(|s| s.start_us.abs_diff(start_us) <= 2_000_000);
                if spans_match_occurrence {
                    let mut spans = Vec::with_capacity(enh.spans.len());
                    for s in &enh.spans {
                        spans.push(RawSpan {
                            start_us: if s.uses_line_start {
                                start_us
                            } else {
                                s.start_us
                            },
                            explicit_end_us: s.explicit_end_us,
                            bytes: s.bytes.clone(),
                        });
                    }
                    raw_lines.push(RawLine {
                        start_us,
                        explicit_end_us: enh.trailing_end_us.filter(|&e| e > start_us),
                        text: enh.text.clone(),
                        spans,
                    });
                } else {
                    raw_lines.push(RawLine {
                        start_us,
                        explicit_end_us: None,
                        text: enh.text.clone(),
                        spans: Vec::new(),
                    });
                }
            } else {
                raw_lines.push(RawLine {
                    start_us,
                    explicit_end_us: None,
                    text: body.to_owned(),
                    spans: Vec::new(),
                });
            }
        }
    }

    finalize_timed_lines(raw_lines, gap_markers, track_duration_us)
}

struct EnhancedSpan {
    start_us: u64,
    uses_line_start: bool,
    explicit_end_us: Option<u64>,
    bytes: std::ops::Range<usize>,
}

struct EnhancedBody {
    text: String,
    spans: Vec<EnhancedSpan>,
    trailing_end_us: Option<u64>,
}

/// Parses inline `<mm:ss.xx>` Enhanced LRC tags if any valid timestamp tags exist.
/// Returns `None` for plain LRC lines (including lines with literal `<` like `<3`).
fn parse_enhanced_lrc_body(body: &str, offset_ms: i64) -> Option<EnhancedBody> {
    if !body.contains('<') {
        return None;
    }

    struct RawPiece {
        text: String,
        start_us: u64,
        uses_line_start: bool,
        explicit_end_us: Option<u64>,
    }

    let mut pieces: Vec<RawPiece> = Vec::new();
    let mut found_any_tag = false;
    let mut trailing_end_us: Option<u64> = None;

    let mut cur_start_us: Option<u64> = None;
    let mut cur_uses_line_start = true;
    let mut cur_text = String::new();

    let mut pos = 0usize;
    let bytes = body.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if let Some(rel_close) = body[pos + 1..].find('>') {
                let inside = &body[pos + 1..pos + 1 + rel_close];
                if let Some(tag_us_raw) = parse_lrc_timestamp(inside) {
                    found_any_tag = true;
                    let tag_us = apply_lrc_offset(tag_us_raw, offset_ms);
                    if !cur_text.is_empty() && pieces.len() < MAX_WORDS_PER_LINE {
                        pieces.push(RawPiece {
                            text: std::mem::take(&mut cur_text),
                            start_us: cur_start_us.unwrap_or(0),
                            uses_line_start: cur_uses_line_start,
                            explicit_end_us: Some(tag_us),
                        });
                    }
                    cur_start_us = Some(tag_us);
                    cur_uses_line_start = false;
                    pos += rel_close + 2;
                    continue;
                }
            }
        }
        let ch = body[pos..].chars().next()?;
        cur_text.push(ch);
        pos += ch.len_utf8();
    }

    if !found_any_tag {
        return None;
    }

    if !cur_text.is_empty() && pieces.len() < MAX_WORDS_PER_LINE {
        pieces.push(RawPiece {
            text: cur_text,
            start_us: cur_start_us.unwrap_or(0),
            uses_line_start: cur_uses_line_start,
            explicit_end_us: None,
        });
    } else if let Some(tag_us) = cur_start_us {
        // Trailing `<mm:ss.xx>` with no text after it explicitly terminates the line.
        trailing_end_us = Some(tag_us);
    }

    let mut full = String::new();
    let mut raw_ranges = Vec::with_capacity(pieces.len());
    for p in &pieces {
        let start = full.len();
        full.push_str(&p.text);
        raw_ranges.push(start..full.len());
    }

    let (trimmed, trim_start) = trim_with_offset(&full);
    let trim_len = trimmed.len();
    let mut spans = Vec::with_capacity(pieces.len());
    for (p, range) in pieces.iter().zip(raw_ranges) {
        let s = range.start.saturating_sub(trim_start).min(trim_len);
        let e = range.end.saturating_sub(trim_start).min(trim_len);
        if s < e && trimmed.is_char_boundary(s) && trimmed.is_char_boundary(e) {
            spans.push(EnhancedSpan {
                start_us: p.start_us,
                uses_line_start: p.uses_line_start,
                explicit_end_us: p.explicit_end_us,
                bytes: s..e,
            });
        }
    }

    Some(EnhancedBody {
        text: trimmed.to_owned(),
        spans,
        trailing_end_us,
    })
}

/// Parses `mm:ss`, `mm:ss.x`, `mm:ss.xx`, `mm:ss.xxx`, `mm:ss:xx`, or `hh:mm:ss.xx`
/// into microseconds.
fn parse_lrc_timestamp(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
    {
        return None;
    }

    let (time_part, frac_part) = match s.split_once('.') {
        Some((t, f)) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (t, Some(f))
        }
        None => (s, None),
    };

    let parts: Vec<&str> = time_part.split(':').collect();
    let (hours, mins, secs, frac_str): (u64, u64, u64, Option<&str>) =
        match (parts.as_slice(), frac_part) {
            ([m, sec], frac) => (0, m.parse().ok()?, sec.parse().ok()?, frac),
            ([a, b, c], Some(frac)) => (
                a.parse().ok()?,
                b.parse().ok()?,
                c.parse().ok()?,
                Some(frac),
            ),
            ([a, b, c], None) => {
                // Disambiguate `mm:ss:xx` (legacy LRC centiseconds) vs `hh:mm:ss`:
                // if `a` and `b` are <= 59 and `c` is 2 digits, treat `mm:ss:xx` when `a < 60`
                // only if `c` could be centiseconds; standard LRC almost never exceeds 1h,
                // while `mm:ss:cc` is common in older files.
                let p0: u64 = a.parse().ok()?;
                let p1: u64 = b.parse().ok()?;
                if p1 < 60 && c.len() == 2 {
                    (0, p0, p1, Some(*c))
                } else {
                    (p0, p1, c.parse().ok()?, None)
                }
            }
            _ => return None,
        };

    if secs >= 60 {
        return None;
    }

    let frac_us: u64 = match frac_str {
        None => 0,
        Some(f) => {
            let digits = f.len().min(6);
            let val: u64 = f[..digits].parse().ok()?;
            val.checked_mul(10u64.pow((6 - digits) as u32))?
        }
    };

    let total_secs = hours
        .checked_mul(3600)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)?;
    let total_us = total_secs.checked_mul(1_000_000)?.checked_add(frac_us)?;
    (total_us <= MAX_TIMESTAMP_US).then_some(total_us)
}

fn parse_lrc_offset_tag(inside: &str) -> Option<i64> {
    let (key, val) = inside.split_once(':')?;
    if !key.trim().eq_ignore_ascii_case("offset") {
        return None;
    }
    let ms: i64 = val.trim().parse().ok()?;
    (ms.unsigned_abs() <= MAX_LRC_OFFSET_MS as u64).then_some(ms)
}

fn is_lrc_metadata_tag(inside: &str) -> bool {
    let Some((key, _)) = inside.split_once(':') else {
        return false;
    };
    let k = key.trim();
    !k.is_empty()
        && k.len() <= 12
        && k.bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'-')
}

/// Standard LRC `[offset:N]` convention: positive shifts lyrics earlier, negative later.
fn apply_lrc_offset(ts_us: u64, offset_ms: i64) -> u64 {
    if offset_ms > 0 {
        ts_us.saturating_sub((offset_ms as u64).saturating_mul(1_000))
    } else if offset_ms < 0 {
        ts_us
            .saturating_add(offset_ms.unsigned_abs().saturating_mul(1_000))
            .min(MAX_TIMESTAMP_US)
    } else {
        ts_us
    }
}

// ---------------------------------------------------------------------------
// Conservative metadata matching & wrong-mix protection
// ---------------------------------------------------------------------------

const MIX_REMIX: u32 = 1 << 0;
const MIX_EXTENDED: u32 = 1 << 1;
const MIX_EDIT: u32 = 1 << 2;
const MIX_LIVE: u32 = 1 << 3;
const MIX_ACOUSTIC: u32 = 1 << 4;
const MIX_SPEED: u32 = 1 << 5;
const MIX_VOCAL: u32 = 1 << 6;
const MIX_ALT: u32 = 1 << 7;

struct QueryTrack {
    api_title: String,
    api_artist: String,
    search_title: String,
    search_artist: String,
    api_album: String,
    base_title: String,
    norm_album: String,
    artist_tokens: Vec<String>,
    norm_artist: String,
    has_explicit_artist: bool,
    mix_qualifiers: u32,
    duration_secs: Option<u64>,
}

impl QueryTrack {
    fn from_media_info(info: &MediaInfo) -> Option<Self> {
        let title = strip_combining_diacritics(&info.title);
        let raw_title = title.trim();
        if raw_title.is_empty() {
            return None;
        }
        let artist = strip_combining_diacritics(&info.artist);
        let raw_artist = strip_youtube_topic(artist.trim());
        let album = strip_combining_diacritics(&info.album);
        let api_album = album.trim();

        let (effective_title, effective_artist, has_explicit_artist) = if !raw_artist.is_empty() {
            (raw_title.to_owned(), raw_artist.to_owned(), true)
        } else if let Some((inferred_artist, inferred_title)) = split_artist_title(raw_title) {
            (inferred_title, inferred_artist, false)
        } else {
            (raw_title.to_owned(), String::new(), false)
        };

        let mix_qualifiers = extract_mix_qualifiers(&effective_title);
        let cleaned_title = strip_harmless_title_noise(&effective_title);
        let api_title = if cleaned_title.is_empty() {
            effective_title.clone()
        } else {
            cleaned_title
        };
        let search_title = strip_feature_tags(&api_title);
        let search_title = if search_title.is_empty() {
            api_title.clone()
        } else {
            search_title
        };
        let base_title = normalize_text(&search_title);
        if base_title.is_empty() {
            return None;
        }

        let norm_artist = normalize_text(&effective_artist);
        let artist_tokens = split_artist_tokens(&effective_artist);
        let search_artist = artist_tokens
            .first()
            .cloned()
            .unwrap_or_else(|| effective_artist.clone());

        let duration_secs = info
            .length_us
            .filter(|&us| us > 0)
            .map(|us| (us.saturating_add(500_000)) / 1_000_000)
            .filter(|&s| s > 0 && s <= MAX_TRACK_DURATION_SECS);

        Some(Self {
            api_title,
            api_artist: effective_artist,
            search_title,
            search_artist,
            api_album: api_album.to_owned(),
            base_title,
            norm_album: normalize_text(api_album),
            artist_tokens,
            norm_artist,
            has_explicit_artist,
            mix_qualifiers,
            duration_secs,
        })
    }

    fn can_search(&self) -> bool {
        if !self.norm_artist.is_empty() {
            return true;
        }
        // Without an artist, require strong disambiguators (album, or non-trivial title + duration).
        if !self.norm_album.is_empty() {
            return true;
        }
        self.duration_secs.is_some() && self.base_title.chars().count() >= 4
    }
}

enum SearchOutcome {
    Matched(Lyrics, Option<u64>),
    Instrumental(Option<u64>),
    None,
}

fn validate_get_record(record: &LrclibRecord, query: &QueryTrack) -> bool {
    if let (Some(q_dur), Some(r_dur)) = (query.duration_secs, record.valid_duration_secs()) {
        if (r_dur - q_dur as f64).abs() > GET_DURATION_TOLERANCE_SECS {
            return false;
        }
    }
    let Some(title) = record.title() else {
        return false;
    };
    let Some(artist) = record.artist() else {
        return false;
    };
    let base_title = normalize_text(&strip_feature_tags(&strip_harmless_title_noise(title)));
    base_title == query.base_title
        && extract_mix_qualifiers(title) == query.mix_qualifiers
        && match_artist(&query.norm_artist, &query.artist_tokens, artist).is_some()
}

fn select_best_search_match(
    records: &[LrclibRecord],
    query: &QueryTrack,
    track_duration_us: Option<u64>,
) -> SearchOutcome {
    struct ScoredCandidate<'a> {
        record: &'a LrclibRecord,
        norm_artist: String,
        meta_score: i32,
        duration_diff_ms: i64,
        exact_instrumental: bool,
    }

    let artistless = query.norm_artist.is_empty();
    let max_dur_diff = if artistless && query.norm_album.is_empty() {
        ARTISTLESS_DURATION_TOLERANCE_SECS
    } else {
        SEARCH_DURATION_TOLERANCE_SECS
    };

    let mut candidates: Vec<ScoredCandidate<'_>> = Vec::new();

    for record in records.iter().take(MAX_SEARCH_RESULTS) {
        if !record.is_valid_record() {
            continue;
        }
        let Some(rec_title) = record.title() else {
            continue;
        };

        // 1. Mix/version qualifiers must match strictly to avoid wrong mixes.
        let rec_quals = extract_mix_qualifiers(rec_title);
        if rec_quals != query.mix_qualifiers {
            continue;
        }

        // 2. Normalized base title must match.
        let rec_clean_title = strip_feature_tags(&strip_harmless_title_noise(rec_title));
        let rec_base_title = normalize_text(&rec_clean_title);
        let rec_full_title = normalize_text(rec_title);
        let title_score = if rec_base_title == query.base_title {
            40
        } else if rec_full_title == query.base_title {
            38
        } else {
            continue;
        };

        // 3. Duration check when track length is known.
        let duration_diff_ms = match (query.duration_secs, record.valid_duration_secs()) {
            (Some(q_dur), Some(r_dur)) => {
                let diff = (r_dur - q_dur as f64).abs();
                if diff > max_dur_diff {
                    continue;
                }
                (diff * 1_000.0).round() as i64
            }
            (Some(_), None) => {
                if artistless {
                    continue;
                }
                2_500
            }
            (None, _) => {
                if artistless && query.norm_album.is_empty() {
                    continue;
                }
                1_500
            }
        };

        // 4. Artist & album checks.
        let rec_artist_raw = record.artist().unwrap_or("");
        let rec_norm_artist = normalize_text(rec_artist_raw);
        let artist_score = if artistless {
            0
        } else {
            let Some(score) =
                match_artist(&query.norm_artist, &query.artist_tokens, rec_artist_raw)
            else {
                continue;
            };
            score
        };

        let rec_norm_album = record.album().map(normalize_text).unwrap_or_default();
        let album_matches = !query.norm_album.is_empty()
            && !rec_norm_album.is_empty()
            && (rec_norm_album == query.norm_album
                || rec_norm_album.contains(&query.norm_album)
                || query.norm_album.contains(&rec_norm_album));
        if artistless && !query.norm_album.is_empty() && !album_matches {
            continue;
        }
        let album_score = if album_matches { 12 } else { 0 };

        // Prefer tight duration alignment.
        let dur_bonus = (3_000 - duration_diff_ms.min(3_000)) as i32 / 300; // 0..=10
        let meta_score = title_score + artist_score + album_score + dur_bonus;
        let exact_instrumental = record.is_instrumental()
            && duration_diff_ms <= 2_000
            && (album_matches || artist_score >= 25);

        candidates.push(ScoredCandidate {
            record,
            norm_artist: rec_norm_artist,
            meta_score,
            duration_diff_ms,
            exact_instrumental,
        });
    }

    if candidates.is_empty() {
        return SearchOutcome::None;
    }

    // Without an artist or album, refuse to guess if multiple distinct artists match.
    if artistless && query.norm_album.is_empty() {
        let distinct_artists: BTreeSet<&str> = candidates
            .iter()
            .map(|c| c.norm_artist.as_str())
            .filter(|a| !a.is_empty())
            .collect();
        if distinct_artists.len() != 1 {
            return SearchOutcome::None;
        }
    }

    let mut best_timed: Option<(i32, i64, Lyrics, Option<u64>)> = None;
    let mut best_plain: Option<(i32, i64, Lyrics, Option<u64>)> = None;
    let mut best_instrumental_meta: Option<(i32, Option<u64>)> = None;

    for cand in &candidates {
        let (decoded, rec_dur) = decode_record_and_duration(cand.record, track_duration_us);
        if cand.record.is_instrumental() {
            if cand.exact_instrumental {
                let replace = best_instrumental_meta
                    .as_ref()
                    .is_none_or(|(prev, _)| cand.meta_score > *prev);
                if replace {
                    best_instrumental_meta = Some((cand.meta_score, rec_dur));
                }
            }
            continue;
        }

        match decoded {
            Lyrics::Timed(ref cues) => {
                let richness_bonus = if cues_have_word_spans(cues) { 18 } else { 8 };
                let total = cand.meta_score + richness_bonus;
                let better = best_timed
                    .as_ref()
                    .is_none_or(|(best_score, best_diff, _, _)| {
                        total > *best_score
                            || (total == *best_score && cand.duration_diff_ms < *best_diff)
                    });
                if better {
                    best_timed = Some((total, cand.duration_diff_ms, decoded, rec_dur));
                }
            }
            Lyrics::Plain(_) => {
                let better = best_plain
                    .as_ref()
                    .is_none_or(|(best_score, best_diff, _, _)| {
                        cand.meta_score > *best_score
                            || (cand.meta_score == *best_score
                                && cand.duration_diff_ms < *best_diff)
                    });
                if better {
                    best_plain = Some((cand.meta_score, cand.duration_diff_ms, decoded, rec_dur));
                }
            }
            Lyrics::Unavailable => {}
        }
    }

    if let Some((inst_score, inst_dur)) = best_instrumental_meta {
        let timed_beats_inst = best_timed
            .as_ref()
            .is_some_and(|(score, _, _, _)| *score > inst_score + 18);
        if !timed_beats_inst {
            return SearchOutcome::Instrumental(inst_dur);
        }
    }

    if let Some((_, _, lyrics, dur)) = best_timed {
        return SearchOutcome::Matched(lyrics, dur);
    }
    if let Some((_, _, lyrics, dur)) = best_plain {
        return SearchOutcome::Matched(lyrics, dur);
    }

    SearchOutcome::None
}

/// Secondary search pass used only when a streamed album track reports a much longer
/// `mpris:length` (e.g. MSE buffer stitching 2+ songs into 8:05 or 13:41) and no LRCLIB
/// record exists near that combined length.
fn select_stitched_search_fallback(records: &[LrclibRecord], query: &QueryTrack) -> SearchOutcome {
    let Some(q_dur) = query.duration_secs else {
        return SearchOutcome::None;
    };
    if !query.has_explicit_artist || query.norm_album.is_empty() {
        return SearchOutcome::None;
    }

    struct StitchedCand<'a> {
        record: &'a LrclibRecord,
        meta_score: i32,
        rec_dur_secs: f64,
        album_matches: bool,
    }

    let mut matching: Vec<StitchedCand<'_>> = Vec::new();
    let mut min_dur = f64::INFINITY;
    let mut max_dur = 0.0_f64;

    for record in records.iter().take(MAX_SEARCH_RESULTS) {
        if !record.is_valid_record() {
            continue;
        }
        let Some(rec_title) = record.title() else {
            continue;
        };
        if extract_mix_qualifiers(rec_title) != query.mix_qualifiers {
            continue;
        }
        let rec_clean_title = strip_feature_tags(&strip_harmless_title_noise(rec_title));
        let rec_base_title = normalize_text(&rec_clean_title);
        let rec_full_title = normalize_text(rec_title);
        let title_score = if rec_base_title == query.base_title {
            40
        } else if rec_full_title == query.base_title {
            38
        } else {
            continue;
        };

        let Some(artist_score) = match_artist(
            &query.norm_artist,
            &query.artist_tokens,
            record.artist().unwrap_or(""),
        ) else {
            continue;
        };

        let Some(r_dur) = record.valid_duration_secs().filter(|&d| d >= 20.0) else {
            continue;
        };
        min_dur = min_dur.min(r_dur);
        max_dur = max_dur.max(r_dur);

        if (q_dur as f64) < r_dur + 30.0 {
            continue;
        }

        let rec_norm_album = record.album().map(normalize_text).unwrap_or_default();
        let album_matches = !rec_norm_album.is_empty()
            && (rec_norm_album == query.norm_album
                || rec_norm_album.contains(&query.norm_album)
                || query.norm_album.contains(&rec_norm_album));
        let album_score = if album_matches { 16 } else { 0 };

        matching.push(StitchedCand {
            record,
            meta_score: title_score + artist_score + album_score,
            rec_dur_secs: r_dur,
            album_matches,
        });
    }

    if matching.is_empty() {
        return SearchOutcome::None;
    }

    let any_album_match = matching.iter().any(|c| c.album_matches);
    let tight_duration_consensus = (max_dur - min_dur) <= 6.0;
    if !any_album_match && !tight_duration_consensus {
        return SearchOutcome::None;
    }

    let mut best_timed: Option<(i32, Lyrics, Option<u64>)> = None;
    let mut best_plain: Option<(i32, Lyrics, Option<u64>)> = None;
    let mut best_inst: Option<(i32, Option<u64>)> = None;

    for cand in &matching {
        if any_album_match && !cand.album_matches {
            continue;
        }
        let _ = cand.rec_dur_secs;
        // Pass `None` so the catalog record's own single-track duration bounds final cues.
        let (decoded, rec_dur) = decode_record_and_duration(cand.record, None);
        if cand.record.is_instrumental() {
            if cand.album_matches {
                if best_inst.as_ref().is_none_or(|(s, _)| cand.meta_score > *s) {
                    best_inst = Some((cand.meta_score, rec_dur));
                }
            }
            continue;
        }

        match decoded {
            Lyrics::Timed(ref cues) => {
                let bonus = if cues_have_word_spans(cues) { 18 } else { 8 };
                let score = cand.meta_score + bonus;
                if best_timed.as_ref().is_none_or(|(s, _, _)| score > *s) {
                    best_timed = Some((score, decoded, rec_dur));
                }
            }
            Lyrics::Plain(_) => {
                if best_plain
                    .as_ref()
                    .is_none_or(|(s, _, _)| cand.meta_score > *s)
                {
                    best_plain = Some((cand.meta_score, decoded, rec_dur));
                }
            }
            Lyrics::Unavailable => {}
        }
    }

    if let Some((inst_score, inst_dur)) = best_inst {
        let timed_beats_inst = best_timed
            .as_ref()
            .is_some_and(|(score, _, _)| *score > inst_score + 18);
        if !timed_beats_inst {
            return SearchOutcome::Instrumental(inst_dur);
        }
    }
    if let Some((_, lyrics, dur)) = best_timed {
        return SearchOutcome::Matched(lyrics, dur);
    }
    if let Some((_, lyrics, dur)) = best_plain {
        return SearchOutcome::Matched(lyrics, dur);
    }
    SearchOutcome::None
}

fn match_artist(query_norm: &str, query_tokens: &[String], candidate_raw: &str) -> Option<i32> {
    let cand_norm = normalize_text(candidate_raw);
    if cand_norm.is_empty() {
        return None;
    }
    if cand_norm == query_norm {
        return Some(30);
    }
    let cand_tokens = split_artist_tokens(candidate_raw);
    if query_tokens.is_empty() || cand_tokens.is_empty() {
        return None;
    }
    if query_tokens[0] == cand_tokens[0] {
        return Some(25);
    }
    if query_tokens.iter().any(|qt| cand_tokens.contains(qt)) {
        return Some(18);
    }
    None
}

fn strip_youtube_topic(artist: &str) -> &str {
    for suffix in [" - Topic", " — Topic", " – Topic", " - topic"] {
        if let Some(stripped) = artist.strip_suffix(suffix) {
            return stripped.trim();
        }
    }
    artist
}

fn split_artist_title(raw_title: &str) -> Option<(String, String)> {
    for sep in [" - ", " — ", " – "] {
        if let Some((left, right)) = raw_title.split_once(sep) {
            let left = left.trim();
            let right = right.trim();
            if left.is_empty() || right.is_empty() {
                continue;
            }
            // Do not split if the right-hand side (outside parenthetical tags) is a
            // version/remaster/mix suffix like `"The Chain - 2004 Remaster"` or
            // `"Hotel California - Live"`.
            let outside = strip_bracketed_segments(right);
            if outside.is_empty()
                || is_remaster_or_video_tag(&outside)
                || extract_mix_qualifiers_from_segment(&outside) != 0
            {
                return None;
            }
            return Some((left.to_owned(), right.to_owned()));
        }
    }
    None
}

fn strip_bracketed_segments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    for ch in s.chars() {
        match ch {
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            _ if depth_paren == 0 && depth_bracket == 0 => out.push(ch),
            _ => {}
        }
    }
    collapse_spaces(&out)
}

fn extract_mix_qualifiers(title: &str) -> u32 {
    let mut flags = 0u32;

    // 1. Inspect bracketed/parenthesized segments and trailing dash suffixes.
    for seg in extract_qualifier_segments(title) {
        flags |= extract_mix_qualifiers_from_segment(&seg);
    }

    // 2. Also inspect the full title for unmistakable mix keywords written without brackets.
    let norm = format!(" {} ", normalize_text(title));
    if contains_any_phrase(&norm, &[" remix ", " rmx ", " mashup ", " bootleg "]) {
        flags |= MIX_REMIX;
    }
    if contains_any_phrase(&norm, &[" radio edit ", " tv size ", " anime size "]) {
        flags |= MIX_EDIT;
    }
    if contains_any_phrase(&norm, &[" unplugged "]) {
        flags |= MIX_LIVE;
    }
    if contains_any_phrase(&norm, &[" acoustic "]) {
        flags |= MIX_ACOUSTIC;
    }
    if contains_any_phrase(
        &norm,
        &[
            " sped up ",
            " speed up ",
            " slowed ",
            " nightcore ",
            " daycore ",
            " chopped ",
            " 8d ",
        ],
    ) {
        flags |= MIX_SPEED;
    }
    if contains_any_phrase(
        &norm,
        &[
            " instrumental ",
            " karaoke ",
            " off vocal ",
            " acapella ",
            " a capella ",
            " a cappella ",
        ],
    ) {
        flags |= MIX_VOCAL;
    }

    flags
}

fn extract_mix_qualifiers_from_segment(segment: &str) -> u32 {
    let norm = format!(" {} ", normalize_text(segment));
    let mut flags = 0u32;

    if contains_any_phrase(
        &norm,
        &[
            " remix ",
            " rmx ",
            " mix ",
            " rework ",
            " bootleg ",
            " mashup ",
            " vip ",
            " dub ",
        ],
    ) {
        flags |= MIX_REMIX;
    }
    if contains_any_phrase(
        &norm,
        &[
            " extended ",
            " long version ",
            " long ver ",
            " full version ",
            " full ver ",
            " 12 inch ",
        ],
    ) {
        flags |= MIX_EXTENDED;
    }
    if contains_any_phrase(
        &norm,
        &[
            " edit ",
            " radio edit ",
            " single edit ",
            " short version ",
            " short ver ",
            " tv size ",
            " tv edit ",
            " anime size ",
            " movie ver ",
            " game ver ",
        ],
    ) {
        flags |= MIX_EDIT;
    }
    if contains_any_phrase(
        &norm,
        &[
            " live ",
            " concert ",
            " unplugged ",
            " session ",
            " sessions ",
            " tiny desk ",
        ],
    ) {
        flags |= MIX_LIVE;
    }
    if contains_any_phrase(
        &norm,
        &[
            " acoustic ",
            " stripped ",
            " piano ",
            " orchestral ",
            " symphonic ",
        ],
    ) {
        flags |= MIX_ACOUSTIC;
    }
    if contains_any_phrase(
        &norm,
        &[
            " sped up ",
            " speed up ",
            " slowed ",
            " reverb ",
            " nightcore ",
            " daycore ",
            " chopped ",
            " screwed ",
            " 8d ",
            " pitched ",
        ],
    ) {
        flags |= MIX_SPEED;
    }
    if contains_any_phrase(
        &norm,
        &[
            " instrumental ",
            " karaoke ",
            " off vocal ",
            " no vocal ",
            " minus one ",
            " acapella ",
            " a capella ",
            " a cappella ",
            " vocal only ",
        ],
    ) {
        flags |= MIX_VOCAL;
    }
    if contains_any_phrase(
        &norm,
        &[
            " demo ",
            " cover ",
            " tribute ",
            " parody ",
            " rehearsal ",
            " alternate ",
            " alt take ",
            " alt version ",
        ],
    ) {
        flags |= MIX_ALT;
    }

    flags
}

fn extract_qualifier_segments(title: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut stack: Option<(char, usize)> = None;
    for (idx, ch) in title.char_indices() {
        match (stack, ch) {
            (None, '(') => stack = Some((')', idx + 1)),
            (None, '[') => stack = Some((']', idx + 1)),
            (Some((close, start)), c) if c == close => {
                segments.push(title[start..idx].to_owned());
                stack = None;
            }
            _ => {}
        }
    }
    for sep in [" - ", " — ", " – "] {
        if let Some((_, tail)) = title.rsplit_once(sep) {
            segments.push(tail.to_owned());
        }
    }
    segments
}

fn strip_harmless_title_noise(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let chars: Vec<(usize, char)> = title.char_indices().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let (start_byte, ch) = chars[i];
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            if let Some(j) = chars[i + 1..].iter().position(|&(_, c)| c == close) {
                let end_idx = i + 1 + j;
                let inner_start = start_byte + ch.len_utf8();
                let inner_end = chars[end_idx].0;
                let inner = &title[inner_start..inner_end];
                if is_remaster_or_video_tag(inner)
                    && extract_mix_qualifiers_from_segment(inner) == 0
                {
                    i = end_idx + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    let mut result = out.trim().to_owned();
    for sep in [" - ", " — ", " – "] {
        if let Some((head, tail)) = result.rsplit_once(sep) {
            if is_remaster_or_video_tag(tail) && extract_mix_qualifiers_from_segment(tail) == 0 {
                result = head.trim().to_owned();
            }
        }
    }

    collapse_spaces(&result)
}

fn strip_feature_tags(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let chars: Vec<(usize, char)> = title.char_indices().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let (start_byte, ch) = chars[i];
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            if let Some(j) = chars[i + 1..].iter().position(|&(_, c)| c == close) {
                let end_idx = i + 1 + j;
                let inner_start = start_byte + ch.len_utf8();
                let inner_end = chars[end_idx].0;
                let inner = &title[inner_start..inner_end];
                if is_feature_segment(inner) {
                    i = end_idx + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    let lower = out.to_lowercase();
    for marker in [" feat. ", " feat ", " ft. ", " ft ", " featuring "] {
        if let Some(idx) = lower.find(marker) {
            // Only cut if idx is on a char boundary of `out`.
            if out.is_char_boundary(idx) {
                out.truncate(idx);
                break;
            }
        }
    }

    collapse_spaces(&out)
}

fn is_feature_segment(seg: &str) -> bool {
    let norm = normalize_text(seg);
    norm.starts_with("feat ")
        || norm.starts_with("ft ")
        || norm.starts_with("featuring ")
        || norm.starts_with("with ")
}

fn is_remaster_or_video_tag(seg: &str) -> bool {
    let norm = normalize_text(seg);
    if norm.is_empty() {
        return false;
    }
    let padded = format!(" {norm} ");
    if matches!(
        norm.as_str(),
        "official video"
            | "official music video"
            | "music video"
            | "official audio"
            | "official lyric video"
            | "lyric video"
            | "lyrics"
            | "with lyrics"
            | "official visualizer"
            | "visualizer"
            | "audio"
            | "video"
            | "hd"
            | "hq"
            | "4k"
            | "mv"
            | "m v"
            | "explicit"
            | "clean"
            | "album version"
            | "single version"
            | "original"
    ) {
        return true;
    }
    contains_any_phrase(
        &padded,
        &[
            " remaster ",
            " remastered ",
            " official video ",
            " music video ",
            " official audio ",
            " lyric video ",
            " visualizer ",
            " deluxe edition ",
            " anniversary edition ",
        ],
    )
}

fn contains_any_phrase(padded_norm: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|p| padded_norm.contains(p))
}

fn split_artist_tokens(artist: &str) -> Vec<String> {
    let mut normalized = artist.to_lowercase();
    for sep in [
        " featuring ",
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " with ",
        " & ",
        " x ",
        ",",
        ";",
        "/",
    ] {
        normalized = normalized.replace(sep, "\n");
    }
    let mut tokens: Vec<String> = Vec::new();
    for part in normalized.lines() {
        let t = normalize_text(part);
        if !t.is_empty() && !tokens.contains(&t) {
            tokens.push(t);
        }
    }
    tokens
}

fn is_combining_diacritic(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn strip_combining_diacritics(input: &str) -> String {
    input
        .chars()
        .filter(|&ch| !is_combining_diacritic(ch))
        .collect()
}

fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;

    for ch in input.chars() {
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '`' | '\u{00B4}') {
            // Drop apostrophes so "Don't" matches "Dont".
            continue;
        }
        if ch == '&' {
            if !prev_space {
                out.push(' ');
            }
            out.push_str("and ");
            prev_space = true;
            continue;
        }
        for lower in ch.to_lowercase() {
            if is_combining_diacritic(lower) {
                continue;
            }
            let folded = fold_common_diacritic(lower);
            if folded.is_alphanumeric() {
                out.push(folded);
                prev_space = false;
            } else if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        }
    }

    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn fold_common_diacritic(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ă' | 'ą' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ě' | 'ę' | 'ē' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ī' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ő' | 'ō' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ů' | 'ű' | 'ū' => 'u',
        'ý' | 'ÿ' => 'y',
        'č' | 'ć' | 'ç' => 'c',
        'ď' | 'đ' => 'd',
        'ĺ' | 'ľ' | 'ł' => 'l',
        'ň' | 'ń' | 'ñ' => 'n',
        'ř' | 'ŕ' => 'r',
        'š' | 'ś' | 'ş' => 's',
        'ť' | 'ţ' => 't',
        'ž' | 'ź' | 'ż' => 'z',
        _ => c,
    }
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn media(title: &str, artist: &str, album: &str, length_secs: Option<u64>) -> MediaInfo {
        MediaInfo {
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            url: String::new(),
            length_us: length_secs.map(|s| s * 1_000_000),
            is_browser: false,
        }
    }

    fn assert_cue_invariants(cues: &[Cue]) {
        assert!(!cues.is_empty());
        for w in cues.windows(2) {
            assert!(w[0].start_us <= w[1].start_us, "cues not sorted");
        }
        for cue in cues {
            assert!(!cue.text.trim().is_empty(), "cue text must be non-empty");
            assert!(
                cue.end_us > cue.start_us,
                "cue end ({}) must exceed start ({})",
                cue.end_us,
                cue.start_us
            );
            let mut last_time = cue.start_us;
            let mut prev_end_byte = 0usize;
            for span in &cue.spans {
                assert!(span.bytes.start < span.bytes.end);
                assert!(span.bytes.end <= cue.text.len());
                assert!(span.bytes.start >= prev_end_byte);
                assert!(cue.text.get(span.bytes.clone()).is_some());
                assert!(span.start_us >= last_time);
                assert!(span.end_us > span.start_us);
                assert!(span.end_us <= cue.end_us);
                last_time = span.end_us;
                prev_end_byte = span.bytes.end;
            }
        }
    }

    const SYNTHETIC_WORDS: &[&str] = &[
        "anchor", "bridge", "canvas", "cedar", "clover", "compass", "copper", "feather", "harbor",
        "hollow", "kettle", "lantern", "marble", "meadow", "orchard", "pebble", "quartz", "ribbon",
        "ripple", "signal", "summit", "timber", "willow", "window",
    ];

    struct SeededRng(u64);

    impl SeededRng {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next_u64(&mut self) -> u64 {
            // SplitMix64 for reproducible synthetic lyric fixtures without extra dependencies.
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn words(&mut self, count: usize) -> Vec<&'static str> {
            (0..count)
                .map(|_| SYNTHETIC_WORDS[(self.next_u64() as usize) % SYNTHETIC_WORDS.len()])
                .collect()
        }

        fn line(&mut self, count: usize) -> String {
            self.words(count).join(" ")
        }
    }

    fn yaml_word_line(
        words: &[&str],
        start_ms: u64,
        end_ms: u64,
        word_starts_ms: &[u64],
    ) -> String {
        assert_eq!(words.len(), word_starts_ms.len());
        let text = words.join(" ");
        let mut out = format!(
            "  - text: '{text}'\n    start_ms: {start_ms}\n    end_ms: {end_ms}\n    words:\n"
        );
        for (i, (&word, &w_start)) in words.iter().zip(word_starts_ms).enumerate() {
            let piece = if i + 1 < words.len() {
                format!("{word} ")
            } else {
                word.to_owned()
            };
            out.push_str(&format!(
                "      - text: '{piece}'\n        start_ms: {w_start}\n"
            ));
        }
        out
    }

    #[test]
    fn decodes_official_lrclib_word_synced_lyricsfile_payload() {
        let payload = r#"{
          "id": 1337,
          "name": "First Light",
          "trackName": "First Light",
          "artistName": "JAMeWi",
          "albumName": "Daybreak",
          "duration": 176.457,
          "instrumental": false,
          "hasWordSync": true,
          "plainLyrics": "Here comes a sunrise.\nWe follow a path past the meadow.",
          "syncedLyrics": "[00:00.29] Here comes a sunrise.\n[00:03.84] We follow a path past the meadow.",
          "lyricsfile": "version: \"1.0\"\nmetadata:\n  title: \"First Light\"\n  artist: \"JAMeWi\"\n  album: \"Daybreak\"\n  duration_ms: 176457\nlines:\n  - text: \"Here comes a sunrise.\"\n    start_ms: 290\n    end_ms: 3840\n    words:\n      - text: \"Here \"\n        start_ms: 290\n      - text: \"comes \"\n        start_ms: 536\n      - text: \"a \"\n        start_ms: 784\n      - text: \"sunrise.\"\n        start_ms: 923\n  - text: \"We follow a path past the meadow.\"\n    start_ms: 3840\n    end_ms: 9010\n    words:\n      - text: \"We \"\n        start_ms: 3840\n      - text: \"follow \"\n        start_ms: 4191\n      - text: \"a \"\n        start_ms: 4713\n      - text: \"path \"\n        start_ms: 4911\n      - text: \"past \"\n        start_ms: 5398\n      - text: \"the \"\n        start_ms: 6107\n      - text: \"meadow.\"\n        start_ms: 6629\nplain: |\n  Here comes a sunrise.\n  We follow a path past the meadow.\n"
        }"#;

        let record: LrclibRecord = serde_json::from_str(payload).unwrap();
        let Lyrics::Timed(cues) = decode_record(&record, Some(176_457_000)) else {
            panic!("expected Timed lyrics");
        };

        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 2);

        let c0 = &cues[0];
        assert_eq!(c0.text, "Here comes a sunrise.");
        assert_eq!(c0.start_us, 290_000);
        assert_eq!(c0.end_us, 3_840_000);
        assert_eq!(c0.spans.len(), 4);
        assert_eq!(&c0.text[c0.spans[0].bytes.clone()], "Here ");
        assert_eq!(c0.spans[0].start_us, 290_000);
        assert_eq!(c0.spans[0].end_us, 536_000);
        assert_eq!(&c0.text[c0.spans[3].bytes.clone()], "sunrise.");
        assert_eq!(c0.spans[3].start_us, 923_000);
        assert_eq!(c0.spans[3].end_us, 3_840_000);

        let c1 = &cues[1];
        assert_eq!(c1.start_us, 3_840_000);
        assert_eq!(c1.end_us, 9_010_000);
        assert_eq!(c1.spans.len(), 7);
        assert_eq!(&c1.text[c1.spans[6].bytes.clone()], "meadow.");
        assert_eq!(c1.spans[6].start_us, 6_629_000);
        assert_eq!(c1.spans[6].end_us, 9_010_000);
    }

    #[test]
    fn decodes_subword_and_utf8_timings_with_explicit_word_ends_and_gaps() {
        let yaml = r#"
version: '1.0'
metadata:
  title: 'Multilingual'
  artist: 'Test'
  duration_ms: 30000
lines:
  - text: 'triumph ありがとう'
    start_ms: 1000
    words:
      - text: 'tri'
        start_ms: 1000
        end_ms: 1300
      - text: 'umph '
        start_ms: 1300
        end_ms: 1800
      - text: 'あり'
        start_ms: 2000
        end_ms: 2400
      - text: 'がとう'
        start_ms: 2400
        end_ms: 3100
  - text: 'Ľúbim ťa'
    start_ms: 10000
    words:
      - text: 'Ľú'
        start_ms: 10000
        end_ms: 10300
      - text: 'bim '
        start_ms: 10300
        end_ms: 10700
      - text: 'ťa'
        start_ms: 10700
        end_ms: 11200
"#;
        let doc = parse_lyricsfile_yaml(yaml).unwrap();
        let cues = decode_lyricsfile_lines(doc.lines.as_deref().unwrap(), Some(30_000_000));
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 2);

        // First cue ends at last word's explicit end_ms (3100ms), preserving gap before 10000ms.
        assert_eq!(cues[0].end_us, 3_100_000);
        let texts0: Vec<&str> = cues[0]
            .spans
            .iter()
            .map(|s| &cues[0].text[s.bytes.clone()])
            .collect();
        assert_eq!(texts0, vec!["tri", "umph ", "あり", "がとう"]);
        assert_eq!(cues[0].spans[1].end_us, 1_800_000);
        assert_eq!(cues[0].spans[2].start_us, 2_000_000);

        let texts1: Vec<&str> = cues[1]
            .spans
            .iter()
            .map(|s| &cues[1].text[s.bytes.clone()])
            .collect();
        assert_eq!(texts1, vec!["Ľú", "bim ", "ťa"]);
        assert_eq!(cues[1].end_us, 11_200_000);
    }

    #[test]
    fn lyricsfile_handles_unquoted_scalars_negative_ts_and_falls_back_on_broken_yaml() {
        let yaml = r#"
version: 1.0
lines:
  - text: 1999
    start_ms: 1000.0
    end_ms: 2500
  - text: negative
    start_ms: -500
  - text: 'Hello world'
    start_ms: 3000
    words:
      - text: 'Hello'
        start_ms: 3000
      - text: 'world'
        start_ms: 3600
"#;
        let doc = parse_lyricsfile_yaml(yaml).unwrap();
        let cues = decode_lyricsfile_lines(doc.lines.as_deref().unwrap(), Some(20_000_000));
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "1999");
        assert_eq!(cues[1].text, "Hello world");
        assert_eq!(cues[1].spans.len(), 2);
        assert_eq!(&cues[1].text[cues[1].spans[0].bytes.clone()], "Hello");
        assert_eq!(&cues[1].text[cues[1].spans[1].bytes.clone()], "world");

        // Broken YAML falls back cleanly to syncedLyrics LRC.
        let rec: LrclibRecord = serde_json::from_str(
            r#"{
              "trackName": "Fallback",
              "artistName": "Band",
              "duration": 120,
              "instrumental": false,
              "lyricsfile": "lines: [::invalid yaml",
              "syncedLyrics": "[00:05.00] Line one\n[00:10.00] Line two"
            }"#,
        )
        .unwrap();
        let Lyrics::Timed(cues) = decode_record(&rec, Some(120_000_000)) else {
            panic!("expected LRC fallback");
        };
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Line one");
        assert_eq!(cues[0].end_us, 10_000_000);
    }

    #[test]
    fn parses_standard_lrc_with_gaps_multi_timestamps_offset_and_bounded_final_end() {
        let lrc = "\u{FEFF}[ar:Artist]\n[ti:Song]\n[offset:+500]\n\
            [00:02.50][00:20.50] Chorus line\n\
            [00:06.00]\n\
            [00:12.25] Middle <3 line\n\
            [00:15.125] Final line before long outro\n";

        // 120s track with last lyric at ~14.625s -> final cue uses reasonable 6s end, not 120s.
        let cues = parse_lrc(lrc, Some(120_000_000));
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 4);

        // Offset +500ms shifts timestamps 500ms earlier.
        assert_eq!(cues[0].text, "Chorus line");
        assert_eq!(cues[0].start_us, 2_000_000);
        // Explicit gap at 00:06.00 (-500ms => 5.5s) ends cues[0].
        assert_eq!(cues[0].end_us, 5_500_000);

        // Literal `<3` is preserved as plain text, not misparsed as Enhanced LRC.
        assert_eq!(cues[1].text, "Middle <3 line");
        assert_eq!(cues[1].start_us, 11_750_000);
        assert!(cues[1].spans.is_empty());

        assert_eq!(cues[2].start_us, 14_625_000);
        assert_eq!(cues[2].end_us, 20_000_000);

        // Final cue (Chorus line at 20.0s) gets reasonable 6s duration.
        assert_eq!(cues[3].text, "Chorus line");
        assert_eq!(cues[3].start_us, 20_000_000);
        assert_eq!(cues[3].end_us, 26_000_000);

        // When track ends sooner (22s), final cue clamps to track duration.
        let clamped = parse_lrc(lrc, Some(22_000_000));
        assert_eq!(clamped[3].end_us, 22_000_000);
    }

    #[test]
    fn parses_enhanced_lrc_inline_word_and_subword_timings() {
        let lrc = "[00:12.50] <00:12.50>I <00:12.80>see <00:13.10>tr<00:13.30>ees <00:13.90>\n\
                   [00:16.00] Plain line\n";
        let cues = parse_lrc(lrc, Some(60_000_000));
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 2);

        let c0 = &cues[0];
        assert_eq!(c0.text, "I see trees");
        assert_eq!(c0.start_us, 12_500_000);
        assert_eq!(c0.end_us, 13_900_000); // trailing <00:13.90> sets explicit end!
        let pieces: Vec<&str> = c0.spans.iter().map(|s| &c0.text[s.bytes.clone()]).collect();
        assert_eq!(pieces, vec!["I ", "see ", "tr", "ees"]);
        assert_eq!(c0.spans[2].start_us, 13_100_000);
        assert_eq!(c0.spans[2].end_us, 13_300_000);
        assert_eq!(c0.spans[3].start_us, 13_300_000);
        assert_eq!(c0.spans[3].end_us, 13_900_000);
    }

    #[test]
    fn handles_plain_instrumental_and_empty_fallbacks() {
        let plain_rec: LrclibRecord = serde_json::from_str(
            r#"{
              "trackName": "Plain Song",
              "artistName": "Singer",
              "duration": 180,
              "instrumental": false,
              "plainLyrics": "First line\r\nSecond line\r\n",
              "syncedLyrics": null,
              "lyricsfile": null
            }"#,
        )
        .unwrap();
        assert_eq!(
            decode_record(&plain_rec, Some(180_000_000)),
            Lyrics::Plain("First line\nSecond line".to_owned())
        );

        let inst_rec: LrclibRecord = serde_json::from_str(
            r#"{
              "trackName": "Orion",
              "artistName": "Metallica",
              "duration": 507,
              "instrumental": true,
              "plainLyrics": "should be ignored",
              "syncedLyrics": "[00:01.00] should be ignored"
            }"#,
        )
        .unwrap();
        assert_eq!(
            decode_record(&inst_rec, Some(507_000_000)),
            Lyrics::Unavailable
        );

        let yaml_inst_rec: LrclibRecord = serde_json::from_str(
            r#"{
              "trackName": "Intro",
              "artistName": "Band",
              "duration": 60,
              "instrumental": false,
              "lyricsfile": "version: '1.0'\nmetadata:\n  title: Intro\n  artist: Band\n  instrumental: true\n"
            }"#,
        )
        .unwrap();
        assert_eq!(
            decode_record(&yaml_inst_rec, Some(60_000_000)),
            Lyrics::Unavailable
        );
    }

    #[test]
    fn percent_encodes_query_parameters_and_builds_urls() {
        assert_eq!(percent_encode("The Chain"), "The%20Chain");
        assert_eq!(
            percent_encode("Rock & Roll+100%"),
            "Rock%20%26%20Roll%2B100%25"
        );
        assert_eq!(percent_encode("Beyoncé"), "Beyonc%C3%A9");

        let url = build_get_url("The Chain", "Fleetwood Mac", Some("Rumours"), Some(269));
        assert_eq!(
            url,
            "https://lrclib.net/api/get?track_name=The%20Chain&artist_name=Fleetwood%20Mac&album_name=Rumours&duration=269"
        );
        let search_url = build_search_url("Harbor Lantern", None, None);
        assert_eq!(
            search_url,
            "https://lrclib.net/api/search?track_name=Harbor%20Lantern"
        );
    }

    #[test]
    fn normalize_text_skips_decomposed_diacritics() {
        assert_eq!(
            normalize_text("Nikdy Nebolo Leps\u{030c}ie"),
            "nikdy nebolo lepsie"
        );
        assert_eq!(
            normalize_text("Peter Bic\u{030c} Project"),
            "peter bic project"
        );
        assert_eq!(normalize_text("İce & Co."), "ice and co");
    }

    #[test]
    fn decomposed_metadata_produces_clean_query_fields() {
        let info = media(
            "Nikdy Nebolo Leps\u{030c}ie",
            "HEX",
            "Z\u{030c}ivot",
            Some(200),
        );
        let query = QueryTrack::from_media_info(&info).unwrap();
        assert_eq!(query.api_title, "Nikdy Nebolo Lepsie");
        assert_eq!(query.search_title, "Nikdy Nebolo Lepsie");
        assert_eq!(query.api_artist, "HEX");
        assert_eq!(query.search_artist, "hex");
        assert_eq!(query.api_album, "Zivot");
        assert_eq!(query.norm_album, "zivot");

        let info = media(
            "Peter Bic\u{030c} Project - Where Did You Go",
            "",
            "",
            Some(200),
        );
        let query = QueryTrack::from_media_info(&info).unwrap();
        assert_eq!(query.api_title, "Where Did You Go");
        assert_eq!(query.api_artist, "Peter Bic Project");
        assert_eq!(query.search_artist, "peter bic project");
    }

    #[test]
    fn decomposed_metadata_matches_precomposed_candidates() {
        for (title, artist, candidate_title, candidate_artist) in [
            (
                "Nikdy Nebolo Leps\u{030c}ie",
                "HEX",
                "Nikdy Nebolo Lepšie",
                "HEX",
            ),
            (
                "Where Did You Go",
                "Peter Bic\u{030c} Project",
                "Where Did You Go",
                "Peter Bič Project",
            ),
        ] {
            let info = media(title, artist, "Z\u{030c}ivot", Some(200));
            let query = QueryTrack::from_media_info(&info).unwrap();
            let record: LrclibRecord = serde_json::from_value(serde_json::json!({
                "trackName": candidate_title,
                "artistName": candidate_artist,
                "albumName": "Život",
                "duration": 200,
                "syncedLyrics": "[00:01.00] Matched lyrics"
            }))
            .unwrap();
            assert!(validate_get_record(&record, &query));
            assert!(matches!(
                select_best_search_match(&[record], &query, info.length_us),
                SearchOutcome::Matched(Lyrics::Timed(_), Some(200_000_000))
            ));
        }
    }

    #[test]
    fn conservative_search_avoids_wrong_mixes_and_prefers_word_sync_among_valid_matches() {
        let records: Vec<LrclibRecord> = serde_json::from_str(
            r#"[
              {
                "trackName": "Blinding Lights (Chromatics Remix)",
                "artistName": "The Weeknd",
                "albumName": "After Hours",
                "duration": 200,
                "instrumental": false,
                "lyricsfile": "version: '1.0'\nlines:\n  - text: 'Wrong remix'\n    start_ms: 1000\n    words:\n      - text: 'Wrong '\n        start_ms: 1000\n      - text: 'remix'\n        start_ms: 1500\n"
              },
              {
                "trackName": "Blinding Lights (Live at SoFi Stadium)",
                "artistName": "The Weeknd",
                "albumName": "Live",
                "duration": 200,
                "instrumental": false,
                "syncedLyrics": "[00:01.00] Wrong live"
              },
              {
                "trackName": "Blinding Lights (Sped Up)",
                "artistName": "The Weeknd",
                "albumName": "Sped Up",
                "duration": 165,
                "instrumental": false,
                "syncedLyrics": "[00:01.00] Wrong sped up"
              },
              {
                "trackName": "Blinding Lights",
                "artistName": "The Weeknd",
                "albumName": "After Hours",
                "duration": 200,
                "instrumental": false,
                "syncedLyrics": "[00:13.00] Line synced studio"
              },
              {
                "trackName": "Blinding Lights",
                "artistName": "The Weeknd",
                "albumName": "After Hours",
                "duration": 200,
                "instrumental": false,
                "lyricsfile": "version: '1.0'\nlines:\n  - text: 'Word synced studio'\n    start_ms: 13000\n    end_ms: 16000\n    words:\n      - text: 'Word '\n        start_ms: 13000\n      - text: 'synced '\n        start_ms: 13500\n      - text: 'studio'\n        start_ms: 14200\n"
              }
            ]"#,
        )
        .unwrap();

        let info = media(
            "Blinding Lights (Official Video)",
            "The Weeknd - Topic",
            "After Hours (Deluxe)",
            Some(200),
        );
        let query = QueryTrack::from_media_info(&info).unwrap();
        let SearchOutcome::Matched(Lyrics::Timed(cues), Some(dur_us)) =
            select_best_search_match(&records, &query, info.length_us)
        else {
            panic!("expected studio word-synced match");
        };
        assert_eq!(dur_us, 200_000_000);
        assert_eq!(cues[0].text, "Word synced studio");
        assert_eq!(cues[0].spans.len(), 3);
    }

    #[test]
    fn remaster_tag_matches_studio_but_ambiguous_artistless_search_returns_none() {
        let remaster_info = media(
            "The Chain (2004 Remaster)",
            "Fleetwood Mac",
            "Rumours",
            Some(269),
        );
        let q = QueryTrack::from_media_info(&remaster_info).unwrap();
        assert_eq!(q.mix_qualifiers, 0);
        assert_eq!(q.base_title, "the chain");

        // Two different artists with same title & duration when artist is missing -> refuse to guess!
        let mut rng = SeededRng::new(0x5711_A11E);
        let line_a = rng.line(4);
        let line_b = rng.line(5);
        assert_ne!(line_a, line_b);
        let ambiguous_records: Vec<LrclibRecord> = serde_json::from_value(serde_json::json!([
            {
                "trackName": "Signal Lantern",
                "artistName": "North Harbor",
                "duration": 176,
                "syncedLyrics": format!("[00:10.00] {line_a}")
            },
            {
                "trackName": "Signal Lantern",
                "artistName": "South Meadow",
                "duration": 176,
                "syncedLyrics": format!("[00:00.29] {line_b}")
            }
        ]))
        .unwrap();
        let artistless_info = media("Signal Lantern", "", "", Some(176));
        let aq = QueryTrack::from_media_info(&artistless_info).unwrap();
        assert!(matches!(
            select_best_search_match(&ambiguous_records, &aq, artistless_info.length_us),
            SearchOutcome::None
        ));

        // With YouTube-style "Artist - Title (Official Video)" split, resolves unambiguously.
        let yt_info = media(
            "South Meadow - Signal Lantern (Official Audio)",
            "",
            "",
            Some(176),
        );
        let ytq = QueryTrack::from_media_info(&yt_info).unwrap();
        let SearchOutcome::Matched(Lyrics::Timed(cues), Some(dur_us)) =
            select_best_search_match(&ambiguous_records, &ytq, yt_info.length_us)
        else {
            panic!("expected unambiguous match from split Artist - Title");
        };
        assert_eq!(dur_us, 176_000_000);
        assert_eq!(cues[0].text, line_b);

        // Dash-separated remaster/live suffix must NOT be mistaken for "Artist - Title".
        assert_eq!(split_artist_title("The Chain - 2004 Remaster"), None);
        assert_eq!(split_artist_title("Hotel California - Live"), None);
        assert_eq!(
            split_artist_title("Daft Punk - Instant Crush (Remix)"),
            Some(("Daft Punk".to_owned(), "Instant Crush (Remix)".to_owned()))
        );
    }

    #[test]
    fn cancelled_lookup_returns_unavailable_immediately() {
        let cancelled = AtomicBool::new(true);
        let info = media("The Chain", "Fleetwood Mac", "Rumours", Some(269));
        assert_eq!(lookup(&info, &cancelled), Lyrics::Unavailable);
    }

    #[test]
    fn lyricsfile_explicit_gap_simultaneous_lines_and_yaml_plain_fallback() {
        let yaml = r#"
version: '1.0'
lines:
  - text: 'Lead vocal'
    start_ms: 1000
  - text: ''
    start_ms: 3500
  - text: 'Duet A'
    start_ms: 8000
  - text: 'Duet B'
    start_ms: 8000
  - text: 'After duet'
    start_ms: 12000
"#;
        let doc = parse_lyricsfile_yaml(yaml).unwrap();
        let cues = decode_lyricsfile_lines(doc.lines.as_deref().unwrap(), Some(30_000_000));
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 4);
        // Empty line at 3500ms ends first cue without emitting an empty cue.
        assert_eq!(cues[0].text, "Lead vocal");
        assert_eq!(cues[0].end_us, 3_500_000);
        // Simultaneous lines at 8000ms both extend to next strictly later cue (12000ms).
        assert_eq!(cues[1].start_us, 8_000_000);
        assert_eq!(cues[1].end_us, 12_000_000);
        assert_eq!(cues[2].start_us, 8_000_000);
        assert_eq!(cues[2].end_us, 12_000_000);

        // Plain-only lyricsfile fallback when plainLyrics & syncedLyrics are absent.
        let rec: LrclibRecord = serde_json::from_str(
            r#"{
              "trackName": "Acoustic Sketch",
              "artistName": "Indie",
              "duration": 90,
              "instrumental": false,
              "plainLyrics": null,
              "syncedLyrics": null,
              "lyricsfile": "version: '1.0'\nmetadata:\n  title: 'Acoustic Sketch'\n  artist: 'Indie'\nplain: |\n  Line A\n  Line B\n"
            }"#,
        )
        .unwrap();
        assert_eq!(
            decode_record(&rec, Some(90_000_000)),
            Lyrics::Plain("Line A\nLine B".to_owned())
        );
    }

    #[test]
    fn rejects_error_json_wrong_get_mix_and_respects_exact_instrumental_search() {
        let err_rec: LrclibRecord = serde_json::from_str(
            r#"{"statusCode": 404, "name": "TrackNotFound", "message": "Failed to find specified track"}"#,
        )
        .unwrap();
        assert!(!err_rec.is_valid_record());

        let info = media("Song", "Artist", "Album", Some(200));
        let query = QueryTrack::from_media_info(&info).unwrap();

        let wrong_mix: LrclibRecord = serde_json::from_str(
            r#"{"trackName": "Song (Acoustic)", "artistName": "Artist", "duration": 200}"#,
        )
        .unwrap();
        assert!(!validate_get_record(&wrong_mix, &query));

        let wrong_dur: LrclibRecord = serde_json::from_str(
            r#"{"trackName": "Song", "artistName": "Artist", "duration": 215}"#,
        )
        .unwrap();
        assert!(!validate_get_record(&wrong_dur, &query));

        // Exact instrumental match prevents falling back to a lower-scoring non-exact vocal hit.
        let records: Vec<LrclibRecord> = serde_json::from_str(
            r#"[
              {
                "trackName": "Song",
                "artistName": "Artist",
                "albumName": "Album",
                "duration": 200,
                "instrumental": true
              },
              {
                "trackName": "Song",
                "artistName": "Artist, Guest",
                "albumName": "Other",
                "duration": 202.5,
                "instrumental": false,
                "syncedLyrics": "[00:01.00] Vocal edit"
              }
            ]"#,
        )
        .unwrap();
        assert!(matches!(
            select_best_search_match(&records, &query, info.length_us),
            SearchOutcome::Instrumental(Some(200_000_000))
        ));

        // Stitched MSE album stream (e.g. Apple Music reporting 4:10 + 3:55 = 8:05 = 485s)
        // recovers the exact 4:10 catalog record + duration, while rejecting albumless videos
        // and small edit-length differences.
        let mut rng = SeededRng::new(0x5717_C4ED);
        let stitched_line = format!("{},", rng.line(5));
        let stitched_records: Vec<LrclibRecord> = serde_json::from_value(serde_json::json!([
            {
                "trackName": "Tichý Breh",
                "artistName": "Kvarteto",
                "albumName": "Večerný Prístav 2024",
                "duration": 250.0,
                "instrumental": false,
                "syncedLyrics": format!("[00:31.00] {stitched_line}")
            }
        ]))
        .unwrap();
        let stitched_info = media(
            "Tichý Breh",
            "Kvarteto",
            "Večerný Prístav 2024",
            Some(485),
        );
        let sq = QueryTrack::from_media_info(&stitched_info).unwrap();
        assert!(matches!(
            select_best_search_match(&stitched_records, &sq, stitched_info.length_us),
            SearchOutcome::None
        ));
        let SearchOutcome::Matched(Lyrics::Timed(stitched_cues), Some(resolved_dur)) =
            select_stitched_search_fallback(&stitched_records, &sq)
        else {
            panic!("expected stitched album fallback to recover catalog song");
        };
        assert_eq!(resolved_dur, 250_000_000);
        assert_eq!(stitched_cues[0].text, stitched_line);
        assert!(stitched_cues[0].end_us <= 250_000_000);

        // Albumless YouTube video with long duration must NOT match stitched fallback.
        let yt_long = media("Tichý Breh", "Kvarteto", "", Some(485));
        let yt_long_q = QueryTrack::from_media_info(&yt_long).unwrap();
        assert!(matches!(
            select_stitched_search_fallback(&stitched_records, &yt_long_q),
            SearchOutcome::None
        ));

        // Slightly overlapping explicit word end_ms clamps cleanly to next word start
        // so spans stay strictly non-overlapping and positive-duration for Timeline::new.
        let overlap_yaml = r#"
version: '1.0'
lines:
  - text: 'One two'
    start_ms: 1000
    end_ms: 2500
    words:
      - text: 'One '
        start_ms: 1000
        end_ms: 1800
      - text: 'two'
        start_ms: 1600
        end_ms: 2500
"#;
        let overlap_doc = parse_lyricsfile_yaml(overlap_yaml).unwrap();
        let overlap_cues =
            decode_lyricsfile_lines(overlap_doc.lines.as_deref().unwrap(), Some(10_000_000));
        assert_cue_invariants(&overlap_cues);
        assert_eq!(overlap_cues[0].spans.len(), 2);
        assert_eq!(overlap_cues[0].spans[0].end_us, 1_600_000);
        assert_eq!(overlap_cues[0].spans[1].start_us, 1_600_000);
    }

    #[test]
    fn corrupt_compressed_lyricsfile_falls_back_to_clean_synced_lyrics() {
        let mut rng = SeededRng::new(0xE59E_5501);
        let words0 = rng.words(8);
        let words1 = rng.words(7);
        let line0 = words0.join(" ");
        let line1 = words1.join(" ");
        let yaml = format!(
            "version: '1.0'\nlines:\n{}{}",
            yaml_word_line(
                &words0,
                8650,
                8850,
                &[8650, 8673, 8713, 8750, 8763, 8772, 8795, 8831],
            ),
            yaml_word_line(
                &words1,
                8850,
                12300,
                &[8850, 10130, 10230, 10630, 11310, 11390, 11570],
            ),
        );
        let rec: LrclibRecord = serde_json::from_value(serde_json::json!({
            "trackName": "Copper Kettle",
            "artistName": "Cedar Band",
            "duration": 176,
            "instrumental": false,
            "lyricsfile": yaml,
            "syncedLyrics": format!("[00:08.88] {line0}\n[00:12.34] {line1}\n")
        }))
        .unwrap();

        let Lyrics::Timed(cues) = decode_record(&rec, Some(176_000_000)) else {
            panic!("expected fallback to syncedLyrics");
        };
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, line0);
        assert_eq!(cues[1].text, line1);
        assert_eq!(cues[0].start_us, 8_880_000);
        assert_eq!(cues[0].end_us, 12_340_000);
        assert!(cues[0].spans.is_empty());
        assert!(cues[1].spans.is_empty());
    }

    #[test]
    fn lyricsfile_line_end_equal_to_last_word_start_preserves_word_spans() {
        let mut rng = SeededRng::new(0x9A17_7001);
        let words = rng.words(7);
        let line0 = words.join(" ");
        let next_line = rng.line(3);
        let yaml = format!(
            "version: '1.0'\nlines:\n{}  - text: '{next_line}'\n    start_ms: 22080\n    end_ms: 24000\n",
            yaml_word_line(&words, 19270, 20338, &[19270, 19450, 19620, 19780, 19950, 20140, 20338]),
        );
        let doc = parse_lyricsfile_yaml(&yaml).unwrap();
        let cues = decode_lyricsfile_lines(doc.lines.as_deref().unwrap(), Some(60_000_000));
        assert_cue_invariants(&cues);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, line0);
        assert_eq!(cues[1].text, next_line);
        assert_eq!(cues[0].spans.len(), 7);
        assert_eq!(cues[0].end_us, 20_738_000);
        assert_eq!(cues[0].spans[6].start_us, 20_338_000);
        assert_eq!(cues[0].spans[6].end_us, 20_738_000);
        assert_eq!(&cues[0].text[cues[0].spans[6].bytes.clone()], words[6]);
    }
}
