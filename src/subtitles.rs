//! Automatic discovery and extraction of existing text subtitles for JAMeWi.
//!
//! Supported automatic sources (no user upload, manual attachment, `.lrc` reading,
//! microphone capture, or audio transcription):
//! 1. Local video containers with embedded text subtitle tracks via `ffprobe` + `ffmpeg`
//!    (`subrip`/`srt`, `ass`/`ssa`, `webvtt`, `mov_text`, `text`, `eia_608`, etc.),
//!    constrained to the `file` protocol so containers/playlists cannot trigger network I/O,
//!    and rebased onto the media presentation timeline (including non-zero container start times).
//! 2. Local matching-stem sidecar text subtitle files (`.vtt`, `.srt`, `.ass`, `.ssa` only;
//!    never `.lrc`) next to a local video when no embedded text subtitle stream yields cues.
//! 3. Existing public captions for recognized YouTube videos via `yt-dlp`
//!    (`json3`, `vtt`, `srt`), preferring creator captions over original-language
//!    automatic captions, supporting both direct YouTube video URLs and strict
//!    `(title, channel, duration)` search matching when browsers omit `xesam:url`,
//!    with bounded runtime, output size, temporary files only, and strict URL canonicalization.
//!
//! Limitations:
//! - Active player subtitle track selection / caption toggle state is not exposed by MPRIS2
//!   or [`MediaInfo`], so stream selection uses container `default`/disposition metadata and
//!   user locale preferences (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG`) with English fallback.
//! - Image/bitmap embedded subtitles (Blu-ray PGS, DVD VobSub, DVB bitmap, XSUB) cannot be
//!   extracted as text without OCR and are skipped.
//! - Remote YouTube captions require `yt-dlp` on `PATH` and only support public non-live videos;
//!   arbitrary non-YouTube remote URLs are never fetched over the network.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};

use crate::captions::{
    deduplicate_caption_badges, format_caption_badge, run_output, run_with_stdout, CaptionOption,
    Cue, MediaInfo, SubtitleSourceHint, TimedSpan,
};

const FFPROBE_TIMEOUT: Duration = Duration::from_secs(6);
const FFPROBE_MAX_BYTES: usize = 1024 * 1024;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(15);
const YTDLP_SEARCH_TIMEOUT: Duration = Duration::from_secs(12);
const YTDLP_PROBE_TIMEOUT: Duration = Duration::from_secs(18);
const YTDLP_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
const YTDLP_MAX_SEARCH_BYTES: usize = 2 * 1024 * 1024;
const YTDLP_MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const YTDLP_MAX_DOWNLOAD_STDOUT_BYTES: usize = 256 * 1024;
const YOUTUBE_SEARCH_LIMIT: usize = 10;
const MAX_YOUTUBE_SEARCH_CANDIDATES: usize = 25;
const MAX_YOUTUBE_TRACKS_PER_SOURCE: usize = 2;
const YOUTUBE_SEARCH_DURATION_TOLERANCE_US: u64 = 6_000_000;

const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CUES: usize = 20_000;
const MAX_CUE_TEXT_BYTES: usize = 1_024;
const MAX_STREAM_FALLBACKS: usize = 2;
const MAX_SIDECAR_DIR_ENTRIES: usize = 512;
const MAX_YOUTUBE_DURATION_US: u64 = 12 * 3600 * 1_000_000;
/// ASS timestamps (`H:MM:SS.cc`) cap at `9:59:59.99` in FFmpeg's ASS muxer, so streams
/// with very large presentation offsets fall back to WebVTT extraction instead.
const MAX_ASS_ORIGIN_US: u64 = 8 * 3600 * 1_000_000;

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when `info` identifies a known video source (local video container or
/// recognized video platform/URL) where song lyric lookups (e.g. LRCLIB) should be avoided.
///
/// Music-first surfaces such as `music.youtube.com`, local audio files, and audio streaming
/// services return `false`.
pub fn is_video(info: &MediaInfo) -> bool {
    if let Some(path) = info.local_path() {
        return is_local_video_path(&path);
    }

    let url = info.url.trim();
    if url.is_empty() {
        return false;
    }

    if let Some(ext) = local_uri_or_path_extension(url) {
        return is_video_extension(ext);
    }

    if extract_youtube_video_id(url).is_some() {
        return true;
    }

    is_known_video_url(url)
}

#[derive(Debug, Default)]
pub struct LoadedSubtitles {
    pub cues: Option<Vec<Cue>>,
    pub options: Vec<CaptionOption>,
    pub active_source: Option<SubtitleSourceHint>,
    pub duration_us: Option<u64>,
    pub matched_video: bool,
}

/// Automatically discovers and extracts existing text captions for `info`, returning
/// normalized, non-overlapping cues in the media presentation timeline (`0..duration`).
///
/// Returns `None` if cancelled, if no supported automatic subtitle source exists, or if
/// extraction yields no usable text cues.
#[allow(dead_code)]
pub fn load(info: &MediaInfo, cancelled: &AtomicBool) -> Option<Vec<Cue>> {
    load_with_hint(info, &SubtitleSourceHint::Auto, cancelled)
}

/// Discovers and extracts text captions for `info`, honoring an explicit player subtitle
/// selection hint (such as the active track or external subtitle file reported by `mpv`).
#[allow(dead_code)]
pub fn load_with_hint(
    info: &MediaInfo,
    hint: &SubtitleSourceHint,
    cancelled: &AtomicBool,
) -> Option<Vec<Cue>> {
    load_with_hint_and_options(info, hint, cancelled).cues
}

/// Extracts captions for `info` according to `hint` and also returns all discovered
/// text caption tracks (for independent language/track switching in JAMeWi).
pub fn load_with_hint_and_options(
    info: &MediaInfo,
    hint: &SubtitleSourceHint,
    cancelled: &AtomicBool,
) -> LoadedSubtitles {
    if is_cancelled(cancelled) {
        return LoadedSubtitles::default();
    }

    match hint {
        SubtitleSourceHint::Disabled => LoadedSubtitles {
            cues: None,
            options: info
                .local_path()
                .map(|p| discover_local_options(&p, &preferred_languages(), cancelled))
                .unwrap_or_default(),
            active_source: None,
            duration_us: None,
            matched_video: is_video(info),
        },
        SubtitleSourceHint::ExternalFile(sub_path) => {
            let cues = load_external_subtitle_file(sub_path, cancelled);
            let mut options = info
                .local_path()
                .map(|p| discover_local_options(&p, &preferred_languages(), cancelled))
                .unwrap_or_default();
            let ext_source = SubtitleSourceHint::ExternalFile(sub_path.clone());
            if !options.iter().any(|o| o.source == ext_source) {
                let idx = options.len();
                let name = sub_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("External");
                options.push(CaptionOption {
                    source: ext_source.clone(),
                    badge: format_caption_badge(None, idx),
                    label: format!("{name} (External)"),
                });
                deduplicate_caption_badges(&mut options);
            }
            let active_source = cues.is_some().then_some(ext_source);
            LoadedSubtitles {
                cues,
                options,
                active_source,
                duration_us: None,
                matched_video: true,
            }
        }
        SubtitleSourceHint::EmbeddedStream { ff_index, lang } => {
            let Some(path) = info.local_path() else {
                return LoadedSubtitles::default();
            };
            load_local_video_with_options(&path, Some(*ff_index), lang.as_deref(), cancelled)
        }
        SubtitleSourceHint::Language(lang) => {
            if let Some(path) = info.local_path() {
                return load_local_video_with_options(&path, None, Some(lang.as_str()), cancelled);
            }
            if let Some(video_id) = resolve_youtube_video_id(info, cancelled) {
                return load_youtube_captions_with_options(
                    &video_id,
                    info.length_us,
                    Some(lang.as_str()),
                    cancelled,
                );
            }
            LoadedSubtitles::default()
        }
        SubtitleSourceHint::Auto => {
            if let Some(path) = info.local_path() {
                return load_local_video_with_options(&path, None, None, cancelled);
            }
            if let Some(video_id) = resolve_youtube_video_id(info, cancelled) {
                return load_youtube_captions_with_options(
                    &video_id,
                    info.length_us,
                    None,
                    cancelled,
                );
            }
            LoadedSubtitles::default()
        }
    }
}

fn is_cancelled(cancelled: &AtomicBool) -> bool {
    cancelled.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Media classification & strict URL / YouTube parsing
// ---------------------------------------------------------------------------

fn is_local_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(is_video_extension)
}

fn local_uri_or_path_extension(raw: &str) -> Option<&str> {
    let candidate = if let Some(rest) = raw
        .strip_prefix("file://")
        .or_else(|| raw.strip_prefix("FILE://"))
    {
        rest.split(['?', '#']).next().unwrap_or("")
    } else if raw.starts_with('/') {
        raw
    } else {
        return None;
    };

    let filename = candidate.rsplit('/').next()?;
    let (_, ext) = filename.rsplit_once('.')?;
    (!ext.is_empty()).then_some(ext)
}

fn is_video_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mkv"
            | "mp4"
            | "m4v"
            | "webm"
            | "mov"
            | "avi"
            | "wmv"
            | "flv"
            | "f4v"
            | "ts"
            | "m2ts"
            | "mts"
            | "mpg"
            | "mpeg"
            | "ogv"
            | "ogm"
            | "3gp"
            | "3g2"
            | "vob"
            | "mxf"
            | "asf"
            | "rm"
            | "rmvb"
            | "divx"
    )
}

fn is_remote_video_path_extension(ext: &str) -> bool {
    is_video_extension(ext) || matches!(ext.to_ascii_lowercase().as_str(), "m3u8" | "mpd")
}

struct UrlParts<'a> {
    scheme: &'a str,
    host: &'a str,
    path: &'a str,
    query: &'a str,
}

fn parse_http_url(raw: &str) -> Option<UrlParts<'_>> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }

    // Strip fragment first.
    let without_frag = rest.split_once('#').map_or(rest, |(before, _)| before);
    let (authority, path_and_query) = match without_frag.find(['/', '?']) {
        Some(idx) => (&without_frag[..idx], &without_frag[idx..]),
        None => (without_frag, ""),
    };

    // Reject empty authority, whitespace, or userinfo (`user@host`).
    if authority.is_empty()
        || authority.contains('@')
        || authority
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }

    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let end = after_open.find(']')?;
        &after_open[..end]
    } else if let Some((h, port)) = authority.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        h
    } else {
        authority
    };

    if host.is_empty() {
        return None;
    }

    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path_and_query, ""),
    };

    Some(UrlParts {
        scheme,
        host,
        path,
        query,
    })
}

fn is_valid_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Extracts and validates an 11-character YouTube video ID from a recognized YouTube video URL.
///
/// Explicitly returns `None` for `music.youtube.com` so YouTube Music tracks continue to use
/// song lyric lookup, and rejects playlists, channels, userinfo, and lookalike domains.
fn extract_youtube_video_id(url: &str) -> Option<String> {
    let parts = parse_http_url(url)?;
    let _ = parts.scheme;
    let host = parts.host.to_ascii_lowercase();

    // Keep YouTube Music on the music/lyrics path.
    if host == "music.youtube.com" {
        return None;
    }

    if host == "youtu.be" || host == "www.youtu.be" {
        let seg = parts.path.trim_start_matches('/').split('/').next()?;
        return is_valid_youtube_id(seg).then(|| seg.to_owned());
    }

    if host == "youtube-nocookie.com" || host == "www.youtube-nocookie.com" {
        let mut segs = parts.path.trim_start_matches('/').split('/');
        if segs.next() == Some("embed") {
            let id = segs.next()?;
            return is_valid_youtube_id(id).then(|| id.to_owned());
        }
        return None;
    }

    if !matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com"
    ) {
        return None;
    }

    let trimmed_path = parts.path.trim_matches('/');
    if trimmed_path == "watch" {
        for pair in parts.query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "v" && is_valid_youtube_id(v) {
                    return Some(v.to_owned());
                }
            }
        }
        return None;
    }

    let mut segs = trimmed_path.split('/');
    match (segs.next(), segs.next()) {
        (Some("shorts" | "live" | "embed" | "v"), Some(id)) if is_valid_youtube_id(id) => {
            Some(id.to_owned())
        }
        _ => None,
    }
}

