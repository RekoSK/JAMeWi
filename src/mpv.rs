//! Native mpv JSON IPC watcher and lightweight Lua bridge installer for JAMeWi.
//!
//! Upstream `mpv` does not ship with MPRIS2 support out of the box. To make JAMeWi work
//! seamlessly with `mpv` (including exact subtitle track selection, external subtitle files,
//! subtitle visibility, subtitle delay, and live subtitle fallback) without requiring external
//! plugins or system packages:
//!
//! 1. On startup, JAMeWi installs a tiny Lua bridge script (`jamewi.lua`) into the user's mpv
//!    scripts directory (`$MPV_HOME/scripts` or `${XDG_CONFIG_HOME:-$HOME/.config}/mpv/scripts`).
//! 2. The script ignores non-`mpv` libmpv hosts (such as `mpvpaper`) by checking `/proc/self/comm`,
//!    and exposes per-PID IPC sockets under `$XDG_RUNTIME_DIR/jamewi-mpv/` (preserving any
//!    user-configured `input-ipc-server` via a `.ptr` file).
//! 3. `MpvWatcher` discovers and connects to live mpv sockets asynchronously on the GLib main loop
//!    using mpv's JSON IPC protocol.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::gdk_pixbuf::Pixbuf;
use gtk::gio::{self, FileMonitor};
use gtk::glib;
use gtk::prelude::{FileExt, FileMonitorExt};
use serde_json::{json, Value};

use crate::captions::{
    deduplicate_caption_badges, format_caption_badge, CaptionOption, Cue, MediaInfo, SubtitleHint,
    SubtitleSourceHint, Timeline,
};
use crate::mpris::{
    resolve_player_app_icon, MediaCommand, NowPlaying, TrackIcon, MAX_MPRIS_TIME_US,
};

pub const MPV_OWNER_PREFIX: &str = "mpv:";

const MPV_BRIDGE_MARKER: &str = "-- jamewi-mpv-bridge";
const MPV_BRIDGE_SCRIPT: &str = r#"-- jamewi-mpv-bridge v1
-- Exposes mpv's JSON IPC socket for JAMeWi (Just Another Media Widget).
-- Automatically ignored by non-mpv libmpv hosts such as mpvpaper.
local mp = require("mp")
local utils = require("mp.utils")

local function process_comm()
    local f = io.open("/proc/self/comm", "r")
    if not f then
        return nil
    end
    local name = f:read("*l")
    f:close()
    if not name then
        return nil
    end
    return name:gsub("%s+$", "")
end

if process_comm() ~= "mpv" then
    return
end

local pid = utils.getpid()
if not pid then
    return
end

local ipc_dir = os.getenv("JAMEWI_MPV_IPC_DIR")
if not ipc_dir or ipc_dir == "" then
    local runtime_dir = os.getenv("XDG_RUNTIME_DIR")
    if not runtime_dir or runtime_dir == "" or runtime_dir:sub(1, 1) ~= "/" then
        runtime_dir = "/tmp/jamewi-runtime-" .. (os.getenv("USER") or "user")
    end
    ipc_dir = runtime_dir .. "/jamewi-mpv"
end

if not utils.file_info(ipc_dir) then
    mp.command_native({
        name = "subprocess",
        args = { "mkdir", "-p", "-m", "700", ipc_dir },
        playback_only = false,
    })
end

local existing = mp.get_property("input-ipc-server", "")
local cleanup_path = nil

if not existing or existing == "" then
    local sock_path = ipc_dir .. "/mpv-" .. tostring(pid) .. ".sock"
    os.remove(sock_path)
    local ok = mp.set_property("input-ipc-server", sock_path)
    if ok then
        cleanup_path = sock_path
    end
else
    local target = existing
    if target:sub(1, 1) ~= "/" then
        local wd = mp.get_property("working-directory", "")
        if wd and wd ~= "" then
            target = utils.join_path(wd, target)
        end
    end
    local ptr_path = ipc_dir .. "/mpv-" .. tostring(pid) .. ".ptr"
    local f = io.open(ptr_path, "w")
    if f then
        f:write(target .. "\n")
        f:close()
        cleanup_path = ptr_path
    end
end

if cleanup_path then
    mp.register_event("shutdown", function()
        os.remove(cleanup_path)
    end)
end
"#;

const MAX_IPC_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LIVE_CUES: usize = 160;
const MAX_SUB_DELAY_US: i64 = 600 * 1_000_000;
const DEFAULT_LIVE_CUE_DURATION_US: u64 = 8_000_000;

const REQ_PLAYBACK_TIME: i64 = 1001;

const OBS_PAUSE: i64 = 1;
const OBS_IDLE_ACTIVE: i64 = 2;
const OBS_EOF_REACHED: i64 = 3;
const OBS_PATH: i64 = 4;
const OBS_WORKING_DIR: i64 = 5;
const OBS_MEDIA_TITLE: i64 = 6;
const OBS_METADATA: i64 = 7;
const OBS_DURATION: i64 = 8;
const OBS_SPEED: i64 = 9;
const OBS_PLAYLIST_POS: i64 = 10;
const OBS_PLAYLIST_COUNT: i64 = 11;
const OBS_SEEKABLE: i64 = 12;
const OBS_SID: i64 = 13;
const OBS_SUB_VISIBILITY: i64 = 14;
const OBS_SUB_DELAY: i64 = 15;
const OBS_TRACK_LIST: i64 = 16;
const OBS_SUB_TEXT: i64 = 17;
const OBS_SUB_START: i64 = 18;
const OBS_SUB_END: i64 = 19;

