//! Timed text is always evaluated on the media clock. Source discovery runs on
//! one cancellable worker, so skipping a track also stops its subprocesses.
use std::collections::VecDeque;
use std::io::{self, Read};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use futures_channel::oneshot;

use crate::{lrclib, subtitles};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SubtitleSourceHint {
    /// Player does not report subtitle selection; discover automatically.
    #[default]
    Auto,
    /// Player explicitly disabled or hid subtitles.
    Disabled,
    /// Player selected an embedded subtitle stream in the local container (`ffprobe` stream index).
    EmbeddedStream {
        ff_index: usize,
        lang: Option<String>,
    },
    /// Player loaded an external local subtitle file (any filename).
    ExternalFile(PathBuf),
    /// Player selected a subtitle language on a remote/streamed source.
    Language(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubtitleHint {
    pub source: SubtitleSourceHint,
    /// Subtitle delay in microseconds (positive shows subtitles later).
    pub delay_us: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptionOption {
    pub source: SubtitleSourceHint,
    /// Short uppercase badge rendered inside the expanded caption-switcher button (e.g. "EN", "SK").
    pub badge: String,
    /// Descriptive label for accessibility / status.
    pub label: String,
}

pub fn format_caption_badge(lang: Option<&str>, fallback_index: usize) -> String {
    if let Some(raw) = lang {
        if let Some(norm) = subtitles::normalize_lang_code(raw) {
            return norm.to_ascii_uppercase();
        }
        let cleaned: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(3)
            .collect();
        if cleaned.len() >= 2 {
            return cleaned.to_ascii_uppercase();
        }
    }
    format!("#{}", fallback_index + 1)
}

pub fn deduplicate_caption_badges(options: &mut [CaptionOption]) {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for opt in options.iter_mut() {
        let base = opt.badge.clone();
        let entry = counts.entry(base.clone()).or_insert(0);
        *entry += 1;
        if *entry > 1 {
            opt.badge = format!("{base}{}", *entry);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub url: String,
    pub length_us: Option<u64>,
    pub is_browser: bool,
}

impl MediaInfo {
    pub fn local_path(&self) -> Option<PathBuf> {
        if self.url.contains('\0') {
            return None;
        }
        let path = if Path::new(&self.url).is_absolute() {
            PathBuf::from(&self.url)
        } else {
            let (path, host) = gtk::glib::filename_from_uri(&self.url).ok()?;
            if host.is_some_and(|h| !h.is_empty() && !h.eq_ignore_ascii_case("localhost")) {
                return None;
            }
            path
        };
        path.is_absolute().then_some(path)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimedSpan {
    pub start_us: u64,
    pub end_us: u64,
    /// UTF-8 byte range in the displayed line, as used by Pango.
    pub bytes: Range<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start_us: u64,
    pub end_us: u64,
    pub text: String,
    pub spans: Vec<TimedSpan>,
}

/// How early a line takes the middle before it is sung.
pub const LINE_LEAD_US: u64 = 220_000;
/// A silence between two lines of a song that is long enough to show as a pause.
const PAUSE_US: u64 = 2_000_000;
/// How long a sung line stays in the middle before a pause takes over.
const PAUSE_DELAY_US: u64 = 300_000;

/// One row of the lyrics: a line, or the pause between two lines of a song.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Cue(usize),
    Pause { from_us: u64, to_us: u64 },
}

#[derive(Debug)]
pub struct Timeline {
    cues: Vec<Cue>,
    // Subtitles can overlap. This bounds a backwards search to just the cues
    // that might still be visible, even hours into a movie.
    latest_ends: Vec<u64>,
    rows: Vec<Row>,
    /// The row of every cue.
    cue_rows: Vec<usize>,
    /// Lyrics of a song, whose longer silences are rows of their own.
    song: bool,
}

impl Timeline {
    fn build(cues: Vec<Cue>, latest_ends: Vec<u64>, song: bool) -> Self {
        let mut rows = Vec::with_capacity(cues.len());
        let mut cue_rows = Vec::with_capacity(cues.len());
        for (i, cue) in cues.iter().enumerate() {
            if let Some(&end) = i.checked_sub(1).and_then(|before| latest_ends.get(before))
                && song
                && cue.start_us.saturating_sub(end) >= PAUSE_US
            {
                rows.push(Row::Pause {
                    from_us: end + PAUSE_DELAY_US,
                    to_us: cue.start_us - LINE_LEAD_US,
                });
            }
            cue_rows.push(rows.len());
            rows.push(Row::Cue(i));
        }
        Self {
            cues,
            latest_ends,
            rows,
            cue_rows,
            song,
        }
    }

    /// Show the longer silences of a song. Subtitles go quiet all the time, so they stay without.
    pub fn with_pauses(self) -> Self {
        Self::build(self.cues, self.latest_ends, true)
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The row in the middle at `pos`, see [`Self::display_focus_index`].
    pub fn row_at(&self, pos: u64, lead_us: u64) -> usize {
        let row = self.cue_rows[self.display_focus_index(pos, lead_us)];
        match self.rows.get(row + 1) {
            Some(Row::Pause { from_us, .. }) if pos >= *from_us => row + 1,
            _ => row,
        }
    }

    pub fn new(mut cues: Vec<Cue>) -> Option<Self> {
        cues.retain(|c| c.end_us > c.start_us && !c.text.trim().is_empty() && c.text.len() <= 8192);
        if cues.is_empty() {
            return None;
        }
        cues.sort_by_key(|c| c.start_us);
        let mut latest_ends = Vec::with_capacity(cues.len());
        let mut end = 0;
        for cue in &mut cues {
            // Keep the byte offsets while presenting a single paragraph to Pango.
            if cue.text.bytes().any(|b| b.is_ascii_control()) {
                cue.text = cue.text.replace(|c: char| c.is_ascii_control(), " ");
            }
            let mut last_time = cue.start_us;
            let mut last_byte = 0;
            let valid = cue.spans.iter().all(|s| {
                let ok = s.start_us >= last_time
                    && s.end_us > s.start_us
                    && s.end_us <= cue.end_us
                    && s.bytes.start >= last_byte
                    && !s.bytes.is_empty()
                    && cue.text.get(s.bytes.clone()).is_some();
                last_time = s.end_us;
                last_byte = s.bytes.end;
                ok
            });
            if !valid {
                cue.spans.clear();
            }
            end = end.max(cue.end_us);
            latest_ends.push(end);
        }
        Some(Self::build(cues, latest_ends, false))
    }

    pub fn len(&self) -> usize {
        self.cues.len()
    }

    pub fn get(&self, index: usize) -> Option<&Cue> {
        self.cues.get(index)
    }

    pub fn at_index(&self, pos: u64) -> Option<usize> {
        let first = self.latest_ends.partition_point(|&end| end <= pos);
        let past = self.cues.partition_point(|c| c.start_us <= pos);
        (first..past).rev().find(|&i| self.cues[i].end_us > pos)
    }

    pub fn at(&self, pos: u64) -> Option<&Cue> {
        self.at_index(pos).map(|i| &self.cues[i])
    }

    /// Index of the verse displayed at `pos`: the active cue if one covers `pos`,
    /// otherwise the most recently started cue (holding cleanly through gaps),
    /// or cue `0` before the first verse begins.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn focus_index(&self, pos: u64) -> usize {
        if let Some(i) = self.at_index(pos) {
            return i;
        }
        let past = self.cues.partition_point(|c| c.start_us <= pos);
        past.saturating_sub(1)
    }

    /// Index of the verse centered for rendering at `pos`, beginning to scroll toward
    /// an upcoming cue up to `lead_us` before its start while never leaving an active cue early.
    pub fn display_focus_index(&self, pos: u64, lead_us: u64) -> usize {
        if let Some(i) = self.at_index(pos) {
            return i;
        }
        let next = self.cues.partition_point(|c| c.start_us <= pos);
        if next < self.cues.len() && self.cues[next].start_us.saturating_sub(pos) <= lead_us {
            next
        } else {
            next.saturating_sub(1)
        }
    }

    /// Returns a copy of this timeline shifted by `delay_us` (positive delays cues later,
    /// negative advances cues earlier, clamping at `0` and dropping cues that end at or before `0`).
    pub fn shifted(&self, delay_us: i64) -> Option<Self> {
        if delay_us == 0 {
            return Some(Self::build(
                self.cues.clone(),
                self.latest_ends.clone(),
                self.song,
            ));
        }
        let shift = |t: u64| -> Option<u64> {
            if delay_us >= 0 {
                Some(t.saturating_add(delay_us as u64))
            } else {
                let d = delay_us.unsigned_abs();
                (t > d).then(|| t - d)
            }
        };
        let shift_clamp = |t: u64| -> u64 {
            if delay_us >= 0 {
                t.saturating_add(delay_us as u64)
            } else {
                t.saturating_sub(delay_us.unsigned_abs())
            }
        };
        let mut out = Vec::with_capacity(self.cues.len());
        let mut latest_ends = Vec::with_capacity(self.cues.len());
        let mut max_end = 0_u64;
        for cue in &self.cues {
            let Some(end_us) = shift(cue.end_us) else {
                continue;
            };
            let start_us = shift_clamp(cue.start_us);
            if end_us <= start_us {
                continue;
            }
            let spans = if cue.spans.is_empty() {
                Vec::new()
            } else {
                cue.spans
                    .iter()
                    .filter_map(|s| {
                        let s_end = shift(s.end_us)?.min(end_us);
                        let s_start = shift_clamp(s.start_us).clamp(start_us, s_end);
                        (s_end > s_start).then(|| TimedSpan {
                            start_us: s_start,
                            end_us: s_end,
                            bytes: s.bytes.clone(),
                        })
                    })
                    .collect()
            };
            max_end = max_end.max(end_us);
            latest_ends.push(max_end);
            out.push(Cue {
                start_us,
                end_us,
                text: cue.text.clone(),
                spans,
            });
        }
        (!out.is_empty()).then(|| Self::build(out, latest_ends, self.song))
    }
}

pub fn shift_timeline(timeline: &Rc<Timeline>, delay_us: i64) -> Option<Rc<Timeline>> {
    if delay_us == 0 {
        Some(timeline.clone())
    } else {
        timeline.shifted(delay_us).map(Rc::new)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    pub track_key: String,
    pub media: MediaInfo,
    pub subtitle_source: SubtitleSourceHint,
    pub written_lyrics: Arc<str>,
}

impl Request {
    fn same_without_length(&self, other: &Self) -> bool {
        self.track_key == other.track_key
            && self.subtitle_source == other.subtitle_source
            && self.written_lyrics == other.written_lyrics
            && self.media.title == other.media.title
            && self.media.artist == other.media.artist
            && self.media.album == other.media.album
            && self.media.url == other.media.url
            && self.media.is_browser == other.media.is_browser
    }
}

#[derive(Debug, Default)]
pub struct ResolveOutcome {
    pub timeline: Option<Timeline>,
    pub plain_lyrics: Option<Arc<str>>,
    pub options: Vec<CaptionOption>,
    pub active_source: Option<SubtitleSourceHint>,
    pub catalog_duration_us: Option<u64>,
}

fn resolve(request: &Request, cancelled: &AtomicBool) -> ResolveOutcome {
    let media = &request.media;
    let sub_loaded =
        subtitles::load_with_hint_and_options(media, &request.subtitle_source, cancelled);
    if request.subtitle_source == SubtitleSourceHint::Disabled {
        // Disabled mode discovers local tracks only and skips online lyrics too.
        return ResolveOutcome {
            options: sub_loaded.options,
            ..Default::default()
        };
    }
    if let Some(timeline) = sub_loaded.cues.and_then(Timeline::new) {
        return ResolveOutcome {
            timeline: Some(timeline),
            options: sub_loaded.options,
            active_source: sub_loaded.active_source,
            catalog_duration_us: sub_loaded.duration_us,
            ..Default::default()
        };
    }
    let discovered_options = sub_loaded.options;
    let mut catalog_duration_us = sub_loaded.duration_us;
    let matched_video = sub_loaded.matched_video;
    if cancelled.load(Ordering::Relaxed) {
        return ResolveOutcome::default();
    }
    let mut plain = None;
    if !matched_video
        && !subtitles::is_video(media)
        && !media.title.trim().is_empty()
        && (!media.artist.trim().is_empty()
            || !media.album.trim().is_empty()
            || media.url.starts_with("spotify:track:")
            || media.url.starts_with("https://music.apple.com/"))
    {
        let lookup = lrclib::lookup_detailed(media, cancelled);
        if catalog_duration_us.is_none() {
            catalog_duration_us = lookup.duration_us;
        }
        match lookup.lyrics {
            lrclib::Lyrics::Timed(cues) => {
                if let Some(timeline) = Timeline::new(cues).map(Timeline::with_pauses) {
                    return ResolveOutcome {
                        timeline: Some(timeline),
                        options: discovered_options,
                        active_source: None,
                        catalog_duration_us,
                        ..Default::default()
                    };
                }
            }
            lrclib::Lyrics::Plain(text) => plain = Some(text),
            lrclib::Lyrics::Unavailable => {}
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return ResolveOutcome::default();
    }
    let has_local_file = media.local_path().is_some_and(|p| p.is_file());
    let written = request.written_lyrics.trim();
    let lyrics = if !written.is_empty() {
        Some(Arc::from(written))
    } else {
        plain
            .or_else(|| {
                has_local_file
                    .then(|| embedded_lyrics(media, cancelled))
                    .flatten()
            })
            .map(Arc::from)
    };
    let plain_lyrics = lyrics.filter(|_| !cancelled.load(Ordering::Relaxed));
    ResolveOutcome {
        timeline: None,
        plain_lyrics,
        options: discovered_options,
        active_source: None,
        catalog_duration_us,
    }
}

fn embedded_lyrics(media: &MediaInfo, cancelled: &AtomicBool) -> Option<String> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "format_tags:stream_tags",
        "-of",
        "json",
        "-i",
    ])
    .arg(media.local_path()?);
    let output = run_output(&mut cmd, cancelled, Duration::from_secs(5), 512 * 1024)?;
    let metadata: serde_json::Value = serde_json::from_slice(&output).ok()?;
    std::iter::once(&metadata["format"])
        .chain(metadata["streams"].as_array().into_iter().flatten())
        .filter_map(|s| s["tags"].as_object())
        .flat_map(|tags| tags.iter())
        .find_map(|(k, v)| {
            let k = k.to_ascii_lowercase();
            let text = v.as_str()?.trim();
            ((!text.is_empty() && text.len() <= 256 * 1024)
                && (matches!(k.as_str(), "lyrics" | "unsyncedlyrics" | "unsynced lyrics")
                    || k.starts_with("lyrics-")))
            .then(|| text.to_owned())
        })
}

struct Job {
    request: Request,
    cancelled: Arc<AtomicBool>,
    reply: oneshot::Sender<ResolveOutcome>,
}

pub struct Pending {
    pub cancelled: Arc<AtomicBool>,
    pub result: oneshot::Receiver<ResolveOutcome>,
}

struct CacheEntry {
    request: Request,
    timeline: Option<Rc<Timeline>>,
    plain_lyrics: Option<Arc<str>>,
    options: Vec<CaptionOption>,
    active_source: Option<SubtitleSourceHint>,
    catalog_duration_us: Option<u64>,
}

pub struct Loader {
    current: Option<Request>,
    pub timeline: Option<Rc<Timeline>>,
    pub plain_lyrics: Option<Arc<str>>,
    pub options: Vec<CaptionOption>,
    pub active_source: Option<SubtitleSourceHint>,
    pub catalog_duration_us: Option<u64>,
    pending: Option<Arc<AtomicBool>>,
    cache: VecDeque<CacheEntry>,
    jobs: Option<mpsc::Sender<Job>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Loader {
    pub fn new() -> Self {
        Self {
            current: None,
            timeline: None,
            plain_lyrics: None,
            options: Vec::new(),
            active_source: None,
            catalog_duration_us: None,
            pending: None,
            cache: VecDeque::new(),
            jobs: None,
            worker: None,
        }
    }

    fn ensure_worker(&mut self) -> Option<&mpsc::Sender<Job>> {
        if self.jobs.is_none() {
            let (jobs, receiver) = mpsc::channel::<Job>();
            let worker = thread::spawn(move || {
                for job in receiver {
                    if !job.cancelled.load(Ordering::Relaxed) {
                        let _ = job.reply.send(resolve(&job.request, &job.cancelled));
                    }
                }
            });
            self.jobs = Some(jobs);
            self.worker = Some(worker);
        }
        self.jobs.as_ref()
    }

    pub fn select(&mut self, next: Option<Request>) -> Option<Pending> {
        if self.current == next {
            return None;
        }
        // Keep an in-flight or already-resolved request alive across minor container/MSE
        // duration refinements or catalog-duration adoption on the same track.
        if let (Some(cur), Some(req)) = (&self.current, &next) {
            if cur.same_without_length(req) {
                let minor_len_jitter = cur
                    .media
                    .length_us
                    .zip(req.media.length_us)
                    .is_some_and(|(a, b)| a.abs_diff(b) <= 5_000_000);
                let adopted_catalog = self.pending.is_none()
                    && self.catalog_duration_us.is_some()
                    && (req.media.length_us == self.catalog_duration_us
                        || req.media.length_us.is_none());
                let keep_resolved = self.pending.is_none()
                    && (self.timeline.is_some() || self.plain_lyrics.is_some())
                    && (minor_len_jitter || req.media.length_us.is_none());
                let keep_inflight = self.pending.is_some() && minor_len_jitter;

                if adopted_catalog || keep_resolved || keep_inflight {
                    if self.pending.is_none() {
                        if let Some(last) = self.cache.back_mut() {
                            if last.request.same_without_length(req) {
                                last.request = req.clone();
                            }
                        }
                    }
                    self.current = next;
                    return None;
                }
            }
        }
        let same_track = self
            .current
            .as_ref()
            .zip(next.as_ref())
            .is_some_and(|(a, b)| a.track_key == b.track_key);
        self.cancel();
        self.current = next;
        self.timeline = None;
        self.plain_lyrics = None;
        self.active_source = None;
        self.catalog_duration_us = None;
        if !same_track {
            self.options.clear();
        }
        let request = self.current.as_ref()?;
        if request.subtitle_source == SubtitleSourceHint::Disabled
            && request.media.local_path().is_none()
        {
            return None;
        }
        if let Some(i) = self.cache.iter().position(|e| {
            &e.request == request
                || (e.request.same_without_length(request)
                    && (request.media.length_us == e.catalog_duration_us
                        || e.request
                            .media
                            .length_us
                            .zip(request.media.length_us)
                            .is_some_and(|(a, b)| a.abs_diff(b) <= 5_000_000)))
        }) {
            let entry = self.cache.remove(i)?;
            self.timeline = entry.timeline.clone();
            self.plain_lyrics = entry.plain_lyrics.clone();
            if !entry.options.is_empty() {
                self.options = entry.options.clone();
            }
            self.active_source = entry.active_source.clone();
            self.catalog_duration_us = entry.catalog_duration_us;
            self.cache.push_back(entry);
            return None;
        }
        let req_clone = request.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, result) = oneshot::channel();
        self.ensure_worker()?
            .send(Job {
                request: req_clone,
                cancelled: cancelled.clone(),
                reply,
            })
            .ok()?;
        self.pending = Some(cancelled.clone());
        Some(Pending { cancelled, result })
    }

    pub fn finish(&mut self, token: &Arc<AtomicBool>, result: ResolveOutcome) -> bool {
        if !self.pending.as_ref().is_some_and(|p| Arc::ptr_eq(p, token)) {
            return false;
        }
        self.pending = None;
        self.timeline = result.timeline.map(Rc::new);
        self.plain_lyrics = result.plain_lyrics;
        let options_changed = !result.options.is_empty() && self.options != result.options;
        if !result.options.is_empty() {
            self.options = result.options;
        }
        self.active_source = result.active_source;
        self.catalog_duration_us = result.catalog_duration_us;
        let has_lyrics_or_captions = self.timeline.is_some() || self.plain_lyrics.is_some();
        if let Some(key) = self.current.as_ref().filter(|_| has_lyrics_or_captions) {
            if self.cache.len() == 8 {
                self.cache.pop_front();
            }
            self.cache.push_back(CacheEntry {
                request: key.clone(),
                timeline: self.timeline.clone(),
                plain_lyrics: self.plain_lyrics.clone(),
                options: self.options.clone(),
                active_source: self.active_source.clone(),
                catalog_duration_us: self.catalog_duration_us,
            });
        }
        has_lyrics_or_captions || options_changed || self.catalog_duration_us.is_some()
    }

    fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.store(true, Ordering::Relaxed);
        }
    }

    pub fn shutdown(&mut self) {
        self.cancel();
        self.jobs.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Read a bounded pipe without blocking on a silent child. A decoder or external
/// helper can have children of its own, so cancel the process group before reaping.
pub fn run_output(
    cmd: &mut Command,
    cancelled: &AtomicBool,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    cmd.stderr(Stdio::null());
    run_with_stdout(cmd, cancelled, timeout, max_bytes)
}

pub fn run_with_stdout(
    cmd: &mut Command,
    cancelled: &AtomicBool,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let mut child = cmd.process_group(0).stdout(Stdio::piped()).spawn().ok()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let fd = stdout.as_raw_fd();
    // SAFETY: stdout owns fd for the entire read loop. Only the read end is modified.
    let nonblocking = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    let start = Instant::now();
    let mut output = Vec::new();
    let mut buf = [0; 16384];
    while nonblocking && !cancelled.load(Ordering::Relaxed) {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        match stdout.read(&mut buf) {
            Ok(0) => match child.try_wait() {
                Ok(Some(status)) => return status.success().then_some(output),
                Ok(None) => {}
                Err(_) => break,
            },
            Ok(n) => {
                if n > max_bytes.saturating_sub(output.len()) {
                    break;
                }
                output.extend_from_slice(&buf[..n]);
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
        let wait_ms = remaining.as_millis().clamp(1, 25) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack-allocated `pollfd` covering `fd`, which stays open until `stdout` drops.
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
    // SAFETY: the unreaped child is the leader of the new process group above.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start_us: u64, end_us: u64, text: &str) -> Cue {
        Cue {
            start_us,
            end_us,
            text: text.into(),
            spans: Vec::new(),
        }
    }

    #[test]
    fn untimed_streaming_lyrics_are_resolved_cached_and_cleared_on_track_change() {
        let request = Request {
            track_key: "stream".into(),
            media: MediaInfo::default(),
            subtitle_source: SubtitleSourceHint::Auto,
            written_lyrics: "First verse\n\nSecond verse".into(),
        };
        let mut loader = Loader::new();
        let pending = loader.select(Some(request.clone())).unwrap();
        let result = resolve(&request, &pending.cancelled);
        assert!(result.timeline.is_none());
        assert_eq!(
            result.plain_lyrics.as_deref(),
            Some(request.written_lyrics.as_ref())
        );
        assert!(loader.finish(&pending.cancelled, result));

        loader.select(None);
        assert!(loader.plain_lyrics.is_none());
        assert!(loader.select(Some(request.clone())).is_none());
        assert_eq!(
            loader.plain_lyrics.as_deref(),
            Some(request.written_lyrics.as_ref())
        );

        let next = Request {
            track_key: "another".into(),
            ..request
        };
        assert!(loader.select(Some(next)).is_some());
        assert!(loader.plain_lyrics.is_none());
    }

    #[test]
    fn seeking_through_overlapping_cues_and_gaps() {
        let t = Timeline::new(vec![
            line(40, 45, "second"),
            line(10, 30, "first"),
            line(15, 20, "overlap"),
        ])
        .unwrap();
        for (pos, expected) in [
            (0, None),
            (40, Some("second")),
            (15, Some("overlap")),
            (20, Some("first")),
            (30, None),
            (45, None),
        ] {
            assert_eq!(t.at(pos).map(|c| c.text.as_str()), expected);
        }
        // Display focus stays on lyrics before the first cue, across gaps, and after the last cue.
        for (pos, expected_idx) in [(0, 0), (10, 0), (15, 1), (25, 0), (35, 1), (40, 2), (60, 2)] {
            assert_eq!(t.focus_index(pos), expected_idx);
        }
    }

    #[test]
    fn invalid_byte_offsets_degrade_to_line_only_and_gaps_hold_the_fill() {
        let mut bad = line(0, 100, "žaba");
        bad.spans = vec![TimedSpan {
            start_us: 0,
            end_us: 50,
            bytes: 1..4,
        }];
        let mut good = line(100, 210, "long note");
        good.spans = vec![
            TimedSpan {
                start_us: 105,
                end_us: 115,
                bytes: 0..4,
            },
            TimedSpan {
                start_us: 150,
                end_us: 200,
                bytes: 5..9,
            },
        ];
        let t = Timeline::new(vec![bad, good]).unwrap();
        assert!(t.at(13).unwrap().spans.is_empty());
        assert_eq!(t.at(100).unwrap().spans.len(), 2);
    }

    #[test]
    fn only_songs_show_their_longer_silences_as_rows() {
        let cues = || {
            vec![
                line(0, 3_000_000, "first"),
                line(3_500_000, 5_000_000, "second"),
                line(10_000_000, 12_000_000, "third"),
            ]
        };
        let subtitles = Timeline::new(cues()).unwrap();
        assert_eq!(subtitles.rows(), [Row::Cue(0), Row::Cue(1), Row::Cue(2)]);

        let song = Timeline::new(cues()).unwrap().with_pauses();
        let pause = Row::Pause { from_us: 5_300_000, to_us: 9_780_000 };
        assert_eq!(song.rows(), [Row::Cue(0), Row::Cue(1), pause, Row::Cue(2)]);
        for (pos, row) in [
            (0, 0),
            (3_300_000, 1),
            (5_200_000, 1),
            (5_300_000, 2),
            (9_779_999, 2),
            (9_780_000, 3),
            (60_000_000, 3),
        ] {
            assert_eq!(song.row_at(pos, LINE_LEAD_US), row, "at {pos}");
        }

        // Moving the lyrics in time takes the pauses along.
        let later = song.shifted(1_000_000).unwrap();
        assert_eq!(later.rows()[2], Row::Pause { from_us: 6_300_000, to_us: 10_780_000 });
        assert_eq!(song.shifted(0).unwrap().rows(), song.rows());
    }

    #[test]
    fn a_late_reply_cannot_replace_the_selected_recording() {
        let mut loader = Loader::new();
        let request = |id: &str| {
            Some(Request {
                track_key: id.into(),
                media: MediaInfo::default(),
                subtitle_source: SubtitleSourceHint::Auto,
                written_lyrics: "".into(),
            })
        };
        let a = loader.select(request("a")).unwrap();
        let b = loader.select(request("b")).unwrap();
        assert!(a.cancelled.load(Ordering::Relaxed));
        assert!(!loader.finish(
            &a.cancelled,
            ResolveOutcome {
                timeline: Timeline::new(vec![line(0, 10, "stale")]),
                ..Default::default()
            }
        ));
        assert!(loader.finish(
            &b.cancelled,
            ResolveOutcome {
                timeline: Timeline::new(vec![line(0, 10, "current")]),
                ..Default::default()
            }
        ));
        loader.select(None);
        assert!(loader.select(request("b")).is_none());
        assert_eq!(
            loader.timeline.as_ref().unwrap().at(2).unwrap().text,
            "current"
        );
    }

    #[test]
    fn timeline_shifted_applies_positive_and_negative_subtitle_delay() {
        let mut cue = line(2_000_000, 5_000_000, "hello world");
        cue.spans = vec![
            TimedSpan {
                start_us: 2_000_000,
                end_us: 3_000_000,
                bytes: 0..5,
            },
            TimedSpan {
                start_us: 3_500_000,
                end_us: 5_000_000,
                bytes: 6..11,
            },
        ];
        let tl = Timeline::new(vec![line(500_000, 1_500_000, "early"), cue]).unwrap();

        // Positive delay (+1.5s) moves cues later.
        let delayed = tl.shifted(1_500_000).unwrap();
        assert_eq!(delayed.get(0).unwrap().start_us, 2_000_000);
        assert_eq!(delayed.get(0).unwrap().end_us, 3_000_000);
        assert_eq!(delayed.get(1).unwrap().start_us, 3_500_000);
        assert_eq!(delayed.get(1).unwrap().spans[0].start_us, 3_500_000);
        assert_eq!(delayed.get(1).unwrap().spans[1].end_us, 6_500_000);

        // Negative delay (-2.5s) drops the first cue and clamps the second cue start to 0.
        let earlier = tl.shifted(-2_500_000).unwrap();
        assert_eq!(earlier.len(), 1);
        assert_eq!(earlier.get(0).unwrap().text, "hello world");
        assert_eq!(earlier.get(0).unwrap().start_us, 0);
        assert_eq!(earlier.get(0).unwrap().end_us, 2_500_000);
        assert_eq!(earlier.get(0).unwrap().spans.len(), 2);
        assert_eq!(earlier.get(0).unwrap().spans[0].start_us, 0);
        assert_eq!(earlier.get(0).unwrap().spans[0].end_us, 500_000);
    }

    #[test]
    fn loader_adopts_resolved_catalog_duration_without_refetching() {
        let mut loader = Loader::new();
        let make_req = |length_us: Option<u64>| Request {
            track_key: ":1.42::TrackHEX::1".into(),
            media: MediaInfo {
                title: "Tak Sa Mi Zdá".into(),
                artist: "HEX".into(),
                album: "Všetko Najlepšie 2013 - 1992".into(),
                url: String::new(),
                length_us,
                is_browser: false,
            },
            subtitle_source: SubtitleSourceHint::Auto,
            written_lyrics: "".into(),
        };

        let job = loader.select(Some(make_req(None))).unwrap();
        assert!(loader.finish(
            &job.cancelled,
            ResolveOutcome {
                timeline: Timeline::new(vec![line(0, 5_000_000, "verse")]),
                options: Vec::new(),
                active_source: None,
                catalog_duration_us: Some(235_000_000),
                ..Default::default()
            }
        ));
        assert_eq!(loader.catalog_duration_us, Some(235_000_000));

        // Re-emission with resolved 3:55 length keeps loaded timeline without spawning a new job.
        assert!(loader.select(Some(make_req(Some(235_000_000)))).is_none());
        assert!(loader.timeline.is_some());
    }

    #[test]
    fn display_focus_index_anticipates_upcoming_cue_in_gap_without_leaving_active_cue() {
        let t = Timeline::new(vec![
            line(1_000_000, 3_000_000, "first"),
            line(3_500_000, 5_000_000, "second"),
            line(10_000_000, 12_000_000, "third"),
        ])
        .unwrap();
        let lead = 220_000;

        // Long before cue 0 -> stays on cue 0; before cue 0 within lead -> stays on cue 0.
        assert_eq!(t.display_focus_index(0, lead), 0);
        assert_eq!(t.display_focus_index(900_000, lead), 0);

        // Active cue 0 covers up to 2_999_999; never leaves while still active.
        assert_eq!(t.display_focus_index(2_900_000, lead), 0);
        // Back-to-back gap (500ms gap before cue 1 at 3_500_000): holds cue 0 until 3_280_000.
        assert_eq!(t.display_focus_index(3_200_000, lead), 0);
        // Within 220ms of cue 1 -> starts gliding to cue 1.
        assert_eq!(t.display_focus_index(3_280_000, lead), 1);
        assert_eq!(t.display_focus_index(3_400_000, lead), 1);

        // Long gap (5s between cue 1 and cue 2): holds cue 1 during gap, anticipates cue 2 at 9_780_000.
        assert_eq!(t.display_focus_index(6_000_000, lead), 1);
        assert_eq!(t.display_focus_index(9_779_999, lead), 1);
        assert_eq!(t.display_focus_index(9_780_000, lead), 2);
        // After final cue -> holds final cue.
        assert_eq!(t.display_focus_index(15_000_000, lead), 2);
    }

    #[test]
    fn disabled_mode_skips_youtube_requests_and_keeps_local_discovery_working() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = subtitles::TempDir::create("jamewi-captions-disabled").unwrap();
        let dir = fixture.path();

        let log_file = dir.join("ytdlp.log");
        let probe_file = dir.join("probe.json");
        let vtt_file = dir.join("en.vtt");
        std::fs::write(
            &probe_file,
            br#"{"id":"BcXNN7C7xIQ","duration":180,"is_live":false,"subtitles":{"en":[{"ext":"vtt","url":"https://www.youtube.com/api/timedtext?v=BcXNN7C7xIQ&lang=en"}]}}"#,
        )
        .unwrap();
        std::fs::write(
            &vtt_file,
            "WEBVTT\n\n00:01.000 --> 00:03.000\nMocked YouTube caption\n",
        )
        .unwrap();

        let mock_bin = dir.join("mock-yt-dlp");
        std::fs::write(
            &mock_bin,
            format!(
                r#"#!/bin/sh
set -eu
printf 'CALL\n' >> "{log}"
out_dir=""
manifest=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -P) shift; out_dir="$1" ;;
        --load-info-json) shift; manifest="$1" ;;
    esac
    shift
done
if [ -n "$manifest" ]; then
    cp "{vtt}" "$out_dir/sub.0.vtt"
    exit 0
fi
cat "{probe}"
"#,
                log = log_file.display(),
                vtt = vtt_file.display(),
                probe = probe_file.display(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_bin, perms).unwrap();

        let _guard = subtitles::with_test_ytdlp(&mock_bin, Some(vec![String::from("en")]));
        let cancelled = AtomicBool::new(false);
        let mut loader = Loader::new();

        // 1. Disabled mode with a YouTube URL must skip yt-dlp in both resolve() and Loader::select().
        let yt_disabled = Request {
            track_key: "yt::url".into(),
            media: MediaInfo {
                title: "Sample".into(),
                artist: "Channel".into(),
                album: String::new(),
                url: "https://www.youtube.com/watch?v=BcXNN7C7xIQ".into(),
                length_us: Some(180_000_000),
                is_browser: true,
            },
            subtitle_source: SubtitleSourceHint::Disabled,
            written_lyrics: "".into(),
        };
        let res = resolve(&yt_disabled, &cancelled);
        assert!(res.timeline.is_none());
        assert!(res.plain_lyrics.is_none());
        assert!(res.options.is_empty());
        assert!(loader.select(Some(yt_disabled.clone())).is_none());

        // 2. Disabled mode with a browser tab missing xesam:url must also skip yt-dlp completely.
        let browser_disabled = Request {
            track_key: "yt::browser".into(),
            media: MediaInfo {
                title: "Browser Video".into(),
                artist: "Browser Channel".into(),
                album: String::new(),
                url: String::new(),
                length_us: Some(180_000_000),
                is_browser: true,
            },
            subtitle_source: SubtitleSourceHint::Disabled,
            written_lyrics: "".into(),
        };
        let res_browser = resolve(&browser_disabled, &cancelled);
        assert!(res_browser.timeline.is_none());
        assert!(res_browser.options.is_empty());
        assert!(loader.select(Some(browser_disabled)).is_none());
        assert!(
            !log_file.exists(),
            "disabled mode must not invoke yt-dlp for YouTube URLs or missing-URL browser tabs"
        );

        // 3. Disabled mode for a local video still discovers local sidecar options offline.
        let local_video = dir.join("local_clip.mkv");
        let local_sidecar = dir.join("local_clip.en.vtt");
        std::fs::write(&local_video, b"").unwrap();
        std::fs::write(
            &local_sidecar,
            "WEBVTT\n\n00:00.500 --> 00:02.000\nLocal sidecar\n",
        )
        .unwrap();
        let local_disabled = Request {
            track_key: "local::clip".into(),
            media: MediaInfo {
                title: "Local Clip".into(),
                artist: String::new(),
                album: String::new(),
                url: format!("file://{}", local_video.display()),
                length_us: Some(60_000_000),
                is_browser: false,
            },
            subtitle_source: SubtitleSourceHint::Disabled,
            written_lyrics: "".into(),
        };
        let local_res = resolve(&local_disabled, &cancelled);
        assert!(local_res.timeline.is_none());
        assert_eq!(local_res.options.len(), 1);
        assert_eq!(
            local_res.options[0].source,
            SubtitleSourceHint::ExternalFile(local_sidecar)
        );
        assert!(!log_file.exists());

        // 4. Enabling captions resolves via mocked yt-dlp; switching back to Disabled clears the
        //    timeline without another yt-dlp call while retaining discovered options for the track.
        let yt_enabled = Request {
            subtitle_source: SubtitleSourceHint::Auto,
            ..yt_disabled.clone()
        };
        let mut pending = loader.select(Some(yt_enabled)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let enabled_res = loop {
            if let Ok(Some(res)) = pending.result.try_recv() {
                break res;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for caption loader worker"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            enabled_res.timeline.as_ref().unwrap().at(1_500_000).unwrap().text,
            "Mocked YouTube caption"
        );
        assert!(loader.finish(&pending.cancelled, enabled_res));
        let calls_after_enable = std::fs::read_to_string(&log_file).unwrap().lines().count();
        assert_eq!(calls_after_enable, 2); // probe + download

        assert!(loader.select(Some(yt_disabled)).is_none());
        assert!(loader.timeline.is_none());
        assert_eq!(loader.options.len(), 1);
        let calls_after_disable = std::fs::read_to_string(&log_file).unwrap().lines().count();
        assert_eq!(calls_after_disable, 2);
    }
}