fn is_known_video_url(url: &str) -> bool {
    let Some(parts) = parse_http_url(url) else {
        return false;
    };
    let host = parts.host.to_ascii_lowercase();

    if host == "music.youtube.com" {
        return false;
    }

    let is_video_host = matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "youtu.be"
            | "www.youtu.be"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
            | "vimeo.com"
            | "www.vimeo.com"
            | "player.vimeo.com"
            | "twitch.tv"
            | "www.twitch.tv"
            | "m.twitch.tv"
            | "clips.twitch.tv"
            | "dailymotion.com"
            | "www.dailymotion.com"
            | "netflix.com"
            | "www.netflix.com"
            | "disneyplus.com"
            | "www.disneyplus.com"
            | "primevideo.com"
            | "www.primevideo.com"
            | "crunchyroll.com"
            | "www.crunchyroll.com"
            | "hulu.com"
            | "www.hulu.com"
            | "max.com"
            | "play.max.com"
            | "hbomax.com"
            | "www.hbomax.com"
            | "bilibili.com"
            | "www.bilibili.com"
            | "nebula.tv"
            | "www.nebula.tv"
            | "odysee.com"
            | "www.odysee.com"
            | "rumble.com"
            | "www.rumble.com"
            | "floatplane.com"
            | "www.floatplane.com"
    );

    if is_video_host {
        return true;
    }

    if let Some(last_seg) = parts.path.rsplit('/').next() {
        if let Some((_, ext)) = last_seg.rsplit_once('.') {
            if is_remote_video_path_extension(ext) {
                return true;
            }
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Language preferences & ISO 639 matching
// ---------------------------------------------------------------------------

/// Pairs of (ISO 639-1, ISO 639-2/T, optional ISO 639-2/B).
const ISO_LANG_TABLE: &[(&str, &str, Option<&str>)] = &[
    ("en", "eng", None),
    ("sk", "slk", Some("slo")),
    ("cs", "ces", Some("cze")),
    ("de", "deu", Some("ger")),
    ("fr", "fra", Some("fre")),
    ("es", "spa", None),
    ("it", "ita", None),
    ("pt", "por", None),
    ("pl", "pol", None),
    ("ru", "rus", None),
    ("uk", "ukr", None),
    ("ja", "jpn", None),
    ("ko", "kor", None),
    ("zh", "zho", Some("chi")),
    ("nl", "nld", Some("dut")),
    ("sv", "swe", None),
    ("no", "nor", None),
    ("nb", "nob", None),
    ("nn", "nno", None),
    ("da", "dan", None),
    ("fi", "fin", None),
    ("hu", "hun", None),
    ("ro", "ron", Some("rum")),
    ("bg", "bul", None),
    ("hr", "hrv", None),
    ("sr", "srp", None),
    ("sl", "slv", None),
    ("tr", "tur", None),
    ("ar", "ara", None),
    ("he", "heb", None),
    ("hi", "hin", None),
    ("vi", "vie", None),
    ("th", "tha", None),
    ("id", "ind", None),
    ("el", "ell", Some("gre")),
    ("ca", "cat", None),
    ("eu", "eus", Some("baq")),
    ("gl", "glg", None),
    ("lt", "lit", None),
    ("lv", "lav", None),
    ("et", "est", None),
    ("is", "isl", Some("ice")),
    ("ga", "gle", None),
    ("mt", "mlt", None),
    ("sq", "sqi", Some("alb")),
    ("mk", "mkd", Some("mac")),
    ("bs", "bos", None),
    ("be", "bel", None),
    ("fa", "fas", Some("per")),
    ("ur", "urd", None),
    ("bn", "ben", None),
    ("ta", "tam", None),
    ("te", "tel", None),
    ("ms", "msa", Some("may")),
    ("tl", "tgl", None),
];

/// Normalizes a language tag (e.g. `"en_US.UTF-8"`, `"slk"`, `"slo"`, `"fr-CA"`) to a
/// canonical lowercase ISO 639-1 code when known, or a sanitized 2-3 letter primary tag.
pub(crate) fn normalize_lang_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Strip encoding (`.UTF-8`) and modifier (`@euro`).
    let base = trimmed.split(['.', '@']).next().unwrap_or("").trim();
    let primary = base
        .split(['_', '-'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    if primary.is_empty()
        || primary == "c"
        || primary == "posix"
        || primary == "und"
        || primary == "zxx"
        || primary == "mul"
        || !(2..=3).contains(&primary.len())
        || !primary.bytes().all(|b| b.is_ascii_lowercase())
    {
        return None;
    }

    for &(iso1, iso2t, iso2b) in ISO_LANG_TABLE {
        if primary == iso1 || primary == iso2t || iso2b == Some(primary.as_str()) {
            return Some(iso1.to_owned());
        }
    }

    Some(primary)
}

fn parse_preferred_languages(env_values: &[Option<&str>]) -> Vec<String> {
    let mut prefs = Vec::new();
    for val in env_values.iter().flatten() {
        for part in val.split(':') {
            if let Some(code) = normalize_lang_code(part) {
                if !prefs.contains(&code) {
                    prefs.push(code);
                }
            }
        }
    }
    prefs
}

fn preferred_languages() -> Vec<String> {
    let language = env::var("LANGUAGE").ok();
    let lc_all = env::var("LC_ALL").ok();
    let lc_messages = env::var("LC_MESSAGES").ok();
    let lang = env::var("LANG").ok();
    parse_preferred_languages(&[
        language.as_deref(),
        lc_all.as_deref(),
        lc_messages.as_deref(),
        lang.as_deref(),
    ])
}

fn is_english_code(code: &str) -> bool {
    code == "en"
}

// ---------------------------------------------------------------------------
// Local video embedded subtitle discovery & extraction (ffprobe + ffmpeg)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ProbeData {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    #[serde(default)]
    format: Option<ProbeFormat>,
}

#[derive(Debug, Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    start_time: Option<String>,
    #[serde(default)]
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    index: usize,
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    start_time: Option<String>,
    #[serde(default)]
    disposition: ProbeDisposition,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct ProbeDisposition {
    #[serde(default)]
    default: i32,
    #[serde(default)]
    forced: i32,
    #[serde(default)]
    comment: i32,
    #[serde(default)]
    descriptions: i32,
    #[serde(default)]
    hearing_impaired: i32,
    #[serde(default)]
    visual_impaired: i32,
    #[serde(default)]
    attached_pic: i32,
    #[serde(default)]
    still_image: i32,
}

impl ProbeStream {
    fn tag_ci(&self, key: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    fn language_code(&self) -> Option<String> {
        self.tag_ci("language").and_then(normalize_lang_code)
    }

    fn title_lower(&self) -> String {
        self.tag_ci("title").unwrap_or("").to_ascii_lowercase()
    }
}

fn is_text_subtitle_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "subrip"
            | "srt"
            | "ass"
            | "ssa"
            | "webvtt"
            | "mov_text"
            | "text"
            | "eia_608"
            | "sami"
            | "microdvd"
            | "subviewer"
            | "subviewer1"
            | "jacosub"
            | "mpl2"
            | "pjs"
            | "realtext"
            | "stl"
            | "vplayer"
            | "hdmv_text_subtitle"
            | "ttml"
            | "arib_caption"
            | "dvb_teletext"
    )
}

fn is_blocked_format_name(format_name: &str) -> bool {
    format_name.split(',').any(|token| {
        matches!(
            token.trim().to_ascii_lowercase().as_str(),
            "hls"
                | "applehttp"
                | "dash"
                | "concat"
                | "sdp"
                | "rtsp"
                | "rtp"
                | "rtmp"
                | "http"
                | "https"
                | "tcp"
                | "udp"
                | "m3u8"
                | "tty"
        )
    })
}

fn parse_probe_seconds(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let val = s.parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

/// Computes the media presentation timeline origin (in microseconds) from `ffprobe` data.
///
/// Prefers the earliest `start_time` among playable audio/video streams (excluding embedded
/// cover art `attached_pic`/`still_image`) so an early subtitle packet cannot skew the media
/// origin, falling back to `format.start_time`. Negative start times (e.g. Opus pre-skip)
/// clamp to `0`.
fn compute_media_origin_us(probe: &ProbeData) -> u64 {
    let mut av_min_secs: Option<f64> = None;

    for stream in &probe.streams {
        let is_av = matches!(stream.codec_type.as_deref(), Some("video" | "audio"));
        if !is_av || stream.disposition.attached_pic != 0 || stream.disposition.still_image != 0 {
            continue;
        }
        if let Some(secs) = parse_probe_seconds(stream.start_time.as_deref()) {
            av_min_secs = Some(match av_min_secs {
                Some(cur) => cur.min(secs),
                None => secs,
            });
        }
    }

    let origin_secs = av_min_secs.or_else(|| {
        probe
            .format
            .as_ref()
            .and_then(|fmt| parse_probe_seconds(fmt.start_time.as_deref()))
    });

    match origin_secs {
        Some(secs) if secs > 0.0 => (secs * 1_000_000.0).round().max(0.0) as u64,
        _ => 0,
    }
}

fn title_looks_forced_or_signs(title_lower: &str) -> bool {
    title_lower.contains("forced")
        || title_lower.contains("signs")
        || title_lower.contains("songs only")
}

fn title_looks_commentary(title_lower: &str) -> bool {
    title_lower.contains("commentary") || title_lower.contains("director")
}

fn title_looks_sdh(title_lower: &str) -> bool {
    title_lower.contains("sdh")
        || title_lower.contains("hearing impaired")
        || title_lower.contains("closed caption")
        || title_lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "cc")
}

/// Computes a comparable priority tuple (higher is better) for subtitle stream or sidecar ranking.
///
/// Priority order:
/// 1. Non-commentary / non-description tracks over commentary tracks.
/// 2. Full dialogue tracks over forced / signs-only tracks.
/// 3. Language & container `default`:
///    - Explicit match to user's preferred locale languages (in preference order)
///    - Container `default=1` track (when user's preferred language is absent)
///    - English fallback (when neither user locale nor container `default` matched)
///    - Any remaining track
/// 4. Container `default=1` tie-breaker within the same language tier.
/// 5. Standard dialogue over SDH / hearing-impaired tie-breaker.
/// 6. Earlier stream index.
fn subtitle_rank_key(
    lang: Option<&str>,
    is_default: bool,
    is_forced: bool,
    is_comment: bool,
    is_sdh: bool,
    preferred_langs: &[String],
    order_index: usize,
) -> (u8, u8, u8, usize, u8, u8, Reverse<usize>) {
    let not_comment = u8::from(!is_comment);
    let not_forced = u8::from(!is_forced);

    let (lang_tier, lang_pref_rank) = if let Some(code) = lang {
        if let Some(pos) = preferred_langs.iter().position(|p| p == code) {
            (3u8, usize::MAX - pos)
        } else if is_default {
            (2u8, 0)
        } else if is_english_code(code) {
            (1u8, 0)
        } else {
            (0u8, 0)
        }
    } else if is_default {
        (2u8, 0)
    } else {
        (0u8, 0)
    };

    let default_tie = u8::from(is_default);
    let not_sdh = u8::from(!is_sdh);

    (
        not_comment,
        not_forced,
        lang_tier,
        lang_pref_rank,
        default_tie,
        not_sdh,
        Reverse(order_index),
    )
}

fn rank_subtitle_streams<'a>(
    streams: &'a [ProbeStream],
    preferred_langs: &[String],
) -> Vec<&'a ProbeStream> {
    let mut ranked: Vec<_> = streams
        .iter()
        .filter(|s| {
            s.codec_type.as_deref() == Some("subtitle")
                && s.codec_name.as_deref().is_some_and(is_text_subtitle_codec)
        })
        .map(|s| {
            let lang = s.language_code();
            let title = s.title_lower();
            let is_default = s.disposition.default != 0;
            let is_forced = s.disposition.forced != 0 || title_looks_forced_or_signs(&title);
            let is_comment = s.disposition.comment != 0
                || s.disposition.descriptions != 0
                || s.disposition.visual_impaired != 0
                || title_looks_commentary(&title);
            let is_sdh = s.disposition.hearing_impaired != 0 || title_looks_sdh(&title);
            let key = subtitle_rank_key(
                lang.as_deref(),
                is_default,
                is_forced,
                is_comment,
                is_sdh,
                preferred_langs,
                s.index,
            );
            (s, key)
        })
        .collect();

    ranked.sort_by_key(|(_, rank)| Reverse(*rank));
    ranked.into_iter().map(|(s, _)| s).collect()
}

fn ffmpeg_file_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("file:");
    arg.push(path.as_os_str());
    arg
}

fn probe_local_media(path: &Path, cancelled: &AtomicBool) -> Option<ProbeData> {
    if is_cancelled(cancelled) {
        return None;
    }

    let mut cmd = Command::new("ffprobe");
    cmd.arg("-v")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file")
        .arg("-probesize")
        .arg("5000000")
        .arg("-analyzeduration")
        .arg("5000000")
        .arg("-print_format")
        .arg("json")
        .arg("-show_format")
        .arg("-show_streams")
        .arg("-i")
        .arg(ffmpeg_file_arg(path));

    let out = run_output(&mut cmd, cancelled, FFPROBE_TIMEOUT, FFPROBE_MAX_BYTES)?;
    let probe: ProbeData = serde_json::from_slice(&out).ok()?;

    if let Some(fmt_name) = probe.format.as_ref().and_then(|f| f.format_name.as_deref()) {
        if is_blocked_format_name(fmt_name) {
            return None;
        }
    }

    Some(probe)
}

fn extract_embedded_stream(
    path: &Path,
    stream: &ProbeStream,
    origin_us: u64,
    cancelled: &AtomicBool,
) -> Option<Vec<Cue>> {
    if is_cancelled(cancelled) {
        return None;
    }

    let codec_lower = stream
        .codec_name
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let use_ass = matches!(codec_lower.as_str(), "ass" | "ssa") && origin_us < MAX_ASS_ORIGIN_US;
    let out_fmt = if use_ass { "ass" } else { "webvtt" };
    let map_spec = format!("0:{}", stream.index);

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-nostdin")
        .arg("-v")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file")
        .arg("-copyts")
        .arg("-i")
        .arg(ffmpeg_file_arg(path))
        .arg("-map")
        .arg(&map_spec)
        .arg("-vn")
        .arg("-an")
        .arg("-dn")
        .arg("-f")
        .arg(out_fmt)
        .arg("pipe:1");

    let raw = run_output(&mut cmd, cancelled, FFMPEG_TIMEOUT, MAX_SUBTITLE_BYTES)?;
    let text = String::from_utf8_lossy(&raw);
    let parsed = if use_ass {
        parse_ass(&text)
    } else {
        parse_webvtt(&text)
    };
    let rebased = rebase_cues(parsed, origin_us);
    let normalized = normalize_cues(rebased);
    (!normalized.is_empty()).then_some(normalized)
}

fn preferred_languages_with_override(override_lang: Option<&str>) -> Vec<String> {
    let mut prefs = preferred_languages();
    if let Some(code) = override_lang.and_then(normalize_lang_code) {
        prefs.retain(|p| p != &code);
        prefs.insert(0, code);
    }
    prefs
}

fn stream_caption_option(stream: &ProbeStream, idx: usize) -> CaptionOption {
    let raw_lang = stream.tag_ci("language").map(str::trim).filter(|s| !s.is_empty());
    let badge = format_caption_badge(raw_lang, idx);
    let title = stream.tag_ci("title").map(str::trim).filter(|s| !s.is_empty());
    let label = match (raw_lang, title) {
        (Some(l), Some(t)) => format!("{} · {}", l.to_ascii_uppercase(), t),
        (Some(l), None) => l.to_ascii_uppercase(),
        (None, Some(t)) => t.to_owned(),
        (None, None) => format!("Track {}", idx + 1),
    };
    CaptionOption {
        source: SubtitleSourceHint::EmbeddedStream {
            ff_index: stream.index,
            lang: stream.language_code(),
        },
        badge,
        label,
    }
}

fn collect_local_sidecar_candidates(
    video_path: &Path,
    preferred_langs: &[String],
    cancelled: &AtomicBool,
) -> Vec<(PathBuf, SubtitleFormat, Option<String>)> {
    let Some(parent) = video_path.parent() else {
        return Vec::new();
    };
    let Some(video_stem_lower) = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|s| !s.is_empty())
    else {
        return Vec::new();
    };

    let Ok(read_dir) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();

    for (idx, entry) in read_dir.take(MAX_SIDECAR_DIR_ENTRIES).enumerate() {
        if is_cancelled(cancelled) {
            return Vec::new();
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(fmt) = sidecar_format_from_ext(ext) else {
            continue;
        };
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let stem_lower = stem.to_ascii_lowercase();

        let qualifier = if stem_lower == video_stem_lower {
            ""
        } else if let Some(rest) = stem_lower.strip_prefix(&video_stem_lower) {
            match rest.strip_prefix('.') {
                Some(q) => q,
                None => continue,
            }
        } else {
            continue;
        };

        let mut lang: Option<String> = None;
        let mut is_default = qualifier.is_empty();
        let mut is_forced = false;
        let mut is_comment = false;
        let mut is_sdh = false;

        for token in qualifier.split('.').filter(|t| !t.is_empty()) {
            match token {
                "default" => is_default = true,
                "forced" | "signs" => is_forced = true,
                "sdh" | "cc" | "hi" => is_sdh = true,
                "comment" | "commentary" => is_comment = true,
                other => {
                    if lang.is_none() {
                        lang = normalize_lang_code(other);
                    }
                }
            }
        }

        let key = subtitle_rank_key(
            lang.as_deref(),
            is_default,
            is_forced,
            is_comment,
            is_sdh,
            preferred_langs,
            idx,
        );
        candidates.push((path, fmt, lang, key));
    }

    candidates.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.1.cmp(&a.1)));
    candidates
        .into_iter()
        .map(|(path, fmt, lang, _)| (path, fmt, lang))
        .collect()
}

fn build_local_options(
    ranked_streams: &[&ProbeStream],
    sidecars: &[(PathBuf, SubtitleFormat, Option<String>)],
) -> Vec<CaptionOption> {
    let mut options = Vec::with_capacity(ranked_streams.len() + sidecars.len());
    for (idx, stream) in ranked_streams.iter().enumerate() {
        options.push(stream_caption_option(stream, idx));
    }
    for (path, _, lang) in sidecars {
        let idx = options.len();
        let badge = format_caption_badge(lang.as_deref(), idx);
        let label = match lang.as_deref() {
            Some(l) => format!("{} (Sidecar)", l.to_ascii_uppercase()),
            None => path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Sidecar")
                .to_owned(),
        };
        options.push(CaptionOption {
            source: SubtitleSourceHint::ExternalFile(path.clone()),
            badge,
            label,
        });
    }
    deduplicate_caption_badges(&mut options);
    options
}

fn discover_local_options(
    path: &Path,
    preferred_langs: &[String],
    cancelled: &AtomicBool,
) -> Vec<CaptionOption> {
    if is_cancelled(cancelled) || !path.is_absolute() {
        return Vec::new();
    }
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    let probe = probe_local_media(path, cancelled);
    let ranked_streams = probe
        .as_ref()
        .map(|p| rank_subtitle_streams(&p.streams, preferred_langs))
        .unwrap_or_default();
    let sidecars = collect_local_sidecar_candidates(path, preferred_langs, cancelled);
    build_local_options(&ranked_streams, &sidecars)
}

fn load_local_video_with_options(
    path: &Path,
    explicit_ff_index: Option<usize>,
    override_lang: Option<&str>,
    cancelled: &AtomicBool,
) -> LoadedSubtitles {
    if is_cancelled(cancelled) || (explicit_ff_index.is_none() && !is_local_video_path(path)) {
        return LoadedSubtitles::default();
    }

    // Must be a regular file (never FIFOs, devices, sockets, or directories).
    let Ok(meta) = fs::metadata(path) else {
        return LoadedSubtitles::default();
    };
    if !meta.is_file() {
        return LoadedSubtitles::default();
    }

    let preferred_langs = preferred_languages_with_override(override_lang);
    let probe = probe_local_media(path, cancelled);
    let duration_us = probe
        .as_ref()
        .and_then(|p| p.format.as_ref())
        .and_then(|f| parse_probe_seconds(f.duration.as_deref()))
        .filter(|&secs| secs > 0.0 && secs <= (MAX_YOUTUBE_DURATION_US / 1_000_000) as f64)
        .map(|secs| (secs * 1_000_000.0).round() as u64);
    let ranked_streams = probe
        .as_ref()
        .map(|p| rank_subtitle_streams(&p.streams, &preferred_langs))
        .unwrap_or_default();
    let sidecars = collect_local_sidecar_candidates(path, &preferred_langs, cancelled);
    let options = build_local_options(&ranked_streams, &sidecars);

    if let Some(probe_ref) = &probe {
        let origin_us = compute_media_origin_us(probe_ref);
        if let Some(ff_index) = explicit_ff_index {
            if let Some(stream) = probe_ref.streams.iter().find(|s| {
                s.index == ff_index
                    && s.codec_type.as_deref() == Some("subtitle")
                    && s.codec_name.as_deref().is_some_and(is_text_subtitle_codec)
            }) {
                if let Some(cues) = extract_embedded_stream(path, stream, origin_us, cancelled) {
                    return LoadedSubtitles {
                        cues: Some(cues),
                        options,
                        active_source: Some(SubtitleSourceHint::EmbeddedStream {
                            ff_index: stream.index,
                            lang: stream.language_code(),
                        }),
                        duration_us,
                        matched_video: true,
                    };
                }
            }
        }

        for stream in ranked_streams.into_iter().take(MAX_STREAM_FALLBACKS) {
            if is_cancelled(cancelled) {
                return LoadedSubtitles::default();
            }
            if let Some(cues) = extract_embedded_stream(path, stream, origin_us, cancelled) {
                return LoadedSubtitles {
                    cues: Some(cues),
                    options,
                    active_source: Some(SubtitleSourceHint::EmbeddedStream {
                        ff_index: stream.index,
                        lang: stream.language_code(),
                    }),
                    duration_us,
                    matched_video: true,
                };
            }
        }
    }

    if is_cancelled(cancelled) {
        return LoadedSubtitles::default();
    }

    for (sub_path, fmt, _) in sidecars.into_iter().take(MAX_STREAM_FALLBACKS) {
        if is_cancelled(cancelled) {
            return LoadedSubtitles::default();
        }
        let Some(bytes) = read_bounded_regular_file(&sub_path, MAX_SUBTITLE_BYTES) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let cues = normalize_cues(parse_by_format(fmt, &text));
        if !cues.is_empty() {
            return LoadedSubtitles {
                cues: Some(cues),
                options,
                active_source: Some(SubtitleSourceHint::ExternalFile(sub_path)),
                duration_us,
                matched_video: true,
            };
        }
    }

    LoadedSubtitles {
        cues: None,
        options,
        active_source: None,
        duration_us,
        matched_video: true,
    }
}

fn load_external_subtitle_file(sub_path: &Path, cancelled: &AtomicBool) -> Option<Vec<Cue>> {
    if is_cancelled(cancelled) || !sub_path.is_absolute() {
        return None;
    }
    let meta = fs::metadata(sub_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SUBTITLE_BYTES as u64 {
        return None;
    }

    if let Some(ext) = sub_path.extension().and_then(|e| e.to_str()) {
        if let Some(fmt) = sidecar_format_from_ext(ext) {
            let file = File::open(sub_path).ok()?;
            let mut buf = Vec::with_capacity(meta.len().min(MAX_SUBTITLE_BYTES as u64) as usize);
            file.take((MAX_SUBTITLE_BYTES as u64).saturating_add(1))
                .read_to_end(&mut buf)
                .ok()?;
            if buf.len() > MAX_SUBTITLE_BYTES {
                return None;
            }
            let text = String::from_utf8_lossy(&buf);
            let cues = normalize_cues(parse_by_format(fmt, &text));
            return (!cues.is_empty()).then_some(cues);
        }
    }

    // Fallback for other local text subtitle formats supported by ffmpeg (e.g. .smi, .sbv, .ttml).
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-nostdin")
        .arg("-v")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file")
        .arg("-i")
        .arg(ffmpeg_file_arg(sub_path))
        .arg("-vn")
        .arg("-an")
        .arg("-dn")
        .arg("-f")
        .arg("webvtt")
        .arg("pipe:1");
    let raw = run_output(&mut cmd, cancelled, FFMPEG_TIMEOUT, MAX_SUBTITLE_BYTES)?;
    let cues = normalize_cues(parse_webvtt(&String::from_utf8_lossy(&raw)));
    (!cues.is_empty()).then_some(cues)
}

// ---------------------------------------------------------------------------
// Local matching-stem sidecar fallback (.vtt/.srt/.ass/.ssa; never .lrc)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SubtitleFormat {
    Ass = 1,
    Srt = 2,
    Vtt = 3,
    Json3 = 4,
}