const OBSERVED_PROPERTIES: &[(i64, &str)] = &[
    (OBS_PAUSE, "pause"),
    (OBS_IDLE_ACTIVE, "idle-active"),
    (OBS_EOF_REACHED, "eof-reached"),
    (OBS_PATH, "path"),
    (OBS_WORKING_DIR, "working-directory"),
    (OBS_MEDIA_TITLE, "media-title"),
    (OBS_METADATA, "metadata"),
    (OBS_DURATION, "duration"),
    (OBS_SPEED, "speed"),
    (OBS_PLAYLIST_POS, "playlist-pos"),
    (OBS_PLAYLIST_COUNT, "playlist-count"),
    (OBS_SEEKABLE, "seekable"),
    (OBS_SID, "sid"),
    (OBS_SUB_VISIBILITY, "sub-visibility"),
    (OBS_SUB_DELAY, "sub-delay"),
    (OBS_TRACK_LIST, "track-list"),
    (OBS_SUB_TEXT, "sub-text"),
    (OBS_SUB_START, "sub-start"),
    (OBS_SUB_END, "sub-end"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MpvPlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MpvSubTrack {
    id: i64,
    selected: bool,
    external: bool,
    external_filename: Option<String>,
    ff_index: Option<usize>,
    lang: Option<String>,
    title: Option<String>,
    image: bool,
}

#[derive(Clone, Debug)]
struct MpvState {
    pid: u32,
    pause: bool,
    idle_active: bool,
    eof_reached: bool,
    status: MpvPlaybackStatus,
    playing_seq: u64,
    path: String,
    working_dir: String,
    media_title: String,
    meta_title: String,
    meta_artist: String,
    meta_album: String,
    track_generation: u64,
    duration_us: Option<u64>,
    base_position_us: u64,
    position_anchor: Instant,
    speed: f64,
    playlist_pos: i64,
    playlist_count: i64,
    seekable: bool,
    sid: Option<i64>,
    had_selected_sub: bool,
    user_disabled_subs: bool,
    sub_visibility: bool,
    sub_delay_us: i64,
    sub_tracks: Vec<MpvSubTrack>,
    sub_text: String,
    sub_start_us: Option<u64>,
    sub_end_us: Option<u64>,
    live_cues: Vec<Cue>,
    live_timeline: Option<Rc<Timeline>>,
}

impl MpvState {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            pause: true,
            idle_active: true,
            eof_reached: false,
            status: MpvPlaybackStatus::Stopped,
            playing_seq: 0,
            path: String::new(),
            working_dir: String::new(),
            media_title: String::new(),
            meta_title: String::new(),
            meta_artist: String::new(),
            meta_album: String::new(),
            track_generation: 0,
            duration_us: None,
            base_position_us: 0,
            position_anchor: Instant::now(),
            speed: 1.0,
            playlist_pos: -1,
            playlist_count: 0,
            seekable: false,
            sid: None,
            had_selected_sub: false,
            user_disabled_subs: false,
            sub_visibility: true,
            sub_delay_us: 0,
            sub_tracks: Vec::new(),
            sub_text: String::new(),
            sub_start_us: None,
            sub_end_us: None,
            live_cues: Vec::new(),
            live_timeline: None,
        }
    }

    fn owner(&self) -> String {
        format!("{MPV_OWNER_PREFIX}{}", self.pid)
    }

    fn current_position_us(&self, now: Instant) -> u64 {
        let raw = if self.status == MpvPlaybackStatus::Playing {
            let elapsed = now
                .saturating_duration_since(self.position_anchor)
                .as_micros() as f64
                * self.speed.clamp(0.0, 8.0);
            self.base_position_us
                .saturating_add(elapsed.round().max(0.0) as u64)
        } else {
            self.base_position_us
        };
        match self.duration_us {
            Some(len) if len > 0 => raw.min(len),
            _ => raw,
        }
    }

    fn resolved_url(&self) -> String {
        resolve_mpv_path(&self.path, &self.working_dir)
    }

    fn display_title(&self) -> String {
        if !self.meta_title.trim().is_empty() {
            self.meta_title.trim().to_owned()
        } else if !self.media_title.trim().is_empty() {
            self.media_title.trim().to_owned()
        } else if !self.path.trim().is_empty() {
            Path::new(&self.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&self.path)
                .to_owned()
        } else {
            String::from("mpv")
        }
    }

    fn track_key(&self) -> String {
        let id = self.resolved_url();
        let label = if id.is_empty() {
            self.display_title()
        } else {
            id
        };
        format!("{}::{}::{}", self.owner(), label, self.track_generation)
    }

    fn compute_status(&self) -> MpvPlaybackStatus {
        if self.idle_active || self.eof_reached || self.path.trim().is_empty() {
            MpvPlaybackStatus::Stopped
        } else if self.pause {
            MpvPlaybackStatus::Paused
        } else {
            MpvPlaybackStatus::Playing
        }
    }

    fn sync_status(&mut self, now: Instant, seq_counter: &mut u64) -> (bool, bool) {
        let next = self.compute_status();
        let prev = self.status;
        if next == prev {
            return (false, false);
        }
        let mut need_pos = false;
        if next == MpvPlaybackStatus::Playing && prev != MpvPlaybackStatus::Playing {
            *seq_counter = seq_counter.wrapping_add(1);
            self.playing_seq = *seq_counter;
            self.position_anchor = now;
            need_pos = true;
        } else if prev == MpvPlaybackStatus::Playing && next != MpvPlaybackStatus::Playing {
            self.base_position_us = self.current_position_us(now);
            self.position_anchor = now;
        }
        if next == MpvPlaybackStatus::Stopped {
            self.base_position_us = 0;
            self.position_anchor = now;
            self.clear_live_cues();
        }
        self.status = next;
        (true, need_pos)
    }

    fn clear_live_cues(&mut self) {
        self.sub_text.clear();
        self.sub_start_us = None;
        self.sub_end_us = None;
        self.live_cues.clear();
        self.live_timeline = None;
    }

    fn selected_sub_track(&self) -> Option<&MpvSubTrack> {
        if let Some(sid) = self.sid {
            if let Some(t) = self.sub_tracks.iter().find(|t| t.id == sid) {
                return Some(t);
            }
        }
        self.sub_tracks.iter().find(|t| t.selected)
    }

    fn subtitle_hint(&self) -> SubtitleHint {
        if !self.sub_visibility || self.user_disabled_subs {
            return SubtitleHint {
                source: SubtitleSourceHint::Disabled,
                delay_us: self.sub_delay_us,
            };
        }

        let Some(track) = self.selected_sub_track() else {
            return SubtitleHint {
                source: SubtitleSourceHint::Auto,
                delay_us: self.sub_delay_us,
            };
        };

        if track.image {
            return SubtitleHint {
                source: SubtitleSourceHint::Auto,
                delay_us: self.sub_delay_us,
            };
        }

        if track.external {
            if let Some(ext_name) = track.external_filename.as_deref() {
                let resolved = resolve_mpv_path(ext_name, &self.working_dir);
                if let Some(local) = local_path_from_str(&resolved) {
                    return SubtitleHint {
                        source: SubtitleSourceHint::ExternalFile(local),
                        delay_us: self.sub_delay_us,
                    };
                }
            }
            if let Some(lang) = track.lang.clone().filter(|l| !l.trim().is_empty()) {
                return SubtitleHint {
                    source: SubtitleSourceHint::Language(lang),
                    delay_us: self.sub_delay_us,
                };
            }
            return SubtitleHint {
                source: SubtitleSourceHint::Auto,
                delay_us: self.sub_delay_us,
            };
        }

        if let Some(ff_index) = track.ff_index {
            return SubtitleHint {
                source: SubtitleSourceHint::EmbeddedStream {
                    ff_index,
                    lang: track.lang.clone(),
                },
                delay_us: self.sub_delay_us,
            };
        }

        if let Some(lang) = track.lang.clone().filter(|l| !l.trim().is_empty()) {
            return SubtitleHint {
                source: SubtitleSourceHint::Language(lang),
                delay_us: self.sub_delay_us,
            };
        }

        SubtitleHint {
            source: SubtitleSourceHint::Auto,
            delay_us: self.sub_delay_us,
        }
    }

    fn caption_options(&self) -> Vec<CaptionOption> {
        let mut options = Vec::new();
        for track in &self.sub_tracks {
            if track.image {
                continue;
            }
            let source = if track.external {
                if let Some(ext_name) = track.external_filename.as_deref() {
                    let resolved = resolve_mpv_path(ext_name, &self.working_dir);
                    if let Some(local) = local_path_from_str(&resolved) {
                        SubtitleSourceHint::ExternalFile(local)
                    } else if let Some(lang) = track.lang.clone().filter(|l| !l.trim().is_empty()) {
                        SubtitleSourceHint::Language(lang)
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            } else if let Some(ff_index) = track.ff_index {
                SubtitleSourceHint::EmbeddedStream {
                    ff_index,
                    lang: track
                        .lang
                        .as_deref()
                        .and_then(crate::subtitles::normalize_lang_code),
                }
            } else if let Some(lang) = track.lang.clone().filter(|l| !l.trim().is_empty()) {
                SubtitleSourceHint::Language(lang)
            } else {
                continue;
            };

            let idx = options.len();
            let badge = format_caption_badge(track.lang.as_deref(), idx);
            let label = match (track.lang.as_deref(), track.title.as_deref(), track.external) {
                (Some(l), Some(t), _) => format!("{} · {}", l.to_ascii_uppercase(), t),
                (Some(l), None, true) => format!("{} (External)", l.to_ascii_uppercase()),
                (Some(l), None, false) => l.to_ascii_uppercase(),
                (None, Some(t), _) => t.to_owned(),
                (None, None, true) => String::from("External"),
                (None, None, false) => format!("Track {}", idx + 1),
            };
            options.push(CaptionOption {
                source,
                badge,
                label,
            });
        }
        deduplicate_caption_badges(&mut options);
        options
    }

    fn record_live_sub_text(&mut self, now: Instant) -> bool {
        if !self.sub_visibility || self.user_disabled_subs {
            if self.live_timeline.is_some() {
                self.live_cues.clear();
                self.live_timeline = None;
                return true;
            }
            return false;
        }

        let cleaned = clean_mpv_sub_text(&self.sub_text);
        let pos_us = self.current_position_us(now);

        if cleaned.is_empty() {
            if let Some(last) = self.live_cues.last_mut() {
                if pos_us > last.start_us && pos_us < last.end_us {
                    last.end_us = pos_us;
                    self.rebuild_live_timeline();
                    return true;
                }
            }
            return false;
        }

        let start_us = self
            .sub_start_us
            .map(|s| apply_delay_to_us(s, self.sub_delay_us))
            .unwrap_or(pos_us);
        let end_us = self
            .sub_end_us
            .map(|e| apply_delay_to_us(e, self.sub_delay_us))
            .filter(|&e| e > start_us)
            .unwrap_or_else(|| start_us.saturating_add(DEFAULT_LIVE_CUE_DURATION_US));

        if let Some(last) = self.live_cues.last_mut() {
            if last.text == cleaned && start_us.abs_diff(last.start_us) <= 250_000 {
                if end_us > last.end_us {
                    last.end_us = end_us;
                    self.rebuild_live_timeline();
                    return true;
                }
                return false;
            }
            if last.end_us > start_us && start_us > last.start_us {
                last.end_us = start_us;
            }
        }

        if self.live_cues.len() >= MAX_LIVE_CUES {
            self.live_cues.remove(0);
        }
        self.live_cues.push(Cue {
            start_us,
            end_us,
            text: cleaned,
            spans: Vec::new(),
        });
        self.rebuild_live_timeline();
        true
    }

    fn rebuild_live_timeline(&mut self) {
        self.live_timeline = Timeline::new(self.live_cues.clone()).map(Rc::new);
    }

    fn apply_ipc_message(
        &mut self,
        msg: &Value,
        now: Instant,
        seq_counter: &mut u64,
    ) -> (bool, bool) {
        // Response to `get_property("playback-time")`.
        if msg.get("request_id").and_then(Value::as_i64) == Some(REQ_PLAYBACK_TIME) {
            if msg.get("error").and_then(Value::as_str) == Some("success") {
                if let Some(pos_us) = msg.get("data").and_then(json_secs_to_us) {
                    let predicted = self.current_position_us(now);
                    if predicted.abs_diff(pos_us) > 50_000 || self.base_position_us == 0 {
                        self.base_position_us = pos_us;
                        self.position_anchor = now;
                        return (true, false);
                    }
                }
            }
            return (false, false);
        }

        let Some(event) = msg.get("event").and_then(Value::as_str) else {
            return (false, false);
        };

        match event {
            "property-change" => {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                let data = msg.get("data").unwrap_or(&Value::Null);
                self.apply_property_change(id, data, now, seq_counter)
            }
            "file-loaded" => {
                self.base_position_us = 0;
                self.position_anchor = now;
                self.had_selected_sub =
                    self.sid.is_some() || self.sub_tracks.iter().any(|t| t.selected);
                self.user_disabled_subs = false;
                self.clear_live_cues();
                let (changed, _) = self.sync_status(now, seq_counter);
                (changed || self.status != MpvPlaybackStatus::Stopped, true)
            }
            "playback-restart" | "seek" => (false, true),
            "end-file" => {
                self.clear_live_cues();
                (true, false)
            }
            _ => (false, false),
        }
    }

    fn apply_property_change(
        &mut self,
        id: i64,
        data: &Value,
        now: Instant,
        seq_counter: &mut u64,
    ) -> (bool, bool) {
        match id {
            OBS_PAUSE => {
                if let Some(b) = data.as_bool() {
                    self.pause = b;
                    return self.sync_status(now, seq_counter);
                }
                (false, false)
            }
            OBS_IDLE_ACTIVE => {
                if let Some(b) = data.as_bool() {
                    self.idle_active = b;
                    return self.sync_status(now, seq_counter);
                }
                (false, false)
            }
            OBS_EOF_REACHED => {
                if let Some(b) = data.as_bool() {
                    self.eof_reached = b;
                    return self.sync_status(now, seq_counter);
                }
                (false, false)
            }
            OBS_PATH => {
                let next = data.as_str().unwrap_or("").to_owned();
                if self.path != next {
                    if !self.path.is_empty() && !next.is_empty() {
                        self.track_generation = self.track_generation.wrapping_add(1);
                    }
                    self.path = next;
                    self.media_title.clear();
                    self.meta_title.clear();
                    self.meta_artist.clear();
                    self.meta_album.clear();
                    self.duration_us = None;
                    self.base_position_us = 0;
                    self.position_anchor = now;
                    self.sid = None;
                    self.sub_tracks.clear();
                    self.had_selected_sub = false;
                    self.user_disabled_subs = false;
                    self.clear_live_cues();
                    let (_, need_pos) = self.sync_status(now, seq_counter);
                    return (true, need_pos || !self.path.is_empty());
                }
                (false, false)
            }
            OBS_WORKING_DIR => {
                let next = data.as_str().unwrap_or("").to_owned();
                if self.working_dir != next {
                    self.working_dir = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_MEDIA_TITLE => {
                let next = data.as_str().unwrap_or("").to_owned();
                if self.media_title != next {
                    self.media_title = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_METADATA => {
                let (title, artist, album) = parse_mpv_metadata(data);
                if self.meta_title != title
                    || self.meta_artist != artist
                    || self.meta_album != album
                {
                    self.meta_title = title;
                    self.meta_artist = artist;
                    self.meta_album = album;
                    return (true, false);
                }
                (false, false)
            }
            OBS_DURATION => {
                let next = json_secs_to_us(data).filter(|&d| d > 0);
                if self.duration_us != next {
                    self.duration_us = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_SPEED => {
                if let Some(s) = data.as_f64().filter(|s| s.is_finite() && *s > 0.0) {
                    let clamped = s.clamp(0.1, 8.0);
                    if (self.speed - clamped).abs() > 1e-4 {
                        if self.status == MpvPlaybackStatus::Playing {
                            self.base_position_us = self.current_position_us(now);
                        }
                        self.position_anchor = now;
                        self.speed = clamped;
                        return (true, true);
                    }
                }
                (false, false)
            }
            OBS_PLAYLIST_POS => {
                let next = data.as_i64().unwrap_or(-1);
                if self.playlist_pos != next {
                    self.playlist_pos = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_PLAYLIST_COUNT => {
                let next = data.as_i64().unwrap_or(0);
                if self.playlist_count != next {
                    self.playlist_count = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_SEEKABLE => {
                let next = data.as_bool().unwrap_or(false);
                if self.seekable != next {
                    self.seekable = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_SID => {
                let next_sid = parse_sid(data);
                if self.sid != next_sid {
                    match next_sid {
                        Some(_) => {
                            self.had_selected_sub = true;
                            self.user_disabled_subs = false;
                        }
                        None => {
                            if self.had_selected_sub {
                                self.user_disabled_subs = true;
                            }
                        }
                    }
                    self.sid = next_sid;
                    self.clear_live_cues();
                    return (true, false);
                }
                (false, false)
            }
            OBS_SUB_VISIBILITY => {
                let next = data.as_bool().unwrap_or(true);
                if self.sub_visibility != next {
                    self.sub_visibility = next;
                    if !next {
                        self.clear_live_cues();
                    }
                    return (true, false);
                }
                (false, false)
            }
            OBS_SUB_DELAY => {
                let next = data
                    .as_f64()
                    .filter(|s| s.is_finite())
                    .map_or(0, |s| (s * 1_000_000.0).round() as i64)
                    .clamp(-MAX_SUB_DELAY_US, MAX_SUB_DELAY_US);
                if self.sub_delay_us != next {
                    self.sub_delay_us = next;
                    return (true, false);
                }
                (false, false)
            }
            OBS_TRACK_LIST => {
                let next_tracks = parse_track_list(data);
                let any_selected = next_tracks.iter().any(|t| t.selected);
                if any_selected {
                    self.had_selected_sub = true;
                    self.user_disabled_subs = false;
                }
                if self.sub_tracks != next_tracks {
                    self.sub_tracks = next_tracks;
                    return (true, false);
                }
                (false, false)
            }
            OBS_SUB_START => {
                self.sub_start_us = json_secs_to_us(data);
                (false, false)
            }
            OBS_SUB_END => {
                self.sub_end_us = json_secs_to_us(data);
                (false, false)
            }
            OBS_SUB_TEXT => {
                let next = data.as_str().unwrap_or("").to_owned();
                if self.sub_text != next {
                    self.sub_text = next;
                    return (self.record_live_sub_text(now), false);
                }
                (false, false)
            }
            _ => (false, false),
        }
    }

    fn to_now_playing(&self, icon: TrackIcon) -> NowPlaying {
        let is_playing = self.status == MpvPlaybackStatus::Playing;
        let can_go_previous = self.playlist_count > 1 && self.playlist_pos > 0;
        let can_go_next =
            self.playlist_count > 1 && self.playlist_pos >= 0 && self.playlist_pos + 1 < self.playlist_count;

        NowPlaying {
            track_key: self.track_key(),
            player_owner: self.owner(),
            player_name: String::from("mpv"),
            title: self.display_title(),
            media: MediaInfo {
                title: self.display_title(),
                artist: self.meta_artist.clone(),
                album: self.meta_album.clone(),
                url: self.resolved_url(),
                length_us: self.duration_us,
                is_browser: false,
            },
            subtitle_hint: self.subtitle_hint(),
            caption_options: self.caption_options(),
            active_caption_index: None,
            written_lyrics: "".into(),
            captions: None,
            plain_lyrics: None,
            live_captions: self.live_timeline.clone(),
            icon,
            playing: is_playing,
            can_go_previous,
            can_go_next,
            can_toggle_play: true,
            can_seek: self.seekable && self.duration_us.is_some(),
            base_position_us: self.base_position_us,
            position_anchor: self.position_anchor,
            rate: self.speed,
        }
    }
}

struct MpvConnection {
    stream: UnixStream,
    source_id: Option<glib::SourceId>,
    read_buf: Vec<u8>,
    state: MpvState,
}

impl MpvConnection {
    fn send_json(&mut self, value: &Value) -> bool {
        let Ok(mut line) = serde_json::to_string(value) else {
            return false;
        };
        line.push('\n');
        match self.stream.write_all(line.as_bytes()) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => true,
            Err(_) => false,
        }
    }

    fn request_playback_time(&mut self) -> bool {
        self.send_json(&json!({
            "command": ["get_property", "playback-time"],
            "request_id": REQ_PLAYBACK_TIME,
        }))
    }
}

impl Drop for MpvConnection {
    fn drop(&mut self) {
        if let Some(src) = self.source_id.take() {
            src.remove();
        }
    }
}

struct MpvWatcherInner {
    ipc_dir: PathBuf,
    conns: HashMap<u32, MpvConnection>,
    seq_counter: u64,
    app_icon: Option<Pixbuf>,
    app_icon_resolved: bool,
    on_change: Rc<dyn Fn(Vec<NowPlaying>)>,
    sync_timer: Option<glib::SourceId>,
}

impl MpvWatcherInner {
    fn icon(&mut self) -> TrackIcon {
        if !self.app_icon_resolved {
            self.app_icon =
                resolve_player_app_icon("mpv", "org.mpris.MediaPlayer2.mpv", "mpv");
            self.app_icon_resolved = true;
        }
        match &self.app_icon {
            Some(pb) => TrackIcon::App(pb.clone()),
            None => TrackIcon::Fallback,
        }
    }

    fn collect_tracks(&mut self) -> Vec<NowPlaying> {
        let mut active_pids: Vec<(u64, u32)> = self
            .conns
            .iter()
            .filter(|(_, c)| {
                c.state.status == MpvPlaybackStatus::Playing
                    || (c.state.status == MpvPlaybackStatus::Paused && c.state.playing_seq > 0)
            })
            .map(|(&pid, c)| (c.state.playing_seq, pid))
            .collect();

        if active_pids.is_empty() {
            return Vec::new();
        }
        active_pids.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let icon = self.icon();
        active_pids
            .into_iter()
            .filter_map(|(_, pid)| {
                self.conns
                    .get(&pid)
                    .map(|c| c.state.to_now_playing(icon.clone()))
            })
            .collect()
    }
}

/// Drops the `RefCell` borrow BEFORE invoking `on_change` so downstream callbacks can never
/// hit a re-entrant `RefCell` borrow panic.
fn emit_mpv_tracks(inner: &Rc<RefCell<MpvWatcherInner>>) {
    sync_mpv_position_timer(inner);
    let (on_change, tracks) = {
        let mut st = inner.borrow_mut();
        (st.on_change.clone(), st.collect_tracks())
    };
    on_change(tracks);
}

fn sync_mpv_position_timer(inner: &Rc<RefCell<MpvWatcherInner>>) {
    let mut st = inner.borrow_mut();
    let any_playing = st
        .conns
        .values()
        .any(|c| c.state.status == MpvPlaybackStatus::Playing);
    if any_playing {
        if st.sync_timer.is_none() {
            let weak_sync = Rc::downgrade(inner);
            let timer = glib::timeout_add_local(Duration::from_secs(4), move || {
                let Some(inner) = weak_sync.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                poll_active_mpv_position(&inner);
                glib::ControlFlow::Continue
            });
            st.sync_timer = Some(timer);
        }
    } else if let Some(timer) = st.sync_timer.take() {
        timer.remove();
    }
}

pub struct MpvWatcher {
    inner: Rc<RefCell<MpvWatcherInner>>,
    _monitor: Option<FileMonitor>,
    scan_timer: Option<glib::SourceId>,
}

impl MpvWatcher {
    pub fn start(on_change: impl Fn(Vec<NowPlaying>) + 'static) -> Self {
        if let Err(err) = ensure_mpv_bridge_script() {
            eprintln!("JAMeWi: could not install mpv bridge script: {err}");
        }

        let dir = mpv_ipc_dir();
        if let Err(err) = ensure_private_dir(&dir) {
            eprintln!("JAMeWi: could not prepare {}: {err}", dir.display());
        }

        let inner = Rc::new(RefCell::new(MpvWatcherInner {
            ipc_dir: dir.clone(),
            conns: HashMap::new(),
            seq_counter: 0,
            app_icon: None,
            app_icon_resolved: false,
            on_change: Rc::new(on_change),
            sync_timer: None,
        }));

        // Initial discovery of already-running mpv instances.
        scan_ipc_dir_with_retries(&inner, 4);

        // Watch for new mpv sockets appearing in real time.
        let file = gio::File::for_path(&dir);
        let monitor = file
            .monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
            .ok();
        if let Some(mon) = &monitor {
            let weak = Rc::downgrade(&inner);
            mon.connect_changed(move |_, _, _, event| {
                if matches!(
                    event,
                    gio::FileMonitorEvent::Created
                        | gio::FileMonitorEvent::Changed
                        | gio::FileMonitorEvent::ChangesDoneHint
                        | gio::FileMonitorEvent::MovedIn
                        | gio::FileMonitorEvent::Renamed
                ) {
                    let weak_idle = weak.clone();
                    // Short delay so mpv finishes calling bind()+listen() on the new socket.
                    glib::timeout_add_local_once(Duration::from_millis(80), move || {
                        if let Some(inner) = weak_idle.upgrade() {
                            scan_ipc_dir_with_retries(&inner, 4);
                        }
                    });
                }
            });
        }

        // Only fall back to 2s polling if inotify/FileMonitor could not be established.
        let scan_timer = if monitor.is_none() {
            let weak_scan = Rc::downgrade(&inner);
            Some(glib::timeout_add_local(Duration::from_secs(2), move || {
                let Some(inner) = weak_scan.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let _ = scan_ipc_dir(&inner);
                glib::ControlFlow::Continue
            }))
        } else {
            None
        };

        Self {
            inner,
            _monitor: monitor,
            scan_timer,
        }
    }

    pub fn send_command(&self, owner: &str, cmd: MediaCommand) {
        let Some(pid) = parse_mpv_owner_pid(owner) else {
            return;
        };
        let payload = match cmd {
            MediaCommand::PlayPause => json!({ "command": ["cycle", "pause"] }),
            MediaCommand::Previous => json!({ "command": ["playlist-prev", "weak"] }),
            MediaCommand::Next => json!({ "command": ["playlist-next", "weak"] }),
        };
        let failed = {
            let mut st = self.inner.borrow_mut();
            let failed = if let Some(conn) = st.conns.get_mut(&pid) {
                let ok = conn.send_json(&payload);
                if ok && matches!(cmd, MediaCommand::Previous | MediaCommand::Next) {
                    conn.request_playback_time();
                }
                !ok
            } else {
                false
            };
            if failed {
                st.conns.remove(&pid);
            }
            failed
        };
        if failed {
            emit_mpv_tracks(&self.inner);
        }
    }

    pub fn set_position(&self, owner: &str, track_key: &str, position_us: u64) -> bool {
        let Some(pid) = parse_mpv_owner_pid(owner) else {
            return false;
        };
        let (ok, failed) = {
            let mut st = self.inner.borrow_mut();
            let Some(conn) = st.conns.get_mut(&pid) else {
                return false;
            };
            let Some(len) = conn.state.duration_us else {
                return false;
            };
            if !conn.state.seekable || conn.state.track_key() != track_key {
                return false;
            }
            let target_us = position_us.min(len);
            let target_secs = target_us as f64 / 1_000_000.0;
            let ok = conn.send_json(&json!({
                "command": ["seek", target_secs, "absolute", "exact"]
            }));
            if ok {
                conn.state.base_position_us = target_us;
                conn.state.position_anchor = Instant::now();
                conn.request_playback_time();
                (true, false)
            } else {
                st.conns.remove(&pid);
                (false, true)
            }
        };
        if failed {
            emit_mpv_tracks(&self.inner);
        }
        ok
    }
}

impl Drop for MpvWatcher {
    fn drop(&mut self) {
        if let Some(t) = self.scan_timer.take() {
            t.remove();
        }
        let mut st = self.inner.borrow_mut();
        if let Some(t) = st.sync_timer.take() {
            t.remove();
        }
        st.conns.clear();
    }
}

pub fn parse_mpv_owner_pid(owner: &str) -> Option<u32> {
    owner.strip_prefix(MPV_OWNER_PREFIX)?.parse::<u32>().ok()
}

pub fn mpv_ipc_dir() -> PathBuf {
    if let Some(override_dir) = env::var_os("JAMEWI_MPV_IPC_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return override_dir;
    }
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            let user = env::var("USER").unwrap_or_else(|_| String::from("user"));
            PathBuf::from(format!("/tmp/jamewi-runtime-{user}"))
        });
    runtime.join("jamewi-mpv")
}

pub fn mpv_scripts_dir() -> Option<PathBuf> {
    if let Some(mpv_home) = env::var_os("MPV_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(mpv_home.join("scripts"));
    }
    let config_base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config_base.join("mpv").join("scripts"))
}

/// Ensures JAMeWi's lightweight mpv Lua bridge script is installed in the user's mpv scripts dir.
/// Never overwrites an existing file that does not begin with JAMeWi's header marker.
pub fn ensure_mpv_bridge_script() -> Result<PathBuf, String> {
    let Some(scripts_dir) = mpv_scripts_dir() else {
        return Err(String::from("HOME/XDG_CONFIG_HOME is not set"));
    };
    ensure_mpv_bridge_script_in(&scripts_dir)
}

fn ensure_mpv_bridge_script_in(scripts_dir: &Path) -> Result<PathBuf, String> {
    let target = scripts_dir.join("jamewi.lua");
    if let Ok(existing) = fs::read_to_string(&target) {
        if existing == MPV_BRIDGE_SCRIPT {
            return Ok(target);
        }
        if !existing.starts_with(MPV_BRIDGE_MARKER) {
            return Ok(target);
        }
    }

    fs::create_dir_all(scripts_dir)
        .map_err(|err| format!("Could not create {}: {err}", scripts_dir.display()))?;
    let tmp = scripts_dir.join(format!(".jamewi.lua.tmp.{}", std::process::id()));
    fs::write(&tmp, MPV_BRIDGE_SCRIPT)
        .map_err(|err| format!("Could not write {}: {err}", tmp.display()))?;
    fs::rename(&tmp, &target).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        format!("Could not install {}: {err}", target.display())
    })?;
    Ok(target)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn scan_ipc_dir_with_retries(inner: &Rc<RefCell<MpvWatcherInner>>, remaining: u8) {
    if scan_ipc_dir(inner) && remaining > 0 {
        let weak = Rc::downgrade(inner);
        glib::timeout_add_local_once(Duration::from_millis(250), move || {
            if let Some(inner) = weak.upgrade() {
                scan_ipc_dir_with_retries(&inner, remaining - 1);
            }
        });
    }
}

/// Returns `true` if a live mpv process has an IPC entry whose socket is not yet connectable.
fn scan_ipc_dir(inner: &Rc<RefCell<MpvWatcherInner>>) -> bool {
    let (dir, already_connected): (PathBuf, HashSet<u32>) = {
        let st = inner.borrow();
        (st.ipc_dir.clone(), st.conns.keys().copied().collect())
    };

    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };

    let mut pending_live = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((pid, target_sock)) = parse_ipc_entry(&path, name) else {
            continue;
        };
        if already_connected.contains(&pid) {
            continue;
        }
        match UnixStream::connect(&target_sock) {
            Ok(stream) => {
                attach_mpv_stream(inner, pid, stream);
            }
            Err(_) => {
                if !pid_alive(pid) {
                    let _ = fs::remove_file(&path);
                } else {
                    pending_live = true;
                }
            }
        }
    }
    pending_live
}

fn parse_ipc_entry(path: &Path, file_name: &str) -> Option<(u32, PathBuf)> {
    if let Some(stem) = file_name
        .strip_prefix("mpv-")
        .and_then(|s| s.strip_suffix(".sock"))
    {
        let pid = stem.parse::<u32>().ok()?;
        return Some((pid, path.to_path_buf()));
    }
    if let Some(stem) = file_name
        .strip_prefix("mpv-")
        .and_then(|s| s.strip_suffix(".ptr"))
    {
        let pid = stem.parse::<u32>().ok()?;
        let target = fs::read_to_string(path).ok()?;
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return None;
        }
        return Some((pid, PathBuf::from(trimmed)));
    }
    None
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn attach_mpv_stream(inner: &Rc<RefCell<MpvWatcherInner>>, pid: u32, stream: UnixStream) {
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    let raw_fd = stream.as_raw_fd();
    let mut conn = MpvConnection {
        stream,
        source_id: None,
        read_buf: Vec::with_capacity(4096),
        state: MpvState::new(pid),
    };

    for &(obs_id, prop) in OBSERVED_PROPERTIES {
        if !conn.send_json(&json!({ "command": ["observe_property", obs_id, prop] })) {
            return;
        }
    }
    if !conn.request_playback_time() {
        return;
    }

    let weak = Rc::downgrade(inner);
    let source_id = glib::source::unix_fd_add_local(
        raw_fd,
        glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
        move |_fd, cond| {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            handle_mpv_readable(&inner, pid, cond)
        },
    );
    conn.source_id = Some(source_id);

    let mut st = inner.borrow_mut();
    st.conns.insert(pid, conn);
}

fn handle_mpv_readable(
    inner: &Rc<RefCell<MpvWatcherInner>>,
    pid: u32,
    cond: glib::IOCondition,
) -> glib::ControlFlow {
    let (should_emit, flow) = {
        let mut st = inner.borrow_mut();
        let mut disconnected = false;
        let mut any_changed = false;
        let mut need_pos = false;

        let mut seq_counter = st.seq_counter;
        if let Some(conn) = st.conns.get_mut(&pid) {
            let mut tmp = [0u8; 8192];
            loop {
                match conn.stream.read(&mut tmp) {
                    Ok(0) => {
                        disconnected = true;
                        break;
                    }
                    Ok(n) => {
                        if conn.read_buf.len().saturating_add(n) > MAX_IPC_LINE_BYTES {
                            // Discard an anomalously huge line and resync on the next newline.
                            conn.read_buf.clear();
                        } else {
                            conn.read_buf.extend_from_slice(&tmp[..n]);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        disconnected = true;
                        break;
                    }
                }
            }

            let now = Instant::now();
            while let Some(pos) = conn.read_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = conn.read_buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    let (changed, req_pos) = conn.state.apply_ipc_message(&val, now, &mut seq_counter);
                    any_changed |= changed;
                    need_pos |= req_pos;
                }
            }

            if !disconnected && need_pos && !conn.request_playback_time() {
                disconnected = true;
            }
        } else {
            return glib::ControlFlow::Break;
        }
        st.seq_counter = seq_counter;

        if disconnected || cond.intersects(glib::IOCondition::HUP | glib::IOCondition::ERR) {
            // Clear source_id before removing so Drop doesn't double-remove the active callback source.
            if let Some(mut conn) = st.conns.remove(&pid) {
                conn.source_id.take();
            }
            (true, glib::ControlFlow::Break)
        } else {
            (any_changed, glib::ControlFlow::Continue)
        }
    };

    if should_emit {
        emit_mpv_tracks(inner);
    }
    flow
}

fn poll_active_mpv_position(inner: &Rc<RefCell<MpvWatcherInner>>) {
    let any_failed = {
        let mut st = inner.borrow_mut();
        let active_pids: Vec<u32> = st
            .conns
            .iter()
            .filter(|(_, c)| c.state.status == MpvPlaybackStatus::Playing)
            .map(|(&pid, _)| pid)
            .collect();

        let mut failed_pids = Vec::new();
        for pid in active_pids {
            let failed = st
                .conns
                .get_mut(&pid)
                .is_some_and(|c| !c.request_playback_time());
            if failed {
                failed_pids.push(pid);
            }
        }
        for pid in &failed_pids {
            st.conns.remove(pid);
        }
        !failed_pids.is_empty()
    };
    if any_failed {
        emit_mpv_tracks(inner);
    }
}

fn json_secs_to_us(v: &Value) -> Option<u64> {
    let secs = v.as_f64()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    let us = (secs * 1_000_000.0).round();
    if !us.is_finite() || us < 0.0 || us > MAX_MPRIS_TIME_US as f64 {
        return None;
    }
    Some(us as u64)
}

fn apply_delay_to_us(raw_us: u64, delay_us: i64) -> u64 {
    if delay_us >= 0 {
        raw_us.saturating_add(delay_us as u64)
    } else {
        raw_us.saturating_sub(delay_us.unsigned_abs())
    }
}

fn parse_sid(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return (n > 0).then_some(n);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().ok().filter(|&n| n > 0);
    }
    None
}

fn parse_mpv_metadata(v: &Value) -> (String, String, String) {
    let Some(obj) = v.as_object() else {
        return (String::new(), String::new(), String::new());
    };
    let get_ci = |keys: &[&str]| -> String {
        for wanted in keys {
            if let Some((_, val)) = obj.iter().find(|(k, _)| k.eq_ignore_ascii_case(wanted)) {
                if let Some(s) = val.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_owned();
                    }
                }
            }
        }
        String::new()
    };
    let title = get_ci(&["title", "icy-title"]);
    let artist = get_ci(&["artist", "album_artist", "uploader"]);
    let album = get_ci(&["album"]);
    (title, artist, album)
}

fn parse_track_list(v: &Value) -> Vec<MpvSubTrack> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if item.get("type").and_then(Value::as_str) != Some("sub") {
            continue;
        }
        let Some(id) = item.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let selected = item
            .get("selected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let external = item
            .get("external")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let external_filename = item
            .get("external-filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let ff_index = item
            .get("ff-index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let lang = item
            .get("lang")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let image = item.get("image").and_then(Value::as_bool).unwrap_or(false);
        out.push(MpvSubTrack {
            id,
            selected,
            external,
            external_filename,
            ff_index,
            lang,
            title,
            image,
        });
    }
    out
}

fn resolve_mpv_path(raw: &str, working_dir: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://") || Path::new(trimmed).is_absolute() {
        return trimmed.to_owned();
    }
    if !working_dir.trim().is_empty() {
        return Path::new(working_dir.trim())
            .join(trimmed)
            .to_string_lossy()
            .into_owned();
    }
    trimmed.to_owned()
}

fn local_path_from_str(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    if Path::new(trimmed).is_absolute() {
        return Some(PathBuf::from(trimmed));
    }
    if trimmed.starts_with("file://") || trimmed.starts_with("FILE://") {
        let (path, host) = glib::filename_from_uri(trimmed).ok()?;
        if host.is_some_and(|h| !h.is_empty() && !h.eq_ignore_ascii_case("localhost")) {
            return None;
        }
        return path.is_absolute().then_some(path);
    }
    None
}

fn clean_mpv_sub_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_ws = true;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch == '\u{00A0}' || ch == '\u{200B}' || ch == '\u{FEFF}' {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_and_url_mpv_paths() {
        assert_eq!(
            resolve_mpv_path("clip.mkv", "/home/user/Videos"),
            "/home/user/Videos/clip.mkv"
        );
        assert_eq!(
            resolve_mpv_path("/abs/movie.mp4", "/home/user/Videos"),
            "/abs/movie.mp4"
        );
        assert_eq!(
            resolve_mpv_path("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "/home/user"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn mpv_state_tracks_playback_and_subtitle_selection() {
        let mut st = MpvState::new(4242);
        let mut seq = 0;
        let t0 = Instant::now();

        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_WORKING_DIR, "data": "/videos"}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_PATH, "data": "movie.mkv"}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_IDLE_ACTIVE, "data": false}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_PAUSE, "data": false}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_DURATION, "data": 120.5}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({
                "event": "property-change",
                "id": OBS_TRACK_LIST,
                "data": [
                    {"id": 1, "type": "video", "selected": true, "ff-index": 0},
                    {"id": 1, "type": "sub", "selected": true, "external": false, "ff-index": 2, "lang": "eng", "image": false},
                    {"id": 2, "type": "sub", "selected": false, "external": true, "external-filename": "custom.srt", "lang": "slk", "image": false}
                ]
            }),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SID, "data": 1}),
            t0,
            &mut seq,
        );

        assert_eq!(st.status, MpvPlaybackStatus::Playing);
        assert_eq!(st.resolved_url(), "/videos/movie.mkv");
        let opts = st.caption_options();
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].badge, "EN");
        assert_eq!(opts[1].badge, "SK");
        assert_eq!(
            st.subtitle_hint(),
            SubtitleHint {
                source: SubtitleSourceHint::EmbeddedStream {
                    ff_index: 2,
                    lang: Some(String::from("eng")),
                },
                delay_us: 0,
            }
        );

        // Switching to the external subtitle track updates hint to the resolved file path.
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SID, "data": 2}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SUB_DELAY, "data": 1.25}),
            t0,
            &mut seq,
        );
        assert_eq!(
            st.subtitle_hint(),
            SubtitleHint {
                source: SubtitleSourceHint::ExternalFile(PathBuf::from("/videos/custom.srt")),
                delay_us: 1_250_000,
            }
        );

        // Explicitly disabling sid after having a track selected disables subtitles.
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SID, "data": false}),
            t0,
            &mut seq,
        );
        assert_eq!(st.subtitle_hint().source, SubtitleSourceHint::Disabled);

        // Re-enabling sid and toggling sub-visibility off also disables subtitles.
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SID, "data": 1}),
            t0,
            &mut seq,
        );
        assert!(matches!(
            st.subtitle_hint().source,
            SubtitleSourceHint::EmbeddedStream { ff_index: 2, .. }
        ));
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SUB_VISIBILITY, "data": false}),
            t0,
            &mut seq,
        );
        assert_eq!(st.subtitle_hint().source, SubtitleSourceHint::Disabled);
    }

    #[test]
    fn mpv_unselected_initial_file_stays_auto_for_fallback_discovery() {
        let mut st = MpvState::new(100);
        let mut seq = 0;
        let t0 = Instant::now();
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_PATH, "data": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"}),
            t0,
            &mut seq,
        );
        st.apply_ipc_message(
            &json!({"event": "property-change", "id": OBS_SID, "data": false}),
            t0,
            &mut seq,
        );
        assert_eq!(st.subtitle_hint().source, SubtitleSourceHint::Auto);
    }

    #[test]
    fn bridge_installer_writes_script_and_preserves_custom_user_file() {
        let base = env::temp_dir().join(format!("jamewi-mpv-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let installed = ensure_mpv_bridge_script_in(&base).expect("install bridge");
        assert_eq!(fs::read_to_string(&installed).unwrap(), MPV_BRIDGE_SCRIPT);

        // User-authored file without marker must not be overwritten.
        fs::write(&installed, "-- custom user script\n").unwrap();
        ensure_mpv_bridge_script_in(&base).expect("respect custom script");
        assert_eq!(
            fs::read_to_string(&installed).unwrap(),
            "-- custom user script\n"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn real_mpv_ipc_bridge_tracks_playback_and_subtitle_switching() {
        use std::process::{Command, Stdio};
        use std::sync::atomic::AtomicBool;
        use std::thread;

        let has_tools = Command::new("mpv")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
            && Command::new("ffmpeg")
                .arg("-version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
        if !has_tools {
            return;
        }

        // Keep path short enough for Unix domain socket sun_path (108 bytes max).
        let base = env::temp_dir().join(format!("jm-mpv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let ipc_dir = base.join("ipc");
        let scripts_dir = base.join("scripts");
        fs::create_dir_all(&ipc_dir).unwrap();
        let script_path = ensure_mpv_bridge_script_in(&scripts_dir).unwrap();

        let en_srt = base.join("en.srt");
        let sk_srt = base.join("sk.srt");
        fs::write(
            &en_srt,
            "1\n00:00:00,100 --> 00:00:04,500\nHello from embedded English!\n",
        )
        .unwrap();
        fs::write(
            &sk_srt,
            "1\n00:00:00,100 --> 00:00:04,500\nAhoj zo slovenčiny!\n",
        )
        .unwrap();

        let mkv_path = base.join("sample.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=5",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-i",
            ])
            .arg(&en_srt)
            .arg("-i")
            .arg(&sk_srt)
            .args([
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-map",
                "3:s",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-c:s",
                "subrip",
                "-t",
                "5",
                "-metadata:s:s:0",
                "language=eng",
                "-disposition:s:0",
                "default",
                "-metadata:s:s:1",
                "language=slk",
                "-disposition:s:1",
                "0",
            ])
            .arg(&mkv_path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to create sample.mkv");

        let mut child = Command::new("mpv")
            .env("JAMEWI_MPV_IPC_DIR", &ipc_dir)
            .args([
                "--no-config",
                "--vo=null",
                "--ao=null",
                "--keep-open=yes",
                "--loop-file=inf",
            ])
            .arg(format!("--script={}", script_path.display()))
            .arg(&mkv_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mpv");

        let pid = child.id();
        let sock_path = ipc_dir.join(format!("mpv-{pid}.sock"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            if let Ok(s) = UnixStream::connect(&sock_path) {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "mpv bridge socket did not appear at {}",
                sock_path.display()
            );
            thread::sleep(Duration::from_millis(30));
        };
        stream.set_nonblocking(true).unwrap();

        let send = |stream: &mut UnixStream, v: &Value| {
            let mut line = serde_json::to_string(v).unwrap();
            line.push('\n');
            stream.write_all(line.as_bytes()).unwrap();
        };

        for &(obs_id, prop) in OBSERVED_PROPERTIES {
            send(&mut stream, &json!({ "command": ["observe_property", obs_id, prop] }));
        }
        send(
            &mut stream,
            &json!({ "command": ["get_property", "playback-time"], "request_id": REQ_PLAYBACK_TIME }),
        );

        let mut state = MpvState::new(pid);
        let mut seq = 0u64;
        let mut buf = Vec::new();
        let mut pump_until = |stream: &mut UnixStream,
                              state: &mut MpvState,
                              pred: &dyn Fn(&MpvState) -> bool| {
            let limit = Instant::now() + Duration::from_secs(4);
            let mut tmp = [0u8; 4096];
            while Instant::now() < limit {
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                let now = Instant::now();
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let raw: Vec<u8> = buf.drain(..=pos).collect();
                    if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
                        state.apply_ipc_message(&val, now, &mut seq);
                    }
                }
                if pred(state) {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        };

        assert!(
            pump_until(&mut stream, &mut state, &|s| {
                s.status == MpvPlaybackStatus::Playing
                    && matches!(
                        s.subtitle_hint().source,
                        SubtitleSourceHint::EmbeddedStream { ff_index: 2, .. }
                    )
            }),
            "mpv did not report Playing + embedded English track; state={state:?}"
        );

        let cancelled = AtomicBool::new(false);
        let np_en = state.to_now_playing(TrackIcon::Fallback);
        let cues_en =
            crate::subtitles::load_with_hint(&np_en.media, &np_en.subtitle_hint.source, &cancelled)
                .expect("English embedded track should extract");
        assert_eq!(cues_en[0].text, "Hello from embedded English!");

        // Switch to track 2 (Slovak) in mpv and verify subtitle hint + extraction follow immediately.
        send(&mut stream, &json!({ "command": ["set_property", "sid", 2] }));
        assert!(
            pump_until(&mut stream, &mut state, &|s| {
                matches!(
                    s.subtitle_hint().source,
                    SubtitleSourceHint::EmbeddedStream { ff_index: 3, .. }
                )
            }),
            "mpv did not switch to embedded Slovak track; state={state:?}"
        );
        let np_sk = state.to_now_playing(TrackIcon::Fallback);
        let cues_sk =
            crate::subtitles::load_with_hint(&np_sk.media, &np_sk.subtitle_hint.source, &cancelled)
                .expect("Slovak embedded track should extract");
        assert_eq!(cues_sk[0].text, "Ahoj zo slovenčiny!");

        // Pause command works over IPC.
        send(&mut stream, &json!({ "command": ["cycle", "pause"] }));
        assert!(pump_until(&mut stream, &mut state, &|s| {
            s.status == MpvPlaybackStatus::Paused
        }));

        // Quit mpv and verify the Lua bridge cleans up its socket.
        send(&mut stream, &json!({ "command": ["quit"] }));
        let _ = child.wait();
        let cleanup_deadline = Instant::now() + Duration::from_secs(2);
        while sock_path.exists() && Instant::now() < cleanup_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!sock_path.exists(), "mpv shutdown should remove IPC socket");

        let _ = fs::remove_dir_all(&base);
    }
}