fn sidecar_format_from_ext(ext: &str) -> Option<SubtitleFormat> {
    match ext.to_ascii_lowercase().as_str() {
        "vtt" => Some(SubtitleFormat::Vtt),
        "srt" => Some(SubtitleFormat::Srt),
        "ass" | "ssa" => Some(SubtitleFormat::Ass),
        _ => None,
    }
}

fn parse_by_format(format: SubtitleFormat, text: &str) -> Vec<Cue> {
    match format {
        SubtitleFormat::Json3 => parse_json3(text),
        SubtitleFormat::Vtt => parse_webvtt(text),
        SubtitleFormat::Srt => parse_srt(text),
        SubtitleFormat::Ass => parse_ass(text),
    }
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return None;
    }

    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes as u64) as usize);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

#[cfg(test)]
fn load_local_sidecar(
    video_path: &Path,
    preferred_langs: &[String],
    cancelled: &AtomicBool,
) -> Option<Vec<Cue>> {
    for (path, fmt, _) in collect_local_sidecar_candidates(video_path, preferred_langs, cancelled)
        .into_iter()
        .take(MAX_STREAM_FALLBACKS)
    {
        if is_cancelled(cancelled) {
            return None;
        }
        let Some(bytes) = read_bounded_regular_file(&path, MAX_SUBTITLE_BYTES) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let cues = normalize_cues(parse_by_format(fmt, &text));
        if !cues.is_empty() {
            return Some(cues);
        }
    }

    None
}

// ---------------------------------------------------------------------------
// YouTube video ID resolution (yt-dlp search) & yt-dlp caption extraction
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct YtSearchCacheEntry {
    norm_title: String,
    norm_artist: String,
    length_us: Option<u64>,
    video_id: Option<String>,
}

fn yt_search_cache() -> &'static Mutex<VecDeque<YtSearchCacheEntry>> {
    static CACHE: OnceLock<Mutex<VecDeque<YtSearchCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[cfg(test)]
fn clear_yt_search_cache() {
    if let Ok(mut cache) = yt_search_cache().lock() {
        cache.clear();
    }
}

#[cfg(test)]
pub(crate) struct TestYtdlpGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
fn test_ytdlp_state() -> &'static Mutex<(Option<OsString>, Option<Vec<String>>)> {
    static STATE: OnceLock<Mutex<(Option<OsString>, Option<Vec<String>>)>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new((None, None)))
}

#[cfg(test)]
fn test_ytdlp_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(test)]
pub(crate) fn with_test_ytdlp(
    bin: impl Into<OsString>,
    preferred_langs: Option<Vec<String>>,
) -> TestYtdlpGuard {
    let lock = test_ytdlp_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    clear_yt_search_cache();
    let mut state = test_ytdlp_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *state = (Some(bin.into()), preferred_langs);
    TestYtdlpGuard { _lock: lock }
}

#[cfg(test)]
impl Drop for TestYtdlpGuard {
    fn drop(&mut self) {
        let mut state = test_ytdlp_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *state = (None, None);
        clear_yt_search_cache();
    }
}

fn youtube_preferred_languages() -> Vec<String> {
    #[cfg(test)]
    if let Ok(state) = test_ytdlp_state().lock() {
        if let Some(langs) = &state.1 {
            return langs.clone();
        }
    }
    preferred_languages()
}

fn youtube_preferred_languages_with_override(
    base: &[String],
    override_lang: Option<&str>,
) -> Vec<String> {
    let mut prefs = base.to_vec();
    if let Some(code) = override_lang.and_then(normalize_lang_code) {
        prefs.retain(|p| p != &code);
        prefs.insert(0, code);
    }
    prefs
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn strip_youtube_title_suffix(raw: &str) -> &str {
    let mut trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('(') {
        if let Some((digits, rest)) = after_open.split_once(") ") {
            if !digits.is_empty() && digits.len() <= 4 && digits.bytes().all(|b| b.is_ascii_digit()) {
                let candidate = rest.trim();
                if !candidate.is_empty() {
                    trimmed = candidate;
                }
            }
        }
    }
    for suffix in [" - YouTube", " – YouTube", " — YouTube"] {
        if let Some(rest) = trimmed.strip_suffix(suffix) {
            let clean = rest.trim();
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    trimmed
}

fn normalize_match_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if matches!(ch, '\'' | '\u{2019}' | '\u{2018}' | '`') {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn normalize_channel_text(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('@');
    let without_topic = trimmed
        .strip_suffix(" - Topic")
        .or_else(|| trimmed.strip_suffix(" - topic"))
        .unwrap_or(trimmed);
    normalize_match_text(without_topic)
}

fn parse_youtube_duration_text_us(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains(':') {
        let secs = trimmed.parse::<u64>().ok()?;
        return secs.checked_mul(1_000_000);
    }
    parse_vtt_or_srt_ts(trimmed)
}

#[derive(Debug, Deserialize)]
struct YtdlpSearchEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    uploader_id: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    duration_string: Option<String>,
    #[serde(default)]
    is_live: Option<bool>,
    #[serde(default)]
    live_status: Option<String>,
}

struct SearchVideoCandidate {
    video_id: String,
    title: String,
    channels: Vec<String>,
    duration_us: u64,
}

fn is_disallowed_live_status(is_live: Option<bool>, live_status: Option<&str>) -> bool {
    is_live == Some(true) || matches!(live_status, Some("is_live" | "is_upcoming"))
}

fn parse_ytdlp_search_entry_value(val: &Value) -> Option<SearchVideoCandidate> {
    let entry: YtdlpSearchEntry = serde_json::from_value(val.clone()).ok()?;
    let video_id = entry.id?.trim().to_owned();
    if !is_valid_youtube_id(&video_id) {
        return None;
    }
    if is_disallowed_live_status(entry.is_live, entry.live_status.as_deref()) {
        return None;
    }

    let max_secs = (MAX_YOUTUBE_DURATION_US / 1_000_000) as f64;
    let duration_us = entry
        .duration
        .filter(|d| d.is_finite() && *d > 0.0 && *d <= max_secs)
        .map(|d| (d * 1_000_000.0).round() as u64)
        .or_else(|| {
            entry
                .duration_string
                .as_deref()
                .and_then(parse_youtube_duration_text_us)
        })
        .filter(|&d| d > 0 && d <= MAX_YOUTUBE_DURATION_US)?;

    let title = entry.title?.trim().to_owned();
    if title.is_empty() {
        return None;
    }

    let mut channels = Vec::new();
    for raw in [entry.channel, entry.uploader, entry.uploader_id]
        .into_iter()
        .flatten()
    {
        let cleaned = raw.trim();
        if !cleaned.is_empty() && !channels.iter().any(|c| c == cleaned) {
            channels.push(cleaned.to_owned());
        }
    }
    if channels.is_empty() {
        return None;
    }

    Some(SearchVideoCandidate {
        video_id,
        title,
        channels,
        duration_us,
    })
}

fn parse_ytdlp_search_output(raw: &[u8]) -> Vec<SearchVideoCandidate> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();

    for line in text.lines() {
        if out.len() >= MAX_YOUTUBE_SEARCH_CANDIDATES {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(entries) = val.get("entries").and_then(Value::as_array) {
            for item in entries {
                if out.len() >= MAX_YOUTUBE_SEARCH_CANDIDATES {
                    break;
                }
                if let Some(cand) = parse_ytdlp_search_entry_value(item) {
                    out.push(cand);
                }
            }
        } else if let Some(cand) = parse_ytdlp_search_entry_value(&val) {
            out.push(cand);
        }
    }

    out
}

fn match_youtube_search_candidates(
    candidates: &[SearchVideoCandidate],
    title: &str,
    artist: &str,
    length_us: Option<u64>,
) -> Option<String> {
    let clean_title = strip_youtube_title_suffix(title);
    let norm_title = normalize_match_text(clean_title);
    let norm_artist = normalize_channel_text(artist);
    if norm_title.is_empty() || norm_artist.is_empty() {
        return None;
    }

    let mut best: Option<((u8, Reverse<u64>, Reverse<usize>), String)> = None;
    for (idx, cand) in candidates.iter().enumerate() {
        if !cand
            .channels
            .iter()
            .any(|ch| normalize_channel_text(ch) == norm_artist)
        {
            continue;
        }

        let dur_diff = match length_us {
            Some(target_us) => {
                let diff = cand.duration_us.abs_diff(target_us);
                if diff > YOUTUBE_SEARCH_DURATION_TOLERANCE_US {
                    continue;
                }
                diff
            }
            None => 0,
        };

        let cand_title = normalize_match_text(&cand.title);
        let title_tier = if cand_title == norm_title {
            2u8
        } else if length_us.is_some() {
            let shorter = cand_title.len().min(norm_title.len());
            let longer = cand_title.len().max(norm_title.len());
            if shorter >= 12
                && shorter * 4 >= longer * 3
                && (cand_title.contains(&norm_title) || norm_title.contains(&cand_title))
            {
                1u8
            } else {
                continue;
            }
        } else {
            continue;
        };

        let score = (title_tier, Reverse(dur_diff), Reverse(idx));
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, cand.video_id.clone()));
        }
    }

    best.map(|(_, id)| id)
}

fn sanitize_ytdlp_search_query(title: &str, artist: &str) -> Option<String> {
    let clean_title = normalize_inline_whitespace(title);
    let clean_artist = normalize_inline_whitespace(artist);
    if clean_title.is_empty() || clean_artist.is_empty() {
        return None;
    }
    Some(format!(
        "ytsearch{YOUTUBE_SEARCH_LIMIT}:{clean_title} {clean_artist}"
    ))
}

fn search_youtube_video_id(
    title: &str,
    artist: &str,
    length_us: Option<u64>,
    cancelled: &AtomicBool,
) -> Option<Option<String>> {
    if is_cancelled(cancelled) {
        return None;
    }
    let search_target = sanitize_ytdlp_search_query(title, artist)?;
    let playlist_end = YOUTUBE_SEARCH_LIMIT.to_string();
    let mut cmd = ytdlp_command();
    cmd.args([
        "--simulate",
        "--flat-playlist",
        "--playlist-end",
        &playlist_end,
        "--print",
        "%(.{id,title,channel,uploader,uploader_id,duration,duration_string,is_live,live_status})j",
        "--",
        &search_target,
    ]);
    let raw = run_ytdlp(
        &mut cmd,
        cancelled,
        YTDLP_SEARCH_TIMEOUT,
        YTDLP_MAX_SEARCH_BYTES,
    )?;
    let candidates = parse_ytdlp_search_output(&raw);
    Some(match_youtube_search_candidates(
        &candidates,
        title,
        artist,
        length_us,
    ))
}

/// Resolves a YouTube 11-char video ID either directly from `info.url` (`xesam:url`) or,
/// when a web browser omits `xesam:url` (like Brave / Chromium on Linux), by strictly
/// matching `(title, channel, duration)` against `yt-dlp` YouTube search results.
fn resolve_youtube_video_id(info: &MediaInfo, cancelled: &AtomicBool) -> Option<String> {
    if is_cancelled(cancelled) {
        return None;
    }

    let url = info.url.trim();
    if let Some(video_id) = extract_youtube_video_id(url) {
        return Some(video_id);
    }

    if !url.is_empty()
        || !info.is_browser
        || info.local_path().is_some()
        || !info.album.trim().is_empty()
    {
        return None;
    }

    let title = strip_youtube_title_suffix(&info.title);
    let artist = info.artist.trim();
    if title.is_empty()
        || title.len() > 512
        || artist.is_empty()
        || artist.len() > 256
        || info.length_us.is_some_and(|len| len > MAX_YOUTUBE_DURATION_US)
    {
        return None;
    }

    let norm_title = normalize_match_text(title);
    let norm_artist = normalize_channel_text(artist);
    if norm_title.is_empty() || norm_artist.is_empty() {
        return None;
    }
    // A channel can publish different cuts with the same title. A duration
    // reported after the first lookup must also trigger a fresh match.
    if let Ok(cache) = yt_search_cache().lock() {
        if let Some(hit) = cache.iter().find(|e| {
            e.norm_title == norm_title
                && e.norm_artist == norm_artist
                && e.length_us == info.length_us
        }) {
            return hit.video_id.clone();
        }
    }

    let matched = search_youtube_video_id(title, artist, info.length_us, cancelled)?;

    if matched.is_some() || info.length_us.is_some() {
        if let Ok(mut cache) = yt_search_cache().lock() {
            if cache.len() >= 16 {
                cache.pop_front();
            }
            cache.push_back(YtSearchCacheEntry {
                norm_title,
                norm_artist,
                length_us: info.length_us,
                video_id: matched.clone(),
            });
        }
    }

    matched
}

fn query_param_eq(query: &str, key: &str, expected: &str) -> bool {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .any(|(k, v)| k == key && v.eq_ignore_ascii_case(expected))
}

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn create(prefix: &str) -> Option<Self> {
        let base = env::temp_dir();
        let pid = std::process::id();
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for attempt in 0..16u64 {
            let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}-{pid}-{now_ns}-{seq}-{attempt}"));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => return Some(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

type YoutubeTracks = HashMap<String, Vec<Value>>;

#[derive(Deserialize)]
struct YoutubeCaptionInfo {
    id: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    is_live: Option<bool>,
    #[serde(default)]
    live_status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    subtitles: YoutubeTracks,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    automatic_captions: YoutubeTracks,
    #[serde(default)]
    http_headers: Option<Value>,
}

struct YoutubeTrack<'a> {
    entry: &'a Value,
    url: &'a str,
    extension: &'a str,
    format: SubtitleFormat,
    lang: Option<String>,
}

fn ytdlp_program() -> OsString {
    #[cfg(test)]
    if let Ok(state) = test_ytdlp_state().lock() {
        if let Some(bin) = &state.0 {
            return bin.clone();
        }
    }
    OsString::from("yt-dlp")
}

fn ytdlp_command() -> Command {
    let mut cmd = Command::new(ytdlp_program());
    // Debian ships QuickJS as qjs. Keep yt-dlp's default Deno support on Arch.
    if Path::new("/usr/bin/qjs").is_file() {
        cmd.args(["--js-runtimes", "quickjs:/usr/bin/qjs"]);
    }
    cmd.args([
        "--ignore-config",
        "--no-playlist",
        "--skip-download",
        "--ignore-no-formats-error",
        "--no-progress",
        "--quiet",
        "--no-cache-dir",
        "--no-cookies",
        "--no-cookies-from-browser",
        "--socket-timeout",
        "5",
        "--retries",
        "1",
        "--extractor-retries",
        "1",
    ]);
    cmd
}

fn run_ytdlp(
    cmd: &mut Command,
    cancelled: &AtomicBool,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if env::var("JAMEWI_YTDLP_DEBUG").as_deref() != Ok("1") {
        return run_output(cmd, cancelled, timeout, max_bytes);
    }

    cmd.stderr(Stdio::inherit());
    let output = run_with_stdout(cmd, cancelled, timeout, max_bytes);
    if output.is_none() && !is_cancelled(cancelled) {
        eprintln!("JAMeWi: yt-dlp failed or timed out. Check that it is installed and on PATH.");
    }
    output
}

fn probe_youtube_captions(video_id: &str, cancelled: &AtomicBool) -> Option<YoutubeCaptionInfo> {
    if is_cancelled(cancelled) || !is_valid_youtube_id(video_id) {
        return None;
    }
    let mut cmd = ytdlp_command();
    let canonical_url = format!("https://www.youtube.com/watch?v={video_id}");
    let max_seconds = MAX_YOUTUBE_DURATION_US / 1_000_000;
    let filter = format!("!is_live & live_status!=?is_upcoming & duration<=?{max_seconds}");
    cmd.args([
        "--simulate",
        "--extractor-args",
        "youtube:skip=hls,dash,translated_subs",
        "--match-filter",
        &filter,
        "--print",
        "%(.{id,duration,is_live,live_status,subtitles,automatic_captions,http_headers})j",
        "--",
        &canonical_url,
    ]);
    let output = run_ytdlp(
        &mut cmd,
        cancelled,
        YTDLP_PROBE_TIMEOUT,
        YTDLP_MAX_METADATA_BYTES,
    )?;
    let info: YoutubeCaptionInfo = serde_json::from_slice(&output).ok()?;
    if info.id != video_id
        || is_disallowed_live_status(info.is_live, info.live_status.as_deref())
        || info
            .duration
            .is_some_and(|d| !d.is_finite() || d <= 0.0 || d > max_seconds as f64)
    {
        return None;
    }
    Some(info)
}

fn parse_ytdlp_caption_format(
    entry: &Value,
    automatic: bool,
    skip_dubbed: bool,
) -> Option<(&str, &str, SubtitleFormat)> {
    let extension = entry["ext"].as_str()?;
    let format = match extension {
        "json3" => SubtitleFormat::Json3,
        "vtt" => SubtitleFormat::Vtt,
        "srt" => SubtitleFormat::Srt,
        _ => return None,
    };
    let url = entry["url"].as_str()?;
    let parts = parse_http_url(url)?;
    if !parts.scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    // yt-dlp can list translations and automatically dubbed tracks alongside the original ASR,
    // even with translated_subs skipped. An original can also lack an "-orig" alias.
    if automatic && parts.query.split('&').any(|p| p.starts_with("tlang=")) {
        return None;
    }
    if automatic && skip_dubbed && query_param_eq(parts.query, "variant", "timing-optimized") {
        return None;
    }
    Some((url, extension, format))
}

fn has_non_dubbed_ytdlp_asr(tracks: &YoutubeTracks) -> bool {
    tracks.values().any(|formats| {
        formats
            .iter()
            .any(|entry| parse_ytdlp_caption_format(entry, true, true).is_some())
    })
}

fn ranked_youtube_tracks<'a>(
    tracks: &'a YoutubeTracks,
    preferred_langs: &[String],
    override_lang: Option<&str>,
    automatic: bool,
) -> Vec<YoutubeTrack<'a>> {
    let skip_dubbed = automatic && has_non_dubbed_ytdlp_asr(tracks);
    let mut candidates = Vec::new();
    for (tag, formats) in tracks {
        let lang = normalize_lang_code(tag);
        let matches_override = override_lang.is_some() && lang.as_deref() == override_lang;
        let preference = subtitle_rank_key(
            lang.as_deref(),
            false,
            false,
            false,
            false,
            preferred_langs,
            0,
        );
        let original = tag.ends_with("-orig");
        let best_format = formats
            .iter()
            .filter_map(|entry| {
                let (url, extension, format) =
                    parse_ytdlp_caption_format(entry, automatic, skip_dubbed)?;
                Some(YoutubeTrack {
                    entry,
                    url,
                    extension,
                    format,
                    lang: lang.clone(),
                })
            })
            .max_by_key(|track| track.format);
        if let Some(track) = best_format {
            candidates.push((matches_override, original, preference, tag.as_str(), track));
        }
    }

    if automatic {
        candidates.sort_unstable_by_key(|(matches_override, original, preference, tag, _)| {
            (
                Reverse(*matches_override),
                Reverse(*original),
                Reverse(*preference),
                *tag,
            )
        });
    } else {
        candidates.sort_unstable_by_key(|(matches_override, original, preference, tag, _)| {
            (
                Reverse(*matches_override),
                Reverse(*preference),
                Reverse(*original),
                *tag,
            )
        });
    }

    let mut urls = HashSet::new();
    candidates
        .into_iter()
        .map(|(_, _, _, _, track)| track)
        .filter(|track| urls.insert(track.url))
        .take(MAX_YOUTUBE_TRACKS_PER_SOURCE)
        .collect()
}

fn sanitized_ytdlp_track_entry(track: &YoutubeTrack<'_>) -> Value {
    let mut obj = Map::new();
    obj.insert(String::from("ext"), json!(track.extension));
    obj.insert(String::from("url"), json!(track.url));
    if let Some(headers) = track.entry.get("http_headers").filter(|v| v.is_object()) {
        obj.insert(String::from("http_headers"), headers.clone());
    }
    Value::Object(obj)
}

fn download_youtube_tracks(
    info: &YoutubeCaptionInfo,
    preferred_langs: &[String],
    override_lang: Option<&str>,
    automatic: bool,
    cancelled: &AtomicBool,
) -> Option<(Vec<Cue>, Option<String>)> {
    if is_cancelled(cancelled) {
        return None;
    }
    let (source, tracks, write_flag) = if automatic {
        (
            "automatic_captions",
            &info.automatic_captions,
            "--write-auto-subs",
        )
    } else {
        ("subtitles", &info.subtitles, "--write-subs")
    };
    let ranked = ranked_youtube_tracks(tracks, preferred_langs, override_lang, automatic);
    if ranked.is_empty() {
        return None;
    }

    // Feed the bounded selection back to yt-dlp inside a private temporary directory so it can
    // download the selected subtitle track(s) without repeating video extraction or persisting metadata.
    let dir = TempDir::create("jamewi-yt-subs")?;
    let manifest = dir.path().join("captions.info.json");
    let tracks_map: Map<_, _> = ranked
        .iter()
        .enumerate()
        .map(|(index, track)| (index.to_string(), json!([sanitized_ytdlp_track_entry(track)])))
        .collect();
    let mut contents = Map::new();
    contents.insert(String::from("id"), json!(info.id));
    contents.insert(String::from("title"), json!(info.id));
    if let Some(headers) = info.http_headers.as_ref().filter(|v| v.is_object()) {
        contents.insert(String::from("http_headers"), headers.clone());
    }
    contents.insert(String::from(source), Value::Object(tracks_map));
    fs::write(&manifest, serde_json::to_vec(&Value::Object(contents)).ok()?).ok()?;

    let mut cmd = ytdlp_command();
    cmd.args(["--ignore-errors", "--max-filesize"])
        .arg(MAX_SUBTITLE_BYTES.to_string())
        .args(["--sub-langs", "all", write_flag])
        .arg("-P")
        .arg(dir.path())
        .args(["-o", "sub.%(ext)s", "--load-info-json"])
        .arg(&manifest);
    // A later track can fail after yt-dlp has already written a usable one.
    // The default .part files keep incomplete downloads out of the scan.
    run_ytdlp(
        &mut cmd,
        cancelled,
        YTDLP_DOWNLOAD_TIMEOUT,
        YTDLP_MAX_DOWNLOAD_STDOUT_BYTES,
    );
    let _ = fs::remove_file(&manifest);

    if is_cancelled(cancelled) {
        return None;
    }

    for (index, track) in ranked.into_iter().enumerate() {
        if is_cancelled(cancelled) {
            return None;
        }
        let path = dir.path().join(format!("sub.{index}.{}", track.extension));
        let Some(bytes) = read_bounded_regular_file(&path, MAX_SUBTITLE_BYTES) else {
            continue;
        };
        let cues = normalize_cues(parse_by_format(
            track.format,
            &String::from_utf8_lossy(&bytes),
        ));
        if !cues.is_empty() {
            return Some((cues, track.lang));
        }
    }
    None
}

fn collect_youtube_options(
    info: &YoutubeCaptionInfo,
    preferred_langs: &[String],
) -> Vec<CaptionOption> {
    let skip_dubbed = has_non_dubbed_ytdlp_asr(&info.automatic_captions);
    let mut by_lang: HashMap<String, (bool, bool)> = HashMap::new();

    for (automatic, tracks) in [(false, &info.subtitles), (true, &info.automatic_captions)] {
        for (tag, formats) in tracks {
            let has_usable = formats
                .iter()
                .any(|entry| parse_ytdlp_caption_format(entry, automatic, skip_dubbed).is_some());
            if !has_usable {
                continue;
            }
            let Some(code) = normalize_lang_code(tag) else {
                continue;
            };
            let is_orig = tag.ends_with("-orig");
            match by_lang.get_mut(&code) {
                Some((existing_auto, existing_orig)) => {
                    if *existing_auto == automatic {
                        *existing_orig |= is_orig;
                    }
                }
                None => {
                    by_lang.insert(code, (automatic, is_orig));
                }
            }
        }
    }

    let mut entries: Vec<(String, bool, bool)> = by_lang
        .into_iter()
        .map(|(code, (automatic, original))| (code, automatic, original))
        .collect();

    entries.sort_by(|(code_a, auto_a, orig_a), (code_b, auto_b, orig_b)| {
        let rank = |code: &str| {
            subtitle_rank_key(Some(code), false, false, false, false, preferred_langs, 0)
        };
        auto_a
            .cmp(auto_b)
            .then_with(|| {
                if *auto_a {
                    orig_b.cmp(orig_a).then_with(|| rank(code_b).cmp(&rank(code_a)))
                } else {
                    rank(code_b).cmp(&rank(code_a)).then_with(|| orig_b.cmp(orig_a))
                }
            })
            .then_with(|| code_a.cmp(code_b))
    });

    let mut options: Vec<CaptionOption> = entries
        .into_iter()
        .enumerate()
        .map(|(idx, (code, automatic, _))| {
            let badge = format_caption_badge(Some(&code), idx);
            let label = if automatic {
                format!("{badge} (Auto)")
            } else {
                badge.clone()
            };
            CaptionOption {
                source: SubtitleSourceHint::Language(code),
                badge,
                label,
            }
        })
        .collect();
    deduplicate_caption_badges(&mut options);
    options
}

fn load_youtube_captions_with_options(
    video_id: &str,
    length_us: Option<u64>,
    override_lang: Option<&str>,
    cancelled: &AtomicBool,
) -> LoadedSubtitles {
    if is_cancelled(cancelled) || !is_valid_youtube_id(video_id) {
        return LoadedSubtitles::default();
    }
    if length_us.is_some_and(|len| len > MAX_YOUTUBE_DURATION_US) {
        return LoadedSubtitles {
            matched_video: true,
            ..LoadedSubtitles::default()
        };
    }

    let base_preferred_langs = youtube_preferred_languages();
    let preferred_langs =
        youtube_preferred_languages_with_override(&base_preferred_langs, override_lang);
    let normalized_override = override_lang.and_then(normalize_lang_code);

    let Some(info) = probe_youtube_captions(video_id, cancelled) else {
        return LoadedSubtitles {
            matched_video: !is_cancelled(cancelled),
            ..LoadedSubtitles::default()
        };
    };

    let duration_us = info
        .duration
        .filter(|d| d.is_finite() && *d > 0.0 && *d <= (MAX_YOUTUBE_DURATION_US / 1_000_000) as f64)
        .map(|d| (d * 1_000_000.0).round() as u64);
    let options = collect_youtube_options(&info, &base_preferred_langs);

    let try_auto_first = normalized_override.as_deref().is_some_and(|ov| {
        let has_manual = ranked_youtube_tracks(&info.subtitles, &preferred_langs, Some(ov), false)
            .iter()
            .any(|t| t.lang.as_deref() == Some(ov));
        let has_auto =
            ranked_youtube_tracks(&info.automatic_captions, &preferred_langs, Some(ov), true)
                .iter()
                .any(|t| t.lang.as_deref() == Some(ov));
        !has_manual && has_auto
    });

    let downloaded = if try_auto_first {
        download_youtube_tracks(
            &info,
            &preferred_langs,
            normalized_override.as_deref(),
            true,
            cancelled,
        )
        .or_else(|| {
            download_youtube_tracks(
                &info,
                &preferred_langs,
                normalized_override.as_deref(),
                false,
                cancelled,
            )
        })
    } else {
        download_youtube_tracks(
            &info,
            &preferred_langs,
            normalized_override.as_deref(),
            false,
            cancelled,
        )
        .or_else(|| {
            download_youtube_tracks(
                &info,
                &preferred_langs,
                normalized_override.as_deref(),
                true,
                cancelled,
            )
        })
    };

    if is_cancelled(cancelled) {
        return LoadedSubtitles::default();
    }

    let active_source = downloaded.as_ref().and_then(|(_, lang_code)| {
        lang_code
            .clone()
            .or_else(|| normalized_override.clone())
            .map(SubtitleSourceHint::Language)
            .or_else(|| options.first().map(|o| o.source.clone()))
    });
    LoadedSubtitles {
        cues: downloaded.map(|(c, _)| c),
        options,
        active_source,
        duration_us,
        matched_video: true,
    }
}

// ---------------------------------------------------------------------------
// Cue building, whitespace/entity cleanup, rebasing & normalization
// ---------------------------------------------------------------------------

struct RawSegment {
    start_us: u64,
    end_us: Option<u64>,
    text: String,
}

fn build_cue_from_segments(start_us: u64, end_us: u64, segments: Vec<RawSegment>) -> Option<Cue> {
    if end_us <= start_us || segments.is_empty() {
        return None;
    }

    let mut out = String::new();
    let mut spans: Vec<TimedSpan> = Vec::new();
    let mut pending_space = false;
    let mut has_segment_timing = false;

    for seg in segments {
        let starts_ws = seg.text.chars().next().is_some_and(is_collapsible_ws);
        let ends_ws = seg.text.chars().last().is_some_and(is_collapsible_ws);
        let cleaned = normalize_inline_whitespace(&seg.text);

        if cleaned.is_empty() {
            if !out.is_empty() && (starts_ws || ends_ws) {
                pending_space = true;
            }
            continue;
        }

        if !out.is_empty() && (pending_space || starts_ws) && !out.ends_with(' ') {
            out.push(' ');
        }
        pending_space = ends_ws;

        let byte_start = out.len();
        out.push_str(&cleaned);
        let byte_end = out.len();

        let earliest = spans.last().map_or(start_us, |prev| prev.start_us);
        let from = seg.start_us.clamp(earliest, end_us);
        let until = seg.end_us.unwrap_or(end_us).clamp(from, end_us);
        has_segment_timing |= from > start_us || seg.end_us.is_some();
        if let Some(prev) = spans.last_mut() {
            if from == prev.start_us {
                prev.bytes.end = byte_end;
                prev.end_us = prev.end_us.max(until);
                continue;
            }
            prev.end_us = prev.end_us.min(from);
        }
        spans.push(TimedSpan {
            start_us: from,
            end_us: until,
            bytes: byte_start..byte_end,
        });
    }
    // A JSON3 event may contain several text runs sharing only the line timestamp.
    // Only expose a sweep if the source actually supplied finer timing.
    spans.retain(|s| has_segment_timing && s.start_us < s.end_us);

    let mut cue = Cue {
        start_us,
        end_us,
        text: out,
        spans,
    };
    truncate_cue_text(&mut cue, MAX_CUE_TEXT_BYTES);
    (!cue.text.is_empty()).then_some(cue)
}

fn build_plain_cue(start_us: u64, end_us: u64, raw_text: &str) -> Option<Cue> {
    if end_us <= start_us {
        return None;
    }
    let text = normalize_inline_whitespace(raw_text);
    if text.is_empty() {
        return None;
    }
    let mut cue = Cue {
        start_us,
        end_us,
        text,
        spans: Vec::new(),
    };
    truncate_cue_text(&mut cue, MAX_CUE_TEXT_BYTES);
    (!cue.text.is_empty()).then_some(cue)
}

fn truncate_cue_text(cue: &mut Cue, max_bytes: usize) {
    if cue.text.len() > max_bytes {
        let mut cut = max_bytes;
        while cut > 0 && !cue.text.is_char_boundary(cut) {
            cut -= 1;
        }
        cue.text.truncate(cut);
        let trimmed_len = cue.text.trim_end().len();
        cue.text.truncate(trimmed_len);
    }

    let text_len = cue.text.len();
    cue.spans.retain_mut(|span| {
        if span.bytes.start >= text_len {
            return false;
        }
        let mut end = span.bytes.end.min(text_len);
        while end > span.bytes.start && !cue.text.is_char_boundary(end) {
            end -= 1;
        }
        span.bytes.end = end;
        span.bytes.start < span.bytes.end
            && cue.text.is_char_boundary(span.bytes.start)
            && cue.text.is_char_boundary(span.bytes.end)
    });
}

fn is_collapsible_ws(c: char) -> bool {
    c.is_whitespace() || c == '\u{00A0}' || c == '\u{200B}' || c == '\u{FEFF}'
}

fn normalize_inline_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = true;
    for ch in input.chars() {
        if is_collapsible_ws(ch) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_semi) = input[i + 1..].find(';') {
                if rel_semi > 0 && rel_semi <= 10 {
                    let entity = &input[i + 1..i + 1 + rel_semi];
                    if let Some(decoded) = decode_single_entity(entity) {
                        out.push(decoded);
                        i += rel_semi + 2;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn decode_single_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "lrm" | "rlm" => Some(' '),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                let code = u32::from_str_radix(hex, 16).ok()?;
                char::from_u32(code)
            } else if let Some(dec) = entity.strip_prefix('#') {
                let code = dec.parse::<u32>().ok()?;
                char::from_u32(code)
            } else {
                None
            }
        }
    }
}

/// Strips HTML / WebVTT cue tags (`<i>`, `</c>`, `<c.color>`, `<v Speaker>`, `<font ...>`)
/// and leaked ASS override blocks (`{\an8}`), while preserving ordinary `<` text like `a < b`.
fn strip_markup_and_ass_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if ch == '<' {
            if let Some(end_rel) = input[idx + 1..].find('>') {
                let inner = &input[idx + 1..idx + 1 + end_rel];
                if let Some(is_break) = classify_subtitle_tag(inner) {
                    if is_break {
                        out.push(' ');
                    }
                    let target = idx + 1 + end_rel;
                    while let Some(&(next_idx, _)) = chars.peek() {
                        if next_idx <= target {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    continue;
                }
            }
        } else if ch == '{' && input[idx + 1..].starts_with('\\') {
            if let Some(end_rel) = input[idx + 1..].find('}') {
                let target = idx + 1 + end_rel;
                while let Some(&(next_idx, _)) = chars.peek() {
                    if next_idx <= target {
                        chars.next();
                    } else {
                        break;
                    }
                }
                continue;
            }
        }
        out.push(ch);
    }

    decode_html_entities(&out)
}

/// Returns `Some(true)` for line-break tags (`<br>`, `<br/>`), `Some(false)` for other
/// recognized subtitle/HTML formatting tags, or `None` when the text is not a markup tag.
fn classify_subtitle_tag(inner: &str) -> Option<bool> {
    let trimmed = inner.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return None;
    }
    let body = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let tag_name = body
        .split(|c: char| c.is_ascii_whitespace() || c == '.' || c == ':' || c == '/')
        .next()
        .unwrap_or("");

    if tag_name.is_empty() {
        return None;
    }

    match tag_name.to_ascii_lowercase().as_str() {
        "br" => Some(true),
        "b" | "i" | "u" | "s" | "c" | "v" | "lang" | "ruby" | "rt" | "rb" | "rp" | "font"
        | "span" | "div" | "p" | "sub" | "sup" => Some(false),
        _ => None,
    }
}

fn rebase_cues(cues: Vec<Cue>, origin_us: u64) -> Vec<Cue> {
    if origin_us == 0 {
        return cues;
    }

    let mut out = Vec::with_capacity(cues.len());
    for mut cue in cues {
        if cue.end_us <= origin_us {
            continue;
        }
        cue.start_us = cue.start_us.saturating_sub(origin_us);
        cue.end_us = cue.end_us.saturating_sub(origin_us);
        if cue.end_us <= cue.start_us {
            continue;
        }
        for span in &mut cue.spans {
            span.start_us = span
                .start_us
                .saturating_sub(origin_us)
                .clamp(cue.start_us, cue.end_us);
            span.end_us = span
                .end_us
                .saturating_sub(origin_us)
                .clamp(span.start_us, cue.end_us);
        }
        out.push(cue);
    }
    out
}

fn clamp_cue_spans(cue: &mut Cue) {
    let start = cue.start_us;
    let end = cue.end_us;
    let text_len = cue.text.len();

    let mut last_time = start;
    let mut last_byte = 0usize;
    let mut valid_spans = Vec::with_capacity(cue.spans.len());

    for mut span in std::mem::take(&mut cue.spans) {
        span.start_us = span.start_us.clamp(last_time, end);
        span.end_us = span.end_us.clamp(span.start_us, end);
        if span.end_us <= span.start_us
            || span.bytes.start < last_byte
            || span.bytes.start >= span.bytes.end
            || span.bytes.end > text_len
            || !cue.text.is_char_boundary(span.bytes.start)
            || !cue.text.is_char_boundary(span.bytes.end)
        {
            continue;
        }
        last_time = span.end_us;
        last_byte = span.bytes.end;
        valid_spans.push(span);
    }

    cue.spans = valid_spans;
}

fn normalize_cues(mut cues: Vec<Cue>) -> Vec<Cue> {
    cues.retain(|c| !c.text.is_empty() && c.end_us > c.start_us);
    cues.sort_by_key(|c| (c.start_us, c.end_us));

    let mut out: Vec<Cue> = Vec::with_capacity(cues.len().min(MAX_CUES));

    for mut cue in cues {
        truncate_cue_text(&mut cue, MAX_CUE_TEXT_BYTES);
        clamp_cue_spans(&mut cue);
        if cue.text.is_empty() || cue.end_us <= cue.start_us {
            continue;
        }

        if let Some(prev) = out.last_mut() {
            // Merge exact-duplicate adjacent or overlapping cues (e.g. YouTube VTT snapshots).
            if prev.text == cue.text && cue.start_us <= prev.end_us.saturating_add(50_000) {
                prev.end_us = prev.end_us.max(cue.end_us);
                if prev.spans.is_empty() && !cue.spans.is_empty() {
                    prev.spans = cue.spans;
                }
                clamp_cue_spans(prev);
                continue;
            }

            // Combine simultaneous lines starting at the exact same timestamp.
            if prev.start_us == cue.start_us {
                if cue.text.contains(&prev.text) {
                    prev.text = cue.text;
                    prev.spans = cue.spans;
                } else if !prev.text.contains(&cue.text)
                    && prev.text.len() + 1 + cue.text.len() <= MAX_CUE_TEXT_BYTES
                {
                    prev.text.push(' ');
                    prev.text.push_str(&cue.text);
                    prev.spans.clear();
                }
                prev.end_us = prev.end_us.max(cue.end_us);
                clamp_cue_spans(prev);
                continue;
            }

            // Clamp overlapping end time so every timestamp maps cleanly to the newest active cue.
            if prev.end_us > cue.start_us {
                prev.end_us = cue.start_us;
                clamp_cue_spans(prev);
            }
        }

        if out.len() >= MAX_CUES {
            break;
        }
        out.push(cue);
    }

    out.retain(|c| c.end_us > c.start_us && !c.text.is_empty());
    out
}

// ---------------------------------------------------------------------------
// Timestamp parsers
// ---------------------------------------------------------------------------

/// Parses `MM:SS.mmm` or `HH:MM:SS.mmm` (also tolerating `,` and 1..6 fractional digits,
/// and arbitrarily many hour digits such as `100:00:01.000`).
fn parse_vtt_or_srt_ts(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }

    let (main, frac_str) = match s.split_once(['.', ',']) {
        Some((m, f)) => (m, Some(f)),
        None => (s, None),
    };

    let mut parts = main.split(':');
    let first = parts.next()?.parse::<u64>().ok()?;
    let second = parts.next()?.parse::<u64>().ok()?;
    let (hours, mins, secs) = match (parts.next(), parts.next()) {
        (None, None) => (0u64, first, second),
        (Some(third), None) => (first, second, third.parse::<u64>().ok()?),
        _ => return None,
    };

    if mins >= 60 || secs >= 60 {
        return None;
    }

    let frac_us = match frac_str {
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let take = f.len().min(6);
            let val = f[..take].parse::<u64>().ok()?;
            val * 10u64.pow((6 - take) as u32)
        }
        None => 0,
    };

    let total_secs = hours
        .checked_mul(3600)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)?;
    total_secs.checked_mul(1_000_000)?.checked_add(frac_us)
}

/// Parses ASS/SSA timestamps `H:MM:SS.cc` (centiseconds, tolerating 1..6 fractional digits).
fn parse_ass_ts(raw: &str) -> Option<u64> {
    parse_vtt_or_srt_ts(raw)
}

fn parse_cue_timing_line(line: &str) -> Option<(u64, u64)> {
    let (left, right) = line.split_once("-->")?;
    let start_str = left.split_whitespace().last()?;
    let end_str = right.split_whitespace().next()?;
    let start_us = parse_vtt_or_srt_ts(start_str)?;
    let end_us = parse_vtt_or_srt_ts(end_str)?;
    (end_us > start_us).then_some((start_us, end_us))
}

// ---------------------------------------------------------------------------
// WebVTT parser (with inline <timestamp> spans & YouTube rolling deduplication)
// ---------------------------------------------------------------------------

fn line_has_inline_vtt_timestamp(line: &str) -> bool {
    let mut rest = line;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else { break };
        let inside = &rest[..close];
        if inside.contains(':') && parse_vtt_or_srt_ts(inside).is_some() {
            return true;
        }
        rest = &rest[close + 1..];
    }
    false
}

fn split_vtt_inline_segments(start_us: u64, payload: &str) -> Vec<RawSegment> {
    let mut segments = Vec::new();
    let mut cur_ts = start_us;
    let mut buf = String::new();
    let mut i = 0;

    while i < payload.len() {
        let rest = &payload[i..];
        if let Some(tag) = rest.strip_prefix('<') {
            if let Some(end_rel) = tag.find('>') {
                let inner = &tag[..end_rel];
                if inner.contains(':') {
                    if let Some(ts) = parse_vtt_or_srt_ts(inner) {
                        if !buf.is_empty() {
                            segments.push(RawSegment {
                                start_us: cur_ts,
                                end_us: Some(ts),
                                text: strip_markup_and_ass_tags(&buf),
                            });
                            buf.clear();
                        }
                        cur_ts = ts;
                        i += end_rel + 2;
                        continue;
                    }
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }

    if !buf.is_empty() {
        segments.push(RawSegment {
            start_us: cur_ts,
            end_us: None,
            text: strip_markup_and_ass_tags(&buf),
        });
    }

    segments
}

fn clean_vtt_plain_text(line: &str) -> String {
    let joined: String = split_vtt_inline_segments(0, line)
        .into_iter()
        .map(|s| s.text)
        .collect();
    normalize_inline_whitespace(&joined)
}

fn parse_webvtt(input: &str) -> Vec<Cue> {
    let content = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let lines: Vec<&str> = content.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut cues = Vec::new();
    let mut prev_tail_line = String::new();
    let mut saw_cue = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() {
            i += 1;
            continue;
        }

        // Skip WEBVTT header and NOTE / STYLE / REGION blocks.
        if (!saw_cue
            && (line == "WEBVTT" || line.starts_with("WEBVTT ") || line.starts_with("WEBVTT\t")))
            || line == "NOTE"
            || line.starts_with("NOTE ")
            || line.starts_with("NOTE\t")
            || line == "STYLE"
            || line.starts_with("STYLE ")
            || line == "REGION"
            || line.starts_with("REGION ")
        {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }

        let timing = if line.contains("-->") {
            parse_cue_timing_line(line)
        } else if i + 1 < lines.len() && lines[i + 1].contains("-->") {
            i += 1;
            parse_cue_timing_line(lines[i].trim())
        } else {
            None
        };

        let Some((start_us, end_us)) = timing else {
            i += 1;
            continue;
        };

        saw_cue = true;
        i += 1;
        let mut payload_lines: Vec<&str> = Vec::new();
        while i < lines.len() && !lines[i].trim().is_empty() {
            // Stop defensively if a cue is missing a blank separator before the next timing line.
            if lines[i].contains("-->") && parse_cue_timing_line(lines[i].trim()).is_some() {
                break;
            }
            payload_lines.push(lines[i]);
            i += 1;
        }

        if payload_lines.is_empty() {
            continue;
        }

        // YouTube rolling auto-VTT repeats the previous line on line 0 without inline timestamps
        // and places the newly spoken line with inline `<timestamp>` tags on line 1+.
        if payload_lines.len() >= 2
            && !prev_tail_line.is_empty()
            && !line_has_inline_vtt_timestamp(payload_lines[0])
            && payload_lines[1..]
                .iter()
                .any(|l| line_has_inline_vtt_timestamp(l))
        {
            let first_clean = clean_vtt_plain_text(payload_lines[0]);
            if first_clean == prev_tail_line {
                payload_lines.remove(0);
            }
        }

        let joined = payload_lines.join(" ");
        let has_inline_ts = line_has_inline_vtt_timestamp(&joined);
        let cue = if has_inline_ts {
            let segments = split_vtt_inline_segments(start_us, &joined);
            build_cue_from_segments(start_us, end_us, segments)
        } else {
            let cleaned = strip_markup_and_ass_tags(&joined);
            build_plain_cue(start_us, end_us, &cleaned)
        };

        if let Some(cue) = cue {
            if let Some(last_raw) = payload_lines.last() {
                let last_clean = clean_vtt_plain_text(last_raw);
                if !last_clean.is_empty() {
                    prev_tail_line = last_clean;
                }
            }
            cues.push(cue);
            if cues.len() >= MAX_CUES {
                break;
            }
        }
    }

    cues
}

// ---------------------------------------------------------------------------
// SRT parser
// ---------------------------------------------------------------------------

fn parse_srt(input: &str) -> Vec<Cue> {
    let content = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let lines: Vec<&str> = content.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut cues = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() {
            i += 1;
            continue;
        }

        let timing = if line.contains("-->") {
            parse_cue_timing_line(line)
        } else if i + 1 < lines.len() && lines[i + 1].contains("-->") {
            i += 1;
            parse_cue_timing_line(lines[i].trim())
        } else {
            None
        };

        let Some((start_us, end_us)) = timing else {
            i += 1;
            continue;
        };

        i += 1;
        let mut payload = Vec::new();
        while i < lines.len() && !lines[i].trim().is_empty() {
            if lines[i].contains("-->") && parse_cue_timing_line(lines[i].trim()).is_some() {
                break;
            }
            payload.push(lines[i]);
            i += 1;
        }

        let joined = payload.join(" ");
        let cleaned = strip_markup_and_ass_tags(&joined);
        if let Some(cue) = build_plain_cue(start_us, end_us, &cleaned) {
            cues.push(cue);
            if cues.len() >= MAX_CUES {
                break;
            }
        }
    }

    cues
}

// ---------------------------------------------------------------------------
// ASS / SSA parser (skips vector drawings {\p1}..{\p0}, preserves \k karaoke)
// ---------------------------------------------------------------------------

fn parse_ass_override_block(block: &str, in_drawing: &mut bool) -> Option<u64> {
    let mut karaoke_cs: Option<u64> = None;
    let bytes = block.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            break;
        }

        // Vector drawing mode: `\p1`, `\p2`, ..., `\p0` (distinguish from `\pos(...)`, `\pbo`).
        if bytes[i] == b'p' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                let next_is_alpha = j < bytes.len() && bytes[j].is_ascii_alphabetic();
                if !next_is_alpha {
                    let level = block[i + 1..j].parse::<u32>().unwrap_or(0);
                    *in_drawing = level > 0;
                    i = j;
                    continue;
                }
            }
        }

        // Karaoke duration tags: `\k<cs>`, `\K<cs>`, `\kf<cs>`, `\ko<cs>`.
        if bytes[i] == b'k' || bytes[i] == b'K' {
            let mut j = i + 1;
            if j < bytes.len() && (bytes[j] == b'f' || bytes[j] == b'o') {
                j += 1;
            }
            let num_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > num_start {
                if let Ok(cs) = block[num_start..j].parse::<u64>() {
                    karaoke_cs = Some(karaoke_cs.unwrap_or(0).saturating_add(cs));
                }
                i = j;
                continue;
            }
        }

        i += 1;
    }

    karaoke_cs
}

fn parse_ass_dialogue_text(start_us: u64, end_us: u64, raw: &str) -> Option<Cue> {
    let mut segments: Vec<RawSegment> = Vec::new();
    let mut cur_buf = String::new();
    let mut cur_ts = start_us;
    let mut next_ts = start_us;
    let mut saw_karaoke = false;
    let mut in_drawing = false;

    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(end_rel) = raw[i + 1..].find('}') {
                let block = &raw[i + 1..i + 1 + end_rel];
                if let Some(k_cs) = parse_ass_override_block(block, &mut in_drawing) {
                    if !cur_buf.is_empty() {
                        segments.push(RawSegment {
                            start_us: cur_ts,
                            end_us: saw_karaoke.then_some(next_ts),
                            text: std::mem::take(&mut cur_buf),
                        });
                    }
                    saw_karaoke = true;
                    cur_ts = next_ts;
                    next_ts = next_ts.saturating_add(k_cs.saturating_mul(10_000));
                }
                i += end_rel + 2;
                continue;
            }
        }

        if in_drawing {
            let ch = raw[i..].chars().next().unwrap();
            i += ch.len_utf8();
            continue;
        }

        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'N' | b'n' | b'h' => {
                    cur_buf.push(' ');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        let ch = raw[i..].chars().next().unwrap();
        cur_buf.push(ch);
        i += ch.len_utf8();
    }

    if !cur_buf.is_empty() {
        segments.push(RawSegment {
            start_us: cur_ts,
            end_us: saw_karaoke.then_some(next_ts),
            text: cur_buf,
        });
    }

    if segments.is_empty() {
        return None;
    }

    if saw_karaoke {
        build_cue_from_segments(start_us, end_us, segments)
    } else {
        let joined: String = segments.into_iter().map(|s| s.text).collect();
        build_plain_cue(start_us, end_us, &joined)
    }
}

fn parse_ass(input: &str) -> Vec<Cue> {
    let content = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut in_events = false;
    let mut start_col: Option<usize> = None;
    let mut end_col: Option<usize> = None;
    let mut text_col: Option<usize> = None;
    let mut col_count: usize = 0;
    let mut cues = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches('\r').trim_start();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }

        if !in_events {
            continue;
        }

        if let Some(rest) = strip_ascii_prefix_ci(line, "Format:") {
            let cols: Vec<String> = rest
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .collect();
            col_count = cols.len();
            start_col = cols.iter().position(|c| c == "start");
            end_col = cols.iter().position(|c| c == "end");
            text_col = cols.iter().position(|c| c == "text");
            continue;
        }

        let Some(rest) = strip_ascii_prefix_ci(line, "Dialogue:") else {
            continue;
        };

        let (s_idx, e_idx, t_idx, total) = match (start_col, end_col, text_col) {
            (Some(s), Some(e), Some(t)) if col_count >= 3 => (s, e, t, col_count),
            // Standard ASS v4+ default column order.
            _ => (1, 2, 9, 10),
        };

        let fields: Vec<&str> = rest.trim_start().splitn(total, ',').collect();
        if fields.len() <= s_idx || fields.len() <= e_idx || fields.len() <= t_idx {
            continue;
        }

        let Some(start_us) = parse_ass_ts(fields[s_idx]) else {
            continue;
        };
        let Some(end_us) = parse_ass_ts(fields[e_idx]) else {
            continue;
        };
        if end_us <= start_us {
            continue;
        }

        if let Some(cue) = parse_ass_dialogue_text(start_us, end_us, fields[t_idx]) {
            cues.push(cue);
            if cues.len() >= MAX_CUES {
                break;
            }
        }
    }

    cues
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// YouTube json3 parser (preserves per-segment TimedSpans)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Json3Document {
    #[serde(default)]
    events: Vec<Json3Event>,
}

#[derive(Deserialize)]
struct Json3Event {
    #[serde(rename = "tStartMs", default)]
    t_start_ms: Option<i64>,
    #[serde(rename = "dDurationMs", default)]
    d_duration_ms: Option<i64>,
    #[serde(default)]
    segs: Vec<Json3Segment>,
}

#[derive(Deserialize)]
struct Json3Segment {
    #[serde(default)]
    utf8: Option<String>,
    #[serde(rename = "tOffsetMs", default)]
    t_offset_ms: Option<i64>,
}

fn parse_json3(input: &str) -> Vec<Cue> {
    let Ok(doc) = serde_json::from_str::<Json3Document>(input) else {
        return Vec::new();
    };

    const FALLBACK_EVENT_DURATION_US: u64 = 4_000_000;
    let mut cues = Vec::new();

    for (idx, event) in doc.events.iter().enumerate() {
        let Some(start_ms) = event.t_start_ms else {
            continue;
        };
        if event.segs.is_empty() {
            continue;
        }

        let start_us = if start_ms > 0 {
            (start_ms as u64).saturating_mul(1_000)
        } else {
            0
        };

        let mut raw_segments = Vec::with_capacity(event.segs.len());
        let mut max_offset_us: u64 = 0;

        for seg in &event.segs {
            let Some(raw_text) = seg.utf8.as_deref() else {
                continue;
            };
            let decoded = decode_html_entities(raw_text);
            let offset_us = seg
                .t_offset_ms
                .filter(|&o| o > 0)
                .map_or(0u64, |o| (o as u64).saturating_mul(1_000));
            max_offset_us = max_offset_us.max(offset_us);
            raw_segments.push(RawSegment {
                start_us: start_us.saturating_add(offset_us),
                end_us: None,
                text: decoded,
            });
        }

        let duration_us = match event.d_duration_ms {
            Some(d) if d > 0 => (d as u64).saturating_mul(1_000),
            _ => {
                // Infer from next event's start time when duration is omitted.
                let next_start_us = doc.events[idx + 1..]
                    .iter()
                    .find_map(|e| e.t_start_ms)
                    .filter(|&ms| ms > start_ms)
                    .map(|ms| (ms as u64).saturating_mul(1_000));
                match next_start_us {
                    Some(next_us) => next_us
                        .saturating_sub(start_us)
                        .clamp(500_000, FALLBACK_EVENT_DURATION_US),
                    None => max_offset_us.saturating_add(1_500_000),
                }
            }
        };

        let end_us = start_us.saturating_add(duration_us);
        if let Some(cue) = build_cue_from_segments(start_us, end_us, raw_segments) {
            cues.push(cue);
            if cues.len() >= MAX_CUES {
                break;
            }
        }
    }

    cues
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn media_info(url: &str) -> MediaInfo {
        MediaInfo {
            title: String::from("Sample Title"),
            artist: String::from("Sample Artist"),
            album: String::new(),
            url: url.to_owned(),
            length_us: Some(60_000_000),
            is_browser: false,
        }
    }

    fn has_ffmpeg_and_ffprobe() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
            && Command::new("ffprobe")
                .arg("-version")
                .output()
                .is_ok_and(|o| o.status.success())
    }

    fn assert_span_invariants(cues: &[Cue]) {
        for (idx, cue) in cues.iter().enumerate() {
            assert!(
                cue.start_us < cue.end_us,
                "cue {idx} must have positive duration"
            );
            assert!(!cue.text.is_empty(), "cue {idx} text must be non-empty");
            if idx > 0 {
                assert!(
                    cues[idx - 1].start_us < cue.start_us,
                    "cues must be strictly ordered by start_us"
                );
                assert!(
                    cues[idx - 1].end_us <= cue.start_us,
                    "cues must be non-overlapping"
                );
            }
            let mut prev_span_end = cue.start_us;
            let mut prev_byte_end = 0usize;
            for span in &cue.spans {
                assert!(span.start_us >= prev_span_end);
                assert!(span.end_us > span.start_us);
                assert!(span.end_us <= cue.end_us);
                assert!(span.bytes.start >= prev_byte_end);
                assert!(span.bytes.start < span.bytes.end);
                assert!(span.bytes.end <= cue.text.len());
                assert!(cue.text.is_char_boundary(span.bytes.start));
                assert!(cue.text.is_char_boundary(span.bytes.end));
                prev_span_end = span.end_us;
                prev_byte_end = span.bytes.end;
            }
        }
    }

    #[test]
    fn is_video_distinguishes_videos_from_music() {
        // Local video containers
        assert!(is_video(&media_info("file:///home/user/Movies/clip.mkv")));
        assert!(is_video(&media_info("file:///home/user/Videos/talk.MP4")));
        assert!(is_video(&media_info("file:///home/user/recording.webm")));
        assert!(is_video(&media_info("file:///home/user/capture.m2ts")));

        // Local audio files must NOT be treated as video
        assert!(!is_video(&media_info("file:///home/user/Music/song.flac")));
        assert!(!is_video(&media_info("file:///home/user/Music/track.mp3")));
        assert!(!is_video(&media_info("file:///home/user/Music/track.m4a")));
        assert!(!is_video(&media_info("file:///home/user/Music/track.opus")));

        // YouTube video URLs
        assert!(is_video(&media_info(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        )));
        assert!(is_video(&media_info("https://youtu.be/dQw4w9WgXcQ?t=12")));
        assert!(is_video(&media_info(
            "https://m.youtube.com/shorts/dQw4w9WgXcQ"
        )));
        assert!(is_video(&media_info(
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ"
        )));

        // YouTube Music must return false so LRCLIB lyrics lookup remains active
        assert!(!is_video(&media_info(
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
        )));

        // Other known video platforms & remote video paths
        assert!(is_video(&media_info("https://vimeo.com/123456789")));
        assert!(is_video(&media_info("https://www.twitch.tv/somechannel")));
        assert!(is_video(&media_info(
            "https://cdn.example.com/stream/video.mp4?tok=1"
        )));
        assert!(is_video(&media_info(
            "https://cdn.example.com/live/index.m3u8"
        )));

        // Music platforms & generic/empty URLs
        assert!(!is_video(&media_info(
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT"
        )));
        assert!(!is_video(&media_info("https://soundcloud.com/artist/song")));
        assert!(!is_video(&media_info("https://example.com/article")));
        assert!(!is_video(&media_info("")));
    }

    #[test]
    fn youtube_id_extraction_is_strict() {
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL999&t=5"),
            Some(String::from("dQw4w9WgXcQ"))
        );
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/abcDEF_12-9?si=xyz"),
            Some(String::from("abcDEF_12-9"))
        );
        assert_eq!(
            extract_youtube_video_id("https://youtube.com/shorts/abcDEF_12-9"),
            Some(String::from("abcDEF_12-9"))
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/live/abcDEF_12-9?feature=share"),
            Some(String::from("abcDEF_12-9"))
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube-nocookie.com/embed/abcDEF_12-9"),
            Some(String::from("abcDEF_12-9"))
        );

        // Rejected inputs
        assert_eq!(
            extract_youtube_video_id("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("https://evil-youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("https://user@www.youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("file:///www.youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=too_short"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=bad$char123"),
            None
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/playlist?list=PL123456"),
            None
        );
    }

    #[test]
    fn language_normalization_and_stream_ranking() {
        let prefs = parse_preferred_languages(&[
            Some("sk_SK.UTF-8:cs_CZ.UTF-8"),
            Some("C"),
            Some("en_US.UTF-8"),
        ]);
        assert_eq!(prefs, vec!["sk", "cs", "en"]);

        assert_eq!(normalize_lang_code("slo"), Some(String::from("sk")));
        assert_eq!(normalize_lang_code("slk"), Some(String::from("sk")));
        assert_eq!(normalize_lang_code("cze"), Some(String::from("cs")));
        assert_eq!(normalize_lang_code("ger"), Some(String::from("de")));
        assert_eq!(normalize_lang_code("fre"), Some(String::from("fr")));
        assert_eq!(normalize_lang_code("und"), None);
        assert_eq!(normalize_lang_code("en;rm -rf /"), None);

        let probe_json = r#"{
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "start_time": "10.000000" },
                { "index": 1, "codec_type": "video", "codec_name": "mjpeg", "start_time": "0.000000", "disposition": { "attached_pic": 1 } },
                { "index": 2, "codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle", "disposition": { "default": 1 }, "tags": { "language": "sk" } },
                { "index": 3, "codec_type": "subtitle", "codec_name": "subrip", "disposition": { "default": 1, "forced": 1 }, "tags": { "language": "eng", "title": "Signs & Songs" } },
                { "index": 4, "codec_type": "subtitle", "codec_name": "subrip", "disposition": { "default": 1 }, "tags": { "language": "eng", "title": "English Full" } },
                { "index": 5, "codec_type": "subtitle", "codec_name": "ass", "disposition": { "default": 0 }, "tags": { "LANGUAGE": "slo", "TITLE": "Slovak" } }
            ],
            "format": { "format_name": "matroska,webm", "start_time": "0.000000" }
        }"#;

        let probe: ProbeData = serde_json::from_str(probe_json).unwrap();
        // Attached picture at 0.0 must be ignored; real video starts at 10.0s.
        assert_eq!(compute_media_origin_us(&probe), 10_000_000);

        // With Slovak preference, `slo` ASS beats `eng` default, and bitmap PGS (index 2) is excluded.
        let ranked_sk = rank_subtitle_streams(&probe.streams, &[String::from("sk")]);
        assert_eq!(
            ranked_sk.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![5, 4, 3]
        );

        // With French preference (absent), container `default=1` full English (index 4) beats non-default Slovak (5) and forced English (3).
        let ranked_fr = rank_subtitle_streams(&probe.streams, &[String::from("fr")]);
        assert_eq!(
            ranked_fr.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![4, 5, 3]
        );
    }

    #[test]
    fn parse_webvtt_handles_headers_entities_inline_spans_and_youtube_rolling() {
        let vtt = "\u{FEFF}WEBVTT
Kind: captions
Language: en

NOTE This comment block
spans two lines.

STYLE
::cue { color: white; }

1
00:00:01.000 --> 00:00:03.000 align:start position:0%
Hello<00:00:01.400><c> world</c><00:00:02.000><c> &amp; friends</c>

00:00:03.000 --> 00:00:03.010
Hello world &amp; friends

00:00:03.010 --> 00:00:05.500
Hello world &amp; friends
<i>Next</i><00:00:03.800><c> čau</c>

100:00:01.000 --> 100:00:03.500
After 100 hours &lt;3
";
        let cues = normalize_cues(parse_webvtt(vtt));
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 3);

        assert_eq!(cues[0].text, "Hello world & friends");
        assert_eq!(cues[0].start_us, 1_000_000);
        assert_eq!(cues[0].end_us, 3_010_000); // merged 10ms duplicate snapshot
        assert_eq!(cues[0].spans.len(), 3);
        assert_eq!(&cues[0].text[cues[0].spans[0].bytes.clone()], "Hello");
        assert_eq!(&cues[0].text[cues[0].spans[1].bytes.clone()], "world");
        assert_eq!(&cues[0].text[cues[0].spans[2].bytes.clone()], "& friends");

        // Rolling duplicate top line stripped cleanly; multibyte UTF-8 span valid.
        assert_eq!(cues[1].text, "Next čau");
        assert_eq!(cues[1].spans.len(), 2);
        assert_eq!(&cues[1].text[cues[1].spans[0].bytes.clone()], "Next");
        assert_eq!(&cues[1].text[cues[1].spans[1].bytes.clone()], "čau");

        // 100+ hour timestamp parsed cleanly.
        assert_eq!(cues[2].start_us, 360_001_000_000);
        assert_eq!(cues[2].end_us, 360_003_500_000);
        assert_eq!(cues[2].text, "After 100 hours <3");

        // Rolling VTT without an intermediate 10ms static snapshot cue must still strip repeated top line.
        let direct_rolling = "\nWEBVTT\n\n00:01.000 --> 00:03.000\nOne<00:01.500><c> two</c>\n\n00:03.000 --> 00:05.000\nOne two\nThree<00:03.500><c> four</c>\n";
        let rolling_cues = normalize_cues(parse_webvtt(direct_rolling));
        assert_span_invariants(&rolling_cues);
        assert_eq!(rolling_cues.len(), 2);
        assert_eq!(rolling_cues[0].text, "One two");
        assert_eq!(rolling_cues[1].text, "Three four");
    }

    #[test]
    fn parse_srt_strips_markup_breaks_and_entities() {
        let srt = "\u{FEFF}1\r\n00:00:01,250 --> 00:00:03,750\r\n{\\an8}<font color=\"#fff\">Line one<br/>Line two &quot;ok&quot;</font>\r\n\r\n00:00:04,000 --> 00:00:06,000\r\n2 < 3 and <i>italic</i>\r\n";
        let cues = normalize_cues(parse_srt(srt));
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_us, 1_250_000);
        assert_eq!(cues[0].end_us, 3_750_000);
        assert_eq!(cues[0].text, "Line one Line two \"ok\"");
        assert_eq!(cues[1].text, "2 < 3 and italic");
    }

    #[test]
    fn ytdlp_selects_regional_creator_tracks_and_original_auto_tracks() {
        let track = |ext, query| json!({"ext": ext, "url": format!("https://www.youtube.com/api/timedtext?{query}")});
        let info: YoutubeCaptionInfo = serde_json::from_value(json!({
            "id": "dQw4w9WgXcQ",
            "subtitles": {
                "en-US": [track("json3", "lang=en-US"), track("vtt", "lang=en-US")],
                "sk-SK": [track("vtt", "lang=sk-SK")],
                "cs": [track("vtt", "lang=cs")],
                "fr": [{"ext": "vtt", "url": "http://www.youtube.com/api/timedtext?lang=fr"}],
            },
            "automatic_captions": {
                "en": [track("json3", "kind=asr&lang=de&tlang=en")],
                "sk": [track("json3", "kind=asr&lang=de&tlang=sk")],
                "es": [track("json3", "kind=asr&lang=es&variant=timing-optimized")],
                "de": [track("json3", "kind=asr&lang=de")],
                "de-orig": [track("json3", "kind=asr&lang=de")],
                "yue": [track("vtt", "kind=asr&lang=yue")],
            },
        }))
        .unwrap();
        let preferred = [String::from("sk")];
        let manual = ranked_youtube_tracks(&info.subtitles, &preferred, None, false);
        assert_eq!(manual.len(), 2);
        assert_eq!(manual[0].entry, &track("vtt", "lang=sk-SK"));
        assert_eq!(manual[1].entry, &track("json3", "lang=en-US"));
        let only_czech = HashMap::from([("cs".into(), info.subtitles["cs"].clone())]);
        let manual = ranked_youtube_tracks(&only_czech, &preferred, None, false);
        assert_eq!(manual[0].entry, &track("vtt", "lang=cs"));

        // Non-HTTPS URLs (`fr`) are rejected.
        let opts = collect_youtube_options(&info, &preferred);
        let labels: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, vec!["SK", "EN", "CS", "DE (Auto)", "YUE (Auto)"]);

        // Translated (`tlang=`) and automatically dubbed (`variant=timing-optimized`) ASR tracks are excluded;
        // original `-orig` ASR wins even when locale prefers another language.
        let automatic = ranked_youtube_tracks(&info.automatic_captions, &preferred, None, true);
        assert_eq!(automatic.len(), 2);
        assert_eq!(automatic[0].entry, &track("json3", "kind=asr&lang=de"));
        assert_eq!(automatic[1].entry, &track("vtt", "kind=asr&lang=yue"));

        // Explicit language override selects the requested automatic track first.
        let override_yue =
            ranked_youtube_tracks(&info.automatic_captions, &[String::from("yue")], Some("yue"), true);
        assert_eq!(override_yue[0].entry, &track("vtt", "kind=asr&lang=yue"));

        // Explicit `null` subtitle maps deserialize safely as empty.
        let empty: YoutubeCaptionInfo = serde_json::from_value(json!({
            "id": "dQw4w9WgXcQ",
            "duration": 120,
            "subtitles": null,
            "automatic_captions": null
        }))
        .unwrap();
        assert!(empty.subtitles.is_empty());
        assert!(empty.automatic_captions.is_empty());
    }

    #[test]
    fn sidecar_selection_respects_language_format_and_ignores_lrc() {
        let cancelled = AtomicBool::new(false);

        // Sidecar fallback selection: matches exact stem, prefers locale, ignores `.lrc` and unrelated stems.
        let side_dir = TempDir::create("jamewi-sidecar").expect("sidecar dir");
        let video = side_dir.path().join("Episode 01.mkv");
        fs::write(&video, b"").unwrap();
        fs::write(
            side_dir.path().join("Episode 01.lrc"),
            "[00:01.00]Lyrics must be ignored\n",
        )
        .unwrap();
        fs::write(
            side_dir.path().join("Episode 01-part2.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nWrong episode\n",
        )
        .unwrap();
        fs::write(
            side_dir.path().join("Episode 01.en.forced.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nForced sign\n",
        )
        .unwrap();
        fs::write(
            side_dir.path().join("Episode 01.en.vtt"),
            "WEBVTT\n\n00:01.000 --> 00:03.000\nFull English sidecar\n",
        )
        .unwrap();

        let side_cues = load_local_sidecar(&video, &[String::from("en")], &cancelled)
            .expect("matching sidecar should load");
        assert_eq!(side_cues.len(), 1);
        assert_eq!(side_cues[0].text, "Full English sidecar");
    }

    #[test]
    fn parse_json3_extracts_word_spans_and_clamps_overlaps() {
        let json3 = r#"{
            "wireMagic": "pb3",
            "events": [
                {
                    "tStartMs": 1000,
                    "dDurationMs": 5000,
                    "segs": [
                        { "utf8": "Ahoj" },
                        { "utf8": " svet", "tOffsetMs": 450 },
                        { "utf8": " dnes", "tOffsetMs": 1100 }
                    ]
                },
                {
                    "tStartMs": 2900,
                    "aAppend": 1,
                    "segs": [{ "utf8": "\n" }]
                },
                {
                    "tStartMs": 3000,
                    "dDurationMs": 2500,
                    "segs": [
                        { "utf8": "Druhý" },
                        { "utf8": " riadok", "tOffsetMs": 600 }
                    ]
                }
            ]
        }"#;

        let cues = normalize_cues(parse_json3(json3));
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 2);

        assert_eq!(cues[0].text, "Ahoj svet dnes");
        assert_eq!(cues[0].start_us, 1_000_000);
        assert_eq!(cues[0].end_us, 3_000_000); // clamped to next cue start
        assert_eq!(cues[0].spans.len(), 3);
        assert_eq!(&cues[0].text[cues[0].spans[0].bytes.clone()], "Ahoj");
        assert_eq!(cues[0].spans[0].start_us, 1_000_000);
        assert_eq!(cues[0].spans[0].end_us, 1_450_000);
        assert_eq!(&cues[0].text[cues[0].spans[1].bytes.clone()], "svet");
        assert_eq!(&cues[0].text[cues[0].spans[2].bytes.clone()], "dnes");
        assert_eq!(cues[0].spans[2].end_us, 3_000_000);

        assert_eq!(cues[1].text, "Druhý riadok");
        assert_eq!(cues[1].spans.len(), 2);
        assert_eq!(&cues[1].text[cues[1].spans[0].bytes.clone()], "Druhý");
        assert_eq!(&cues[1].text[cues[1].spans[1].bytes.clone()], "riadok");
    }

    #[test]
    fn parse_ass_skips_vector_drawings_and_preserves_karaoke() {
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Ignored comment\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\p1}m 0 0 l 100 0 100 100{\\p0}\nDialogue: 0,0:00:02.00,0:00:04.50,Default,,0,0,0,,{\\an8}First\\NSecond\\hword, with comma\nDialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,,{\\k50}Sin{\\k75}ging\n";

        let cues = normalize_cues(parse_ass(ass));
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 2);

        assert_eq!(cues[0].start_us, 2_000_000);
        assert_eq!(cues[0].end_us, 4_500_000);
        assert_eq!(cues[0].text, "First Second word, with comma");
        assert!(cues[0].spans.is_empty());

        assert_eq!(cues[1].start_us, 5_000_000);
        assert_eq!(cues[1].end_us, 7_000_000);
        assert_eq!(cues[1].text, "Singing");
        assert_eq!(cues[1].spans.len(), 2);
        assert_eq!(&cues[1].text[cues[1].spans[0].bytes.clone()], "Sin");
        assert_eq!(cues[1].spans[0].start_us, 5_000_000);
        assert_eq!(cues[1].spans[0].end_us, 5_500_000);
        assert_eq!(&cues[1].text[cues[1].spans[1].bytes.clone()], "ging");
        assert_eq!(cues[1].spans[1].start_us, 5_500_000);
        assert_eq!(cues[1].spans[1].end_us, 6_250_000);
        assert_eq!(cues[1].sweep(6_750_000).unwrap().1, 1.0);
    }

    #[test]
    fn a_single_authored_syllable_can_end_before_its_line() {
        let cue = parse_ass_dialogue_text(0, 3_000_000, r"{\k70}Glow").unwrap();
        assert_eq!(cue.spans.len(), 1);
        assert_eq!(cue.spans[0].end_us, 700_000);
        let manual = r#"{"events":[{"tStartMs":0,"dDurationMs":80,"segs":[{"utf8":"All"},{"utf8":" at once"}]}]}"#;
        let cue = &parse_json3(manual)[0];
        assert_eq!(cue.text, "All at once");
        assert_eq!(cue.end_us, 80_000);
        assert!(cue.spans.is_empty());
    }

    #[test]
    fn rebase_cues_handles_nonzero_start_and_straddling_cues() {
        let cues = vec![
            Cue {
                start_us: 1_000_000,
                end_us: 4_000_000,
                text: String::from("Before trim"),
                spans: Vec::new(),
            },
            Cue {
                start_us: 8_500_000,
                end_us: 11_500_000,
                text: String::from("Straddling start"),
                spans: vec![
                    TimedSpan {
                        start_us: 8_500_000,
                        end_us: 10_500_000,
                        bytes: 0..10,
                    },
                    TimedSpan {
                        start_us: 10_500_000,
                        end_us: 11_500_000,
                        bytes: 11..16,
                    },
                ],
            },
            Cue {
                start_us: 12_000_000,
                end_us: 14_500_000,
                text: String::from("After start"),
                spans: Vec::new(),
            },
        ];

        let rebased = normalize_cues(rebase_cues(cues, 10_000_000));
        assert_span_invariants(&rebased);
        assert_eq!(rebased.len(), 2);
        assert_eq!(rebased[0].start_us, 0);
        assert_eq!(rebased[0].end_us, 1_500_000);
        assert_eq!(rebased[0].spans[0].start_us, 0);
        assert_eq!(rebased[0].spans[0].end_us, 500_000);
        assert_eq!(rebased[0].spans[1].start_us, 500_000);
        assert_eq!(rebased[0].spans[1].end_us, 1_500_000);
        assert_eq!(rebased[1].start_us, 2_000_000);
        assert_eq!(rebased[1].end_us, 4_500_000);
    }

    #[test]
    fn cancelled_flag_and_non_youtube_remote_urls_return_none() {
        let cancelled = AtomicBool::new(true);
        assert!(load(
            &media_info("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            &cancelled
        )
        .is_none());

        let active = AtomicBool::new(false);
        assert!(load(&media_info("https://vimeo.com/123456"), &active).is_none());
        assert!(load(&media_info("https://example.com/movie.mp4"), &active).is_none());
        assert!(load(
            &media_info("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            &active
        )
        .is_none());
    }

    #[test]
    fn real_ffmpeg_embedded_mkv_nonzero_start_ass_mp4_and_security() {
        if !has_ffmpeg_and_ffprobe() {
            return;
        }

        let dir = TempDir::create("jamewi-subtitles-e2e").expect("temp dir");
        let cancelled = AtomicBool::new(false);

        // 1. MKV with non-zero start time (10s) and a straddling cue (8.5s..11.5s) + cue at 12.0s..14.5s.
        let srt_path = dir.path().join("straddle.srt");
        fs::write(
            &srt_path,
            "1\n00:00:08,500 --> 00:00:11,500\nStraddling cue\n\n2\n00:00:12,000 --> 00:00:14,500\nTwo seconds in\n",
        )
        .unwrap();
        let mkv_path = dir.path().join("clip:offset.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-itsoffset",
                "10",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:d=8",
                "-i",
            ])
            .arg(&srt_path)
            .args([
                "-map",
                "0:v",
                "-map",
                "1:s",
                "-c:v",
                "mpeg4",
                "-c:s",
                "subrip",
                "-metadata:s:s:0",
                "language=eng",
                "-disposition:s:0",
                "default",
            ])
            .arg(&mkv_path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to create offset mkv");

        let info = media_info(&format!("file://{}", mkv_path.display()));
        assert!(is_video(&info));
        let cues = load(&info, &cancelled).expect("embedded subtitles should load automatically");
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_us, 0);
        assert_eq!(cues[0].end_us, 1_500_000);
        assert_eq!(cues[0].text, "Straddling cue");
        assert_eq!(cues[1].start_us, 2_000_000);
        assert_eq!(cues[1].end_us, 4_500_000);
        assert_eq!(cues[1].text, "Two seconds in");

        // 2. MKV with embedded ASS containing vector drawing {\p1} (must be skipped) + dialogue.
        let ass_path = dir.path().join("complex.ass");
        fs::write(
            &ass_path,
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\\p1}m 0 0 l 50 0 50 50{\\p0}\nDialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,Hello\\Nfrom\\hASS\n",
        )
        .unwrap();
        let ass_mkv = dir.path().join("embedded_ass.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:d=7",
                "-i",
            ])
            .arg(&ass_path)
            .args([
                "-map",
                "0:v",
                "-map",
                "1:s",
                "-c:v",
                "mpeg4",
                "-c:s",
                "ass",
                "-disposition:s:0",
                "default",
            ])
            .arg(&ass_mkv)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to create ass mkv");

        let ass_cues = load(
            &media_info(&format!("file://{}", ass_mkv.display())),
            &cancelled,
        )
        .expect("embedded ASS subtitles should load");
        assert_span_invariants(&ass_cues);
        assert_eq!(ass_cues.len(), 1);
        assert_eq!(ass_cues[0].start_us, 3_000_000);
        assert_eq!(ass_cues[0].end_us, 5_000_000);
        assert_eq!(ass_cues[0].text, "Hello from ASS");

        // 3. MP4 with embedded mov_text subtitle.
        let mp4_srt = dir.path().join("mp4.srt");
        fs::write(
            &mp4_srt,
            "1\n00:00:00,500 --> 00:00:02,500\nMP4 mov_text line\n",
        )
        .unwrap();
        let mp4_path = dir.path().join("embedded_mov_text.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:d=4",
                "-i",
            ])
            .arg(&mp4_srt)
            .args([
                "-map", "0:v", "-map", "1:s", "-c:v", "mpeg4", "-c:s", "mov_text",
            ])
            .arg(&mp4_path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to create mp4");

        let mp4_cues = load(
            &media_info(&format!("file://{}", mp4_path.display())),
            &cancelled,
        )
        .expect("embedded mov_text subtitles should load");
        assert_span_invariants(&mp4_cues);
        assert_eq!(mp4_cues.len(), 1);
        assert_eq!(mp4_cues[0].text, "MP4 mov_text line");

        // 4. Disguised HLS playlist with `.mkv` extension must fail closed without network.
        let evil_mkv = dir.path().join("disguised_playlist.mkv");
        fs::write(
            &evil_mkv,
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:5.0,\nhttp://127.0.0.1:1/blocked.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(load(
            &media_info(&format!("file://{}", evil_mkv.display())),
            &cancelled
        )
        .is_none());

        // 5. Local video with NO embedded subtitle: ignores `.lrc` completely.
        let plain_mkv = dir.path().join("no_subs.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:d=3",
                "-c:v",
                "mpeg4",
            ])
            .arg(&plain_mkv)
            .status()
            .unwrap();
        assert!(status.success());
        fs::write(
            dir.path().join("no_subs.lrc"),
            "[00:01.00]Should be ignored\n",
        )
        .unwrap();
        assert!(load(
            &media_info(&format!("file://{}", plain_mkv.display())),
            &cancelled
        )
        .is_none());

        // 6. Multi-stream MKV: respects non-forced default stream over forced track.
        let forced_srt = dir.path().join("forced.srt");
        let full_srt = dir.path().join("full.srt");
        fs::write(&forced_srt, "1\n00:00:00,500 --> 00:00:02,000\nSign text\n").unwrap();
        fs::write(
            &full_srt,
            "1\n00:00:01,000 --> 00:00:03,000\nFull default track\n",
        )
        .unwrap();
        let multi_mkv = dir.path().join("multi_track.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:d=4",
                "-i",
            ])
            .arg(&forced_srt)
            .arg("-i")
            .arg(&full_srt)
            .args([
                "-map",
                "0:v",
                "-map",
                "1:s",
                "-map",
                "2:s",
                "-c:v",
                "mpeg4",
                "-c:s",
                "subrip",
                "-metadata:s:s:0",
                "language=und",
                "-disposition:s:0",
                "default+forced",
                "-metadata:s:s:1",
                "language=und",
                "-disposition:s:1",
                "default",
            ])
            .arg(&multi_mkv)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to create multi_track.mkv");

        let multi_cues = load(
            &media_info(&format!("file://{}", multi_mkv.display())),
            &cancelled,
        )
        .expect("full default track should load");
        assert_span_invariants(&multi_cues);
        assert_eq!(multi_cues.len(), 1);
        assert_eq!(multi_cues[0].text, "Full default track");

        // 7. Explicit mpv hints: EmbeddedStream selects exact ff_index, ExternalFile loads any path,
        //    and Disabled suppresses subtitles.
        let forced_only = load_with_hint(
            &media_info(&format!("file://{}", multi_mkv.display())),
            &SubtitleSourceHint::EmbeddedStream {
                ff_index: 1,
                lang: None,
            },
            &cancelled,
        )
        .expect("explicit embedded ff_index should load");
        assert_eq!(forced_only.len(), 1);
        assert_eq!(forced_only[0].text, "Sign text");

        let custom_ext = dir.path().join("unrelated_name_subs.srt");
        fs::write(
            &custom_ext,
            "1\n00:00:00,250 --> 00:00:02,250\nExternal dragged subtitle\n",
        )
        .unwrap();
        let ext_cues = load_with_hint(
            &media_info(&format!("file://{}", plain_mkv.display())),
            &SubtitleSourceHint::ExternalFile(custom_ext),
            &cancelled,
        )
        .expect("explicit external subtitle file should load regardless of stem");
        assert_eq!(ext_cues.len(), 1);
        assert_eq!(ext_cues[0].text, "External dragged subtitle");

        assert!(load_with_hint(
            &media_info(&format!("file://{}", multi_mkv.display())),
            &SubtitleSourceHint::Disabled,
            &cancelled,
        )
        .is_none());
    }

    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    fn parse_invocation_log(log_path: &Path) -> Vec<Vec<String>> {
        let Ok(raw) = fs::read_to_string(log_path) else {
            return Vec::new();
        };
        let mut invocations = Vec::new();
        let mut current = Vec::new();
        for line in raw.lines() {
            if line == "===END===" {
                invocations.push(std::mem::take(&mut current));
            } else {
                current.push(line.to_owned());
            }
        }
        invocations
    }

    fn assert_ytdlp_invocations_safe(invocations: &[Vec<String>]) {
        for args in invocations {
            for required in [
                "--ignore-config",
                "--no-playlist",
                "--skip-download",
                "--no-cache-dir",
                "--no-cookies",
                "--no-cookies-from-browser",
            ] {
                assert!(
                    args.iter().any(|a| a == required),
                    "yt-dlp invocation missing required flag {required}: {args:?}"
                );
            }
            for forbidden in [
                "--cookies",
                "--cookies-from-browser",
                "--impersonate",
                "--user-agent",
                "--write-info-json",
                "-f",
                "--format",
                "--extract-audio",
                "--yes-playlist",
            ] {
                assert!(
                    !args.iter().any(|a| a == forbidden),
                    "yt-dlp invocation must not pass {forbidden}: {args:?}"
                );
            }
            assert!(
                !args
                    .iter()
                    .any(|a| a.contains("player_client") || a.contains("po_token")),
                "yt-dlp invocation must not use client impersonation or bypass args: {args:?}"
            );
        }
    }

    #[test]
    fn ytdlp_search_matching_filters_live_wrong_channel_and_wrong_duration() {
        let search_ndjson = [
            json!({
                "id": "UC1234567890123456789012",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "duration": 827
            }),
            json!({
                "id": "PL12345678901234",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "duration": 827
            }),
            json!({
                "id": "LiveStream1",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "is_live": true
            }),
            json!({
                "id": "Upcoming123",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "live_status": "is_upcoming",
                "duration": 827
            }),
            json!({
                "id": "TooLong1234",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "duration": 50000
            }),
            json!({
                "id": "WrongLen123",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "duration": 130
            }),
            json!({
                "id": "BcXNN7C7xIQ",
                "title": "Windows K2 – Microsoft is FIXING Windows",
                "channel": "TrigrZolt",
                "uploader": "TrigrZolt",
                "duration": 827.0,
                "live_status": "not_live"
            }),
            json!({
                "id": "HandleVid01",
                "title": "Short Demo Clip Extended Title",
                "channel": "Display Name",
                "uploader_id": "@HandleName",
                "duration_string": "5:00"
            }),
        ]
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");

        let candidates = parse_ytdlp_search_output(search_ndjson.as_bytes());
        assert_eq!(candidates.len(), 3);

        assert_eq!(
            match_youtube_search_candidates(
                &candidates,
                "(2) Windows K2 – Microsoft is FIXING Windows - YouTube",
                "TrigrZolt",
                Some(826_501_000),
            ),
            Some(String::from("BcXNN7C7xIQ"))
        );
        assert_eq!(
            match_youtube_search_candidates(
                &candidates,
                "Windows K2 – Microsoft is FIXING Windows",
                "OtherChannel",
                Some(826_501_000),
            ),
            None
        );
        assert_eq!(
            match_youtube_search_candidates(
                &candidates,
                "Windows K2 – Microsoft is FIXING Windows",
                "TrigrZolt",
                Some(500_000_000),
            ),
            None
        );
        // Handle match via `uploader_id` and `duration_string` fallback.
        assert_eq!(
            match_youtube_search_candidates(
                &candidates,
                "Short Demo Clip Extended Title",
                "@HandleName",
                Some(300_000_000),
            ),
            Some(String::from("HandleVid01"))
        );
        // Partial title without duration is rejected; with matching duration (>= 75% length) it matches.
        assert_eq!(
            match_youtube_search_candidates(
                &candidates,
                "Short Demo Clip Extended",
                "@HandleName",
                None,
            ),
            None
        );
        assert_eq!(
            match_youtube_search_candidates(
                &candidates,
                "Short Demo Clip Extended",
                "@HandleName",
                Some(301_000_000),
            ),
            Some(String::from("HandleVid01"))
        );
    }

    #[test]
    fn mocked_ytdlp_e2e_direct_url_prefers_creator_switches_language_and_cleans_temp() {
        let fx = TempDir::create("jamewi-ytdlp-mock-url").expect("fixture dir");
        let log_file = fx.path().join("invocations.log");
        let temp_dirs_log = fx.path().join("temp_dirs.log");

        let probe_json = json!({
            "id": "BcXNN7C7xIQ",
            "duration": 827.0,
            "is_live": false,
            "live_status": "not_live",
            "http_headers": { "Accept-Language": "en-US" },
            "subtitles": {
                "en-US": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&lang=en-US&fixture=creator_en" },
                    { "ext": "vtt", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&lang=en-US&fixture=creator_en_vtt" }
                ],
                "sk-SK": [
                    { "ext": "vtt", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&lang=sk-SK&fixture=creator_sk" }
                ]
            },
            "automatic_captions": {
                "de-orig": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&kind=asr&lang=de&fixture=auto_de" }
                ],
                "de": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&kind=asr&lang=de&fixture=auto_de" }
                ],
                "es": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&kind=asr&lang=es&variant=timing-optimized&fixture=dubbed_es" }
                ],
                "fr": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&kind=asr&lang=de&tlang=fr&fixture=trans_fr" }
                ]
            }
        });
        let probe_path = fx.path().join("probe_BcXNN7C7xIQ.json");
        fs::write(&probe_path, serde_json::to_vec(&probe_json).unwrap()).unwrap();

        let creator_en_path = fx.path().join("creator_en.json3");
        fs::write(
            &creator_en_path,
            r#"{"events":[{"tStartMs":1000,"dDurationMs":2500,"segs":[{"utf8":"Creator"},{"utf8":" English","tOffsetMs":500},{"utf8":" line","tOffsetMs":1200}]}]}"#,
        )
        .unwrap();
        let creator_sk_path = fx.path().join("creator_sk.vtt");
        fs::write(
            &creator_sk_path,
            "WEBVTT\n\n00:01.000 --> 00:03.200\nTvorcovské slovenské titulky\n",
        )
        .unwrap();
        let auto_de_path = fx.path().join("auto_de.json3");
        fs::write(
            &auto_de_path,
            r#"{"events":[{"tStartMs":2000,"dDurationMs":2200,"segs":[{"utf8":"Automatische"},{"utf8":" Spur","tOffsetMs":700}]}]}"#,
        )
        .unwrap();

        let script = format!(
            r#"#!/bin/sh
set -eu
for a in "$@"; do
    printf '%s\n' "$a" >> "{log}"
done
printf '===END===\n' >> "{log}"

mode=""
out_dir=""
manifest=""
write_subs=0
write_auto=0
last_arg=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --simulate) mode="probe" ;;
        --write-subs) write_subs=1 ;;
        --write-auto-subs) write_auto=1 ;;
        -P) shift; out_dir="$1" ;;
        --load-info-json) shift; manifest="$1"; mode="download" ;;
        *) last_arg="$1" ;;
    esac
    shift
done

if [ "$mode" = "probe" ]; then
    case "$last_arg" in
        "https://www.youtube.com/watch?v=BcXNN7C7xIQ")
            cat "{probe}"
            exit 0
            ;;
        *)
            exit 1
            ;;
    esac
fi

if [ "$mode" = "download" ]; then
    printf '%s\n' "$out_dir" >> "{temp_dirs}"
    if [ "$write_subs" -eq 1 ] && grep -q '"subtitles":' "$manifest"; then
        if grep -q '"0":\[{{"ext":"json3","url":"[^"]*fixture=creator_en' "$manifest"; then
            cp "{creator_en}" "$out_dir/sub.0.json3"
        elif grep -q '"0":\[{{"ext":"vtt","url":"[^"]*fixture=creator_sk' "$manifest"; then
            cp "{creator_sk}" "$out_dir/sub.0.vtt"
        fi
        exit 0
    fi
    if [ "$write_auto" -eq 1 ] && grep -q '"automatic_captions":' "$manifest"; then
        if grep -q '"0":\[{{"ext":"json3","url":"[^"]*fixture=auto_de' "$manifest"; then
            cp "{auto_de}" "$out_dir/sub.0.json3"
        fi
        exit 0
    fi
    exit 1
fi
exit 1
"#,
            log = log_file.display(),
            temp_dirs = temp_dirs_log.display(),
            probe = probe_path.display(),
            creator_en = creator_en_path.display(),
            creator_sk = creator_sk_path.display(),
            auto_de = auto_de_path.display(),
        );
        let mock_bin = write_executable_script(fx.path(), "mock-yt-dlp", &script);
        let _guard = with_test_ytdlp(&mock_bin, Some(vec![String::from("en")]));
        let cancelled = AtomicBool::new(false);

        // Pass a URL with a playlist parameter (`&list=PL999`) to verify canonicalization & --no-playlist.
        let info = media_info("https://www.youtube.com/watch?v=BcXNN7C7xIQ&list=PL999&t=42");

        // 1. Auto mode prefers creator English JSON3 with word spans and lists stable options.
        let auto_loaded = load_with_hint_and_options(&info, &SubtitleSourceHint::Auto, &cancelled);
        assert!(auto_loaded.matched_video);
        assert_eq!(auto_loaded.duration_us, Some(827_000_000));
        assert_eq!(
            auto_loaded.active_source,
            Some(SubtitleSourceHint::Language(String::from("en")))
        );
        let opt_labels: Vec<&str> = auto_loaded
            .options
            .iter()
            .map(|o| o.label.as_str())
            .collect();
        assert_eq!(opt_labels, vec!["EN", "SK", "DE (Auto)"]);
        let cues = auto_loaded.cues.expect("creator English cues should load");
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Creator English line");
        assert_eq!(cues[0].spans.len(), 3);

        // 2. Language switching to Slovak loads creator SK VTT while keeping option order stable.
        let sk_loaded = load_with_hint_and_options(
            &info,
            &SubtitleSourceHint::Language(String::from("sk")),
            &cancelled,
        );
        assert_eq!(
            sk_loaded.active_source,
            Some(SubtitleSourceHint::Language(String::from("sk")))
        );
        assert_eq!(sk_loaded.options, auto_loaded.options);
        let sk_cues = sk_loaded.cues.expect("creator Slovak cues should load");
        assert_span_invariants(&sk_cues);
        assert_eq!(sk_cues[0].text, "Tvorcovské slovenské titulky");

        // 3. Language switching to German (auto-only) loads original automatic JSON3 with spans.
        let de_loaded = load_with_hint_and_options(
            &info,
            &SubtitleSourceHint::Language(String::from("de")),
            &cancelled,
        );
        assert_eq!(
            de_loaded.active_source,
            Some(SubtitleSourceHint::Language(String::from("de")))
        );
        assert_eq!(de_loaded.options, auto_loaded.options);
        let de_cues = de_loaded.cues.expect("original auto German cues should load");
        assert_span_invariants(&de_cues);
        assert_eq!(de_cues[0].text, "Automatische Spur");
        assert_eq!(de_cues[0].spans.len(), 2);

        let invocations = parse_invocation_log(&log_file);
        assert_eq!(invocations.len(), 6); // 3x (probe + download), never search
        assert_ytdlp_invocations_safe(&invocations);
        assert!(
            invocations
                .iter()
                .all(|args| !args.iter().any(|a| a == "--flat-playlist")),
            "direct URL must not trigger search"
        );
        assert!(
            invocations
                .iter()
                .all(|args| !args.iter().any(|a| a.contains("PL999"))),
            "playlist parameter must be stripped from canonical URL"
        );

        // All temporary download directories must be cleaned up on drop.
        let temp_dirs = fs::read_to_string(&temp_dirs_log).unwrap();
        let recorded_dirs: Vec<&str> = temp_dirs.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(recorded_dirs.len(), 3);
        for dir in recorded_dirs {
            assert!(
                !Path::new(dir).exists(),
                "temporary subtitle directory leaked on disk: {dir}"
            );
        }
    }

    #[test]
    fn mocked_ytdlp_e2e_missing_url_browser_search_and_auto_only_fallback() {
        let fx = TempDir::create("jamewi-ytdlp-mock-search").expect("fixture dir");
        let log_file = fx.path().join("invocations.log");

        let search_ndjson = [
            json!({
                "id": "LiveStream9",
                "title": "Night Shift Demo",
                "channel": "RekoLab",
                "is_live": true
            }),
            json!({
                "id": "WrongDur999",
                "title": "Night Shift Demo",
                "channel": "RekoLab",
                "duration": 120
            }),
            json!({
                "id": "WrongChn999",
                "title": "Night Shift Demo",
                "channel": "OtherCreator",
                "duration": 564
            }),
            json!({
                "id": "d0mpYS2ec9Q",
                "title": "Night Shift Demo",
                "channel": "RekoLab",
                "duration": 564
            }),
        ]
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
        let search_path = fx.path().join("search.ndjson");
        fs::write(&search_path, search_ndjson).unwrap();

        let probe_json = json!({
            "id": "d0mpYS2ec9Q",
            "duration": 564.0,
            "is_live": false,
            "live_status": "not_live",
            "subtitles": {},
            "automatic_captions": {
                "nl": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=d0mpYS2ec9Q&kind=asr&lang=nl&variant=timing-optimized&fixture=dubbed_nl" }
                ],
                "sk": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=d0mpYS2ec9Q&kind=asr&lang=en&tlang=sk&fixture=trans_sk" }
                ],
                "en-orig": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=d0mpYS2ec9Q&kind=asr&lang=en&fixture=auto_en" }
                ],
                "en": [
                    { "ext": "json3", "url": "https://www.youtube.com/api/timedtext?v=d0mpYS2ec9Q&kind=asr&lang=en&fixture=auto_en" }
                ]
            }
        });
        let probe_path = fx.path().join("probe_d0mpYS2ec9Q.json");
        fs::write(&probe_path, serde_json::to_vec(&probe_json).unwrap()).unwrap();

        let auto_en_path = fx.path().join("auto_en.json3");
        fs::write(
            &auto_en_path,
            r#"{"events":[{"tStartMs":500,"dDurationMs":3000,"segs":[{"utf8":"Original"},{"utf8":" speech","tOffsetMs":600},{"utf8":" track","tOffsetMs":1400}]}]}"#,
        )
        .unwrap();

        let script = format!(
            r#"#!/bin/sh
set -eu
for a in "$@"; do
    printf '%s\n' "$a" >> "{log}"
done
printf '===END===\n' >> "{log}"

is_flat=0
is_sim=0
write_auto=0
out_dir=""
manifest=""
last_arg=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --flat-playlist) is_flat=1 ;;
        --simulate) is_sim=1 ;;
        --write-auto-subs) write_auto=1 ;;
        -P) shift; out_dir="$1" ;;
        --load-info-json) shift; manifest="$1" ;;
        *) last_arg="$1" ;;
    esac
    shift
done

if [ "$is_flat" -eq 1 ]; then
    case "$last_arg" in
        "ytsearch10:Night Shift Demo RekoLab")
            cat "{search}"
            exit 0
            ;;
        *)
            exit 1
            ;;
    esac
fi

if [ "$is_sim" -eq 1 ]; then
    case "$last_arg" in
        "https://www.youtube.com/watch?v=d0mpYS2ec9Q")
            cat "{probe}"
            exit 0
            ;;
        *)
            exit 1
            ;;
    esac
fi

if [ -n "$manifest" ] && [ "$write_auto" -eq 1 ]; then
    if grep -q '"automatic_captions":' "$manifest" && grep -q '"0":\[{{"ext":"json3","url":"[^"]*fixture=auto_en' "$manifest"; then
        cp "{auto_en}" "$out_dir/sub.0.json3"
        exit 0
    fi
fi
exit 1
"#,
            log = log_file.display(),
            search = search_path.display(),
            probe = probe_path.display(),
            auto_en = auto_en_path.display(),
        );
        let mock_bin = write_executable_script(fx.path(), "mock-yt-dlp-search", &script);
        let _guard = with_test_ytdlp(&mock_bin, Some(vec![String::from("sk")]));
        let cancelled = AtomicBool::new(false);

        // Browser tab without `xesam:url` (Brave / Chromium behavior).
        let browser_info = MediaInfo {
            title: String::from("(3) Night Shift Demo - YouTube"),
            artist: String::from("RekoLab"),
            album: String::new(),
            url: String::new(),
            length_us: Some(563_900_000),
            is_browser: true,
        };

        let loaded = load_with_hint_and_options(&browser_info, &SubtitleSourceHint::Auto, &cancelled);
        assert!(loaded.matched_video);
        assert_eq!(loaded.duration_us, Some(564_000_000));
        assert_eq!(
            loaded.active_source,
            Some(SubtitleSourceHint::Language(String::from("en")))
        );
        assert_eq!(loaded.options.len(), 1);
        assert_eq!(loaded.options[0].label, "EN (Auto)");
        let cues = loaded.cues.expect("original auto captions should load");
        assert_span_invariants(&cues);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Original speech track");
        assert_eq!(cues[0].spans.len(), 3);

        let invocations = parse_invocation_log(&log_file);
        assert_eq!(invocations.len(), 3); // search + probe + auto download
        assert_ytdlp_invocations_safe(&invocations);
        assert!(invocations[0].iter().any(|a| a == "--flat-playlist"));
        assert!(invocations[0].iter().any(|a| a == "--playlist-end"));

        // Non-YouTube music browser tabs (with album) and non-browser missing-URL media must NOT call yt-dlp.
        let browser_music = MediaInfo {
            album: String::from("Some Album"),
            ..browser_info.clone()
        };
        let desktop_music = MediaInfo {
            is_browser: false,
            ..browser_info
        };
        assert!(load_with_hint_and_options(&browser_music, &SubtitleSourceHint::Auto, &cancelled)
            .cues
            .is_none());
        assert!(load_with_hint_and_options(&desktop_music, &SubtitleSourceHint::Auto, &cancelled)
            .cues
            .is_none());
        assert_eq!(parse_invocation_log(&log_file).len(), 3);

        // The channel also has a shorter cut with exactly the same title.
        let short_cut = MediaInfo {
            length_us: Some(120_000_000),
            is_browser: true,
            ..desktop_music
        };
        assert_eq!(
            resolve_youtube_video_id(&short_cut, &cancelled).as_deref(),
            Some("WrongDur999")
        );
        assert_eq!(parse_invocation_log(&log_file).len(), 4);
    }

    #[test]
    fn mocked_ytdlp_e2e_disabled_unavailable_missing_binary_oversize_and_cancellation() {
        let fx = TempDir::create("jamewi-ytdlp-mock-edge").expect("fixture dir");
        let log_file = fx.path().join("invocations.log");
        let temp_dirs_log = fx.path().join("temp_dirs.log");

        let no_caps_probe = fx.path().join("no_caps.json");
        fs::write(
            &no_caps_probe,
            serde_json::to_vec(&json!({
                "id": "NoCaps12345",
                "duration": 120.0,
                "is_live": false,
                "live_status": "not_live",
                "subtitles": null,
                "automatic_captions": {}
            }))
            .unwrap(),
        )
        .unwrap();

        let live_probe = fx.path().join("live.json");
        fs::write(
            &live_probe,
            serde_json::to_vec(&json!({
                "id": "LiveVid1234",
                "duration": 120.0,
                "is_live": true,
                "live_status": "is_live",
                "subtitles": {
                    "en": [{ "ext": "vtt", "url": "https://www.youtube.com/api/timedtext?v=LiveVid1234&lang=en" }]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let oversize_probe = fx.path().join("oversize.json");
        fs::write(
            &oversize_probe,
            serde_json::to_vec(&json!({
                "id": "OverSize123",
                "duration": 120.0,
                "is_live": false,
                "subtitles": {
                    "en": [{ "ext": "vtt", "url": "https://www.youtube.com/api/timedtext?v=OverSize123&lang=en&fixture=oversize" }]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let script = format!(
            r#"#!/bin/sh
set -eu
for a in "$@"; do
    printf '%s\n' "$a" >> "{log}"
done
printf '===END===\n' >> "{log}"

out_dir=""
manifest=""
last_arg=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -P) shift; out_dir="$1" ;;
        --load-info-json) shift; manifest="$1" ;;
        *) last_arg="$1" ;;
    esac
    shift
done

if [ -n "$manifest" ]; then
    printf '%s\n' "$out_dir" >> "{temp_dirs}"
    if grep -q 'fixture=oversize' "$manifest"; then
        truncate -s 4194320 "$out_dir/sub.0.vtt"
        exit 0
    fi
    exit 1
fi

case "$last_arg" in
    "https://www.youtube.com/watch?v=NoCaps12345") cat "{no_caps}"; exit 0 ;;
    "https://www.youtube.com/watch?v=LiveVid1234") cat "{live}"; exit 0 ;;
    "https://www.youtube.com/watch?v=OverSize123") cat "{oversize}"; exit 0 ;;
    "https://www.youtube.com/watch?v=SlowVid1234") sleep 10; exit 0 ;;
    *) exit 1 ;;
esac
"#,
            log = log_file.display(),
            temp_dirs = temp_dirs_log.display(),
            no_caps = no_caps_probe.display(),
            live = live_probe.display(),
            oversize = oversize_probe.display(),
        );
        let mock_bin = write_executable_script(fx.path(), "mock-yt-dlp-edge", &script);

        {
            let _guard = with_test_ytdlp(&mock_bin, Some(vec![String::from("en")]));
            let cancelled = AtomicBool::new(false);

            // 1. Disabled mode skips yt-dlp completely for both direct URL and browser missing-URL.
            let url_disabled = load_with_hint_and_options(
                &media_info("https://www.youtube.com/watch?v=NoCaps12345"),
                &SubtitleSourceHint::Disabled,
                &cancelled,
            );
            assert!(url_disabled.cues.is_none());
            assert!(url_disabled.options.is_empty());
            assert!(url_disabled.matched_video);

            let browser_disabled = load_with_hint_and_options(
                &MediaInfo {
                    title: String::from("Some Video"),
                    artist: String::from("Some Channel"),
                    album: String::new(),
                    url: String::new(),
                    length_us: Some(120_000_000),
                    is_browser: true,
                },
                &SubtitleSourceHint::Disabled,
                &cancelled,
            );
            assert!(browser_disabled.cues.is_none());
            assert!(browser_disabled.options.is_empty());
            assert!(
                parse_invocation_log(&log_file).is_empty(),
                "disabled mode must not invoke yt-dlp"
            );

            // 2. Unavailable captions fail safely after probing (no download call).
            let no_caps = load_with_hint_and_options(
                &media_info("https://www.youtube.com/watch?v=NoCaps12345"),
                &SubtitleSourceHint::Auto,
                &cancelled,
            );
            assert!(no_caps.matched_video);
            assert!(no_caps.cues.is_none());
            assert!(no_caps.options.is_empty());
            assert_eq!(no_caps.duration_us, Some(120_000_000));
            assert_eq!(parse_invocation_log(&log_file).len(), 1);

            // 3. Live stream is rejected safely in Rust defense-in-depth without downloading.
            let live = load_with_hint_and_options(
                &media_info("https://www.youtube.com/watch?v=LiveVid1234"),
                &SubtitleSourceHint::Auto,
                &cancelled,
            );
            assert!(live.cues.is_none());
            assert!(live.options.is_empty());
            assert_eq!(parse_invocation_log(&log_file).len(), 2);

            // 4. Oversized subtitle file (> MAX_SUBTITLE_BYTES) is rejected and temp dir removed.
            let oversize = load_with_hint_and_options(
                &media_info("https://www.youtube.com/watch?v=OverSize123"),
                &SubtitleSourceHint::Auto,
                &cancelled,
            );
            assert!(oversize.cues.is_none());
            for dir in fs::read_to_string(&temp_dirs_log)
                .unwrap()
                .lines()
                .filter(|l| !l.is_empty())
            {
                assert!(!Path::new(dir).exists(), "oversize temp dir leaked: {dir}");
            }

            // 5. Cancellation kills a sleeping yt-dlp process promptly.
            let cancel_flag = std::sync::Arc::new(AtomicBool::new(false));
            let cancel_trigger = cancel_flag.clone();
            let killer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                cancel_trigger.store(true, Ordering::Release);
            });
            let started = std::time::Instant::now();
            let cancelled_res = load_with_hint_and_options(
                &media_info("https://www.youtube.com/watch?v=SlowVid1234"),
                &SubtitleSourceHint::Auto,
                &cancel_flag,
            );
            killer.join().unwrap();
            assert!(cancelled_res.cues.is_none());
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "cancellation should terminate yt-dlp promptly, took {:?}",
                started.elapsed()
            );
        }

        // 6. Missing yt-dlp binary fails safely for both direct URL and missing-URL browser info.
        {
            let _guard = with_test_ytdlp(
                fx.path().join("definitely-missing-yt-dlp"),
                Some(vec![String::from("en")]),
            );
            let cancelled = AtomicBool::new(false);
            let missing_url_res = load_with_hint_and_options(
                &media_info("https://www.youtube.com/watch?v=BcXNN7C7xIQ"),
                &SubtitleSourceHint::Auto,
                &cancelled,
            );
            assert!(missing_url_res.cues.is_none());
            assert!(missing_url_res.matched_video);

            let missing_search_res = load_with_hint_and_options(
                &MediaInfo {
                    title: String::from("Missing Tool Video"),
                    artist: String::from("Channel"),
                    album: String::new(),
                    url: String::new(),
                    length_us: Some(120_000_000),
                    is_browser: true,
                },
                &SubtitleSourceHint::Auto,
                &cancelled,
            );
            assert!(missing_search_res.cues.is_none());
        }
    }
}
