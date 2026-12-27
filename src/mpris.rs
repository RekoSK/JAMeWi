//! Reactive MPRIS2 (`org.mpris.MediaPlayer2.Player`) session D-Bus watcher, artwork resolver,
//! and playback state model for JAMeWi.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::gdk_pixbuf::{InterpType, Pixbuf};
use gtk::gio::{self, DBusConnection, SignalSubscriptionId};
use gtk::glib::{self, Variant};
use gtk::prelude::*;
use serde::Serialize;

use crate::captions::{CaptionOption, MediaInfo, SubtitleHint, Timeline};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

const ART_TARGET_PX: i32 = 112;
const ART_CACHE_LIMIT: usize = 24;

/// Upper bound for plausible MPRIS media lengths and positions (7 days).
/// Chromium/Electron report `i64::MAX` (`base::TimeDelta::Max()`, formatting as
/// `2562047788:00:54`) for unknown/infinite durations such as live or MSE/HLS streams,
/// and other backends may emit `u64::MAX`, `AV_NOPTS_VALUE`, or 32-bit ms sentinels.
pub(crate) const MAX_MPRIS_TIME_US: u64 = 7 * 24 * 3600 * 1_000_000;

/// Minimum plausible track duration before mid-track length growth is treated as
/// MSE gapless concatenation (avoids tripping on early container/HLS header probing).
const STITCH_MIN_BASE_LENGTH_US: u64 = 15_000_000;
/// Benign container/VBR duration refinement tolerance on the same track.
const STITCH_LENGTH_JITTER_US: u64 = 3_000_000;
/// Cumulative same-track duration growth above the initial track length confirming that
/// subsequent track segments (either whole-track or incremental ~6s CMAF chunks) were
/// appended into the MSE `SourceBuffer`.
const STITCH_LENGTH_JUMP_US: u64 = 15_000_000;
/// Raw position at or below this threshold indicates the player reset to track start.
const STITCH_RESET_POS_US: u64 = 3_000_000;
/// Track observed near `0:00`, so its initial finite `mpris:length` is anchored at start.
const STITCH_NEAR_ZERO_US: u64 = 10_000_000;
/// Minimum raw position to treat a non-resetting metadata transition as MSE-stitched.
const STITCH_CONTINUATION_MIN_POS_US: u64 = 15_000_000;
/// Maximum drift between previous and current raw positions on a natural gapless switch.
const STITCH_CONTINUATION_DRIFT_US: u64 = 10_000_000;
/// Tolerance for unchanged cumulative MSE buffer length across a track transition.
const STITCH_LENGTH_MATCH_TOL_US: u64 = 2_000_000;
/// Tolerance for self-healing overshoot past a locked length.
const STITCH_END_BOUNDARY_TOL_US: u64 = 5_000_000;
/// Minimum remaining buffer past `pos_us` confirming a multi-song buffer on transition.
const STITCH_REMAINING_MIN_US: u64 = 10_000_000;
/// Post-transition window during which a late MSE seek (e.g. manual Next/Prev) re-anchors origin.
const STITCH_LATE_SEEK_WINDOW: Duration = Duration::from_millis(2_500);
/// Post-transition window during which late `<video>` metadata updates re-check `Position`.
const STITCH_POST_CHANGE_SYNC_WINDOW: Duration = Duration::from_secs(3);
/// Tolerance matching `raw_length_us` against a resolved single-track catalog duration.
const CATALOG_SINGLE_TRACK_TOL_US: u64 = 6_000_000;
/// Per-player cache of verified single-track durations for instant MSE replay/back-skip recovery.
const KNOWN_TRACK_CACHE_LIMIT: usize = 32;

fn valid_length_us(length_us: Option<u64>) -> Option<u64> {
    length_us.filter(|&l| l > 0 && l <= MAX_MPRIS_TIME_US)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Tucked into the top center edge of the screen until hovered again.
    Minimized,
    /// Default compact Dynamic Island pill while media is playing.
    Compact,
    /// Enlarged media widget shown while hovering over JAMeWi.
    Expanded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    Previous,
    PlayPause,
    Next,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackIcon {
    /// Album / clip cover art from `mpris:artUrl`.
    Cover(Pixbuf),
    /// Application icon resolved from `DesktopEntry`, bus name, or `Identity`.
    App(Pixbuf),
    /// Default vector music note glyph fallback.
    Fallback,
}

#[derive(Clone, Debug)]
pub struct NowPlaying {
    /// Stable key identifying the player + track so in-place progress ticks keep the same face.
    pub track_key: String,
    pub player_owner: String,
    pub player_name: String,
    pub title: String,
    pub media: MediaInfo,
    pub subtitle_hint: SubtitleHint,
    pub caption_options: Vec<CaptionOption>,
    pub active_caption_index: Option<usize>,
    pub written_lyrics: Arc<str>,
    pub captions: Option<Rc<Timeline>>,
    pub plain_lyrics: Option<Arc<str>>,
    pub live_captions: Option<Rc<Timeline>>,
    pub icon: TrackIcon,
    pub playing: bool,
    pub can_go_previous: bool,
    pub can_go_next: bool,
    pub can_toggle_play: bool,
    pub can_seek: bool,
    pub base_position_us: u64,
    pub position_anchor: Instant,
    pub rate: f64,
}

impl NowPlaying {
    pub fn position_us(&self, now: Instant) -> u64 {
        let raw = if self.playing {
            let elapsed_us = now
                .saturating_duration_since(self.position_anchor)
                .as_micros() as f64
                * self.rate.clamp(0.0, 8.0);
            self.base_position_us
                .saturating_add(elapsed_us.round().max(0.0) as u64)
        } else {
            self.base_position_us
        };
        match valid_length_us(self.media.length_us) {
            Some(len) => raw.min(len),
            None => raw,
        }
    }

    pub fn progress(&self, now: Instant) -> Option<f64> {
        let len = valid_length_us(self.media.length_us)?;
        let pos = self.position_us(now).min(len);
        Some((pos as f64 / len as f64).clamp(0.0, 1.0))
    }

    pub fn timer_label(&self, now: Instant) -> String {
        format_song_timer(self.position_us(now), self.media.length_us)
    }
}

pub fn format_duration_secs(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

pub fn format_song_timer(position_us: u64, length_us: Option<u64>) -> String {
    let pos_secs = if position_us <= MAX_MPRIS_TIME_US {
        position_us / 1_000_000
    } else {
        0
    };
    match valid_length_us(length_us) {
        Some(len_us) => {
            let len_secs = len_us / 1_000_000;
            format!(
                "{}/{}",
                format_duration_secs(pos_secs.min(len_secs)),
                format_duration_secs(len_secs)
            )
        }
        None => format_duration_secs(pos_secs),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StatusSnapshot {
    pub playing: bool,
    pub stage: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub player: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub artist: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub timer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_count: Option<usize>,
}

fn track_slot_key(np: &NowPlaying) -> String {
    if !np.player_owner.is_empty() {
        np.player_owner.clone()
    } else {
        np.track_key.clone()
    }
}

pub struct MediaDesk {
    /// Active soundtracks ordered newest-first (`0` = newest `1/N`, `len - 1` = oldest `N/N`).
    tracks: Vec<NowPlaying>,
    selected: usize,
    /// Stable slot key (`player_owner`, or `track_key` in demo mode) for the soundtrack
    /// the user is currently tracking so background updates never hijack focus.
    selected_slot: Option<String>,
    track_order: HashMap<String, u64>,
    order_seq: u64,
    hovered: bool,
    stage: Stage,
    minimized_awaiting_leave: bool,
}

impl Default for MediaDesk {
    fn default() -> Self {
        Self {
            tracks: Vec::new(),
            selected: 0,
            selected_slot: None,
            track_order: HashMap::new(),
            order_seq: 0,
            hovered: false,
            stage: Stage::Compact,
            minimized_awaiting_leave: false,
        }
    }
}

impl MediaDesk {
    pub fn active(&self) -> Option<&NowPlaying> {
        self.tracks.get(self.selected)
    }

    pub fn active_mut(&mut self) -> Option<&mut NowPlaying> {
        self.tracks.get_mut(self.selected)
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// Returns `(selected_zero_based, total)` for the active soundtrack list (`0` = newest `1/N`).
    pub fn stack_position(&self) -> Option<(usize, usize)> {
        (!self.tracks.is_empty()).then_some((self.selected, self.tracks.len()))
    }

    #[cfg(test)]
    pub fn set_now_playing(&mut self, next: Option<NowPlaying>) {
        match next {
            Some(np) => self.set_tracks(vec![np]),
            None => self.set_tracks(Vec::new()),
        }
    }

    pub fn set_tracks(&mut self, candidates: Vec<NowPlaying>) {
        let keep_paused_slot = (self.hovered && self.stage == Stage::Expanded)
            .then(|| self.active().map(track_slot_key))
            .flatten();

        let mut kept: Vec<NowPlaying> = candidates
            .into_iter()
            .filter(|np| {
                np.playing
                    || keep_paused_slot
                        .as_deref()
                        .is_some_and(|slot| slot == track_slot_key(np))
            })
            .collect();

        if kept.is_empty() {
            self.tracks.clear();
            self.selected = 0;
            self.selected_slot = None;
            self.track_order.clear();
            self.hovered = false;
            self.minimized_awaiting_leave = false;
            self.stage = Stage::Compact;
            return;
        }

        let live_keys: HashSet<String> = kept.iter().map(track_slot_key).collect();
        self.track_order.retain(|k, _| live_keys.contains(k));
        let mut new_playing_started = false;
        for np in &kept {
            let key = track_slot_key(np);
            if !self.track_order.contains_key(&key) {
                self.order_seq = self.order_seq.wrapping_add(1);
                self.track_order.insert(key, self.order_seq);
                if np.playing {
                    new_playing_started = true;
                }
            }
        }
        // Newest-first (`1/N` = most recently started soundtrack, `N/N` = oldest).
        kept.sort_by(|a, b| {
            let ka = track_slot_key(a);
            let kb = track_slot_key(b);
            let oa = self.track_order.get(&ka).copied().unwrap_or(0);
            let ob = self.track_order.get(&kb).copied().unwrap_or(0);
            ob.cmp(&oa).then_with(|| ka.cmp(&kb))
        });

        let was_none = self.tracks.is_empty();
        // Always show the newest soundtrack by default when starting fresh or when a new
        // soundtrack starts playing; otherwise stay pinned to the soundtrack the user chose.
        let next_selected = if was_none || new_playing_started {
            0
        } else if let Some(slot) = self.selected_slot.as_deref() {
            kept.iter()
                .position(|np| track_slot_key(np) == slot)
                .unwrap_or_else(|| self.selected.min(kept.len().saturating_sub(1)))
        } else {
            self.selected.min(kept.len().saturating_sub(1))
        };

        self.tracks = kept;
        self.selected = next_selected;
        self.selected_slot = self.tracks.get(self.selected).map(track_slot_key);

        if was_none {
            self.minimized_awaiting_leave = false;
            self.stage = if self.hovered {
                Stage::Expanded
            } else {
                Stage::Compact
            };
        } else if self.stage != Stage::Minimized {
            self.stage = if self.hovered {
                Stage::Expanded
            } else {
                Stage::Compact
            };
        }
    }

    /// Steps to the previous active soundtrack (`‹`: e.g. `2/3` -> `1/3`).
    pub fn select_prev_track(&mut self) -> bool {
        if self.tracks.len() <= 1 || self.selected == 0 {
            return false;
        }
        let target_slot = track_slot_key(&self.tracks[self.selected - 1]);
        if !self.tracks[self.selected].playing {
            let removed = self.tracks.remove(self.selected);
            self.track_order.remove(&track_slot_key(&removed));
        }
        self.selected = self
            .tracks
            .iter()
            .position(|np| track_slot_key(np) == target_slot)
            .unwrap_or_else(|| self.selected.saturating_sub(1));
        self.selected_slot = self.tracks.get(self.selected).map(track_slot_key);
        true
    }

    /// Steps to the next active soundtrack (`›`: e.g. `1/3` -> `2/3`).
    pub fn select_next_track(&mut self) -> bool {
        if self.selected + 1 >= self.tracks.len() {
            return false;
        }
        let target_slot = track_slot_key(&self.tracks[self.selected + 1]);
        if !self.tracks[self.selected].playing {
            let removed = self.tracks.remove(self.selected);
            self.track_order.remove(&track_slot_key(&removed));
        }
        self.selected = self
            .tracks
            .iter()
            .position(|np| track_slot_key(np) == target_slot)
            .unwrap_or_else(|| (self.selected + 1).min(self.tracks.len().saturating_sub(1)));
        self.selected_slot = self.tracks.get(self.selected).map(track_slot_key);
        true
    }

    fn prune_paused_tracks(&mut self) -> bool {
        if self.tracks.iter().all(|np| np.playing) {
            return false;
        }
        let prev_slot = self.selected_slot.clone();
        self.tracks.retain(|np| np.playing);
        let live_keys: HashSet<String> = self.tracks.iter().map(track_slot_key).collect();
        self.track_order.retain(|k, _| live_keys.contains(k));
        if self.tracks.is_empty() {
            self.selected = 0;
            self.selected_slot = None;
        } else {
            self.selected = prev_slot
                .as_deref()
                .and_then(|slot| self.tracks.iter().position(|np| track_slot_key(np) == slot))
                .unwrap_or_else(|| self.selected.min(self.tracks.len().saturating_sub(1)));
            self.selected_slot = self.tracks.get(self.selected).map(track_slot_key);
        }
        true
    }

    pub fn hover(&mut self, inside: bool) -> bool {
        if self.tracks.is_empty() {
            let changed =
                self.hovered || self.stage != Stage::Compact || self.minimized_awaiting_leave;
            self.hovered = false;
            self.minimized_awaiting_leave = false;
            self.stage = Stage::Compact;
            return changed;
        }

        if !inside {
            self.hovered = false;
            self.minimized_awaiting_leave = false;
            if self.stage == Stage::Minimized {
                return false;
            }
            let pruned = self.prune_paused_tracks();
            if self.tracks.is_empty() {
                self.stage = Stage::Compact;
                return true;
            }
            let stage_changed = self.stage != Stage::Compact;
            self.stage = Stage::Compact;
            return pruned || stage_changed;
        }

        self.hovered = true;
        if self.stage == Stage::Minimized {
            if self.minimized_awaiting_leave {
                return false;
            }
            self.stage = Stage::Expanded;
            return true;
        }
        if self.stage != Stage::Expanded {
            self.stage = Stage::Expanded;
            return true;
        }
        false
    }

    pub fn minimize(&mut self) -> bool {
        if self.tracks.is_empty() {
            return false;
        }
        let pruned = self.prune_paused_tracks();
        if self.tracks.is_empty() {
            self.hovered = false;
            self.minimized_awaiting_leave = false;
            self.stage = Stage::Compact;
            return true;
        }
        if self.stage == Stage::Minimized {
            return pruned;
        }
        self.stage = Stage::Minimized;
        self.minimized_awaiting_leave = self.hovered;
        true
    }

    /// Roll back out of the lip at the top edge because another island in it did.
    pub fn unroll(&mut self) -> bool {
        if self.stage != Stage::Minimized {
            return false;
        }
        self.minimized_awaiting_leave = false;
        self.stage = if self.hovered { Stage::Expanded } else { Stage::Compact };
        true
    }

    pub fn toggle_expand(&mut self) -> bool {
        if self.tracks.is_empty() {
            return false;
        }
        self.minimized_awaiting_leave = false;
        self.stage = match self.stage {
            Stage::Minimized | Stage::Compact => Stage::Expanded,
            Stage::Expanded => Stage::Compact,
        };
        true
    }

    pub fn snapshot(&self, now: Instant) -> StatusSnapshot {
        let count = self.tracks.len();
        match self.active() {
            Some(np) => StatusSnapshot {
                playing: np.playing,
                stage: match self.stage {
                    Stage::Minimized => "minimized",
                    Stage::Compact => "compact",
                    Stage::Expanded => "expanded",
                },
                player: np.player_name.clone(),
                title: np.title.clone(),
                artist: np.media.artist.clone(),
                caption: np
                    .captions
                    .as_ref()
                    .and_then(|t| t.at(np.position_us(now)))
                    .map(|cue| cue.text.clone()),
                timer: np.timer_label(now),
                progress: np.progress(now),
                track_index: (count > 1).then_some(self.selected + 1),
                track_count: (count > 1).then_some(count),
            },
            None => StatusSnapshot {
                playing: false,
                stage: "hidden",
                player: String::new(),
                title: String::new(),
                artist: String::new(),
                caption: None,
                timer: String::new(),
                progress: None,
                track_index: None,
                track_count: None,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl PlaybackStatus {
    fn from_str(s: &str) -> Self {
        match s.trim() {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ParsedMetadata {
    track_id: String,
    media: MediaInfo,
    written_lyrics: Arc<str>,
    art_url: String,
}

fn metadata_changed_track(prev: &ParsedMetadata, next: &ParsedMetadata) -> bool {
    if !prev.track_id.is_empty() && !next.track_id.is_empty() && prev.track_id != next.track_id {
        return true;
    }
    let field_switched = |a: &str, b: &str| !a.is_empty() && !b.is_empty() && a != b;
    field_switched(&prev.media.url, &next.media.url)
        || field_switched(&prev.media.title, &next.media.title)
        || (prev.media.title == next.media.title
            && !next.media.title.is_empty()
            && (field_switched(&prev.media.artist, &next.media.artist)
                || field_switched(&prev.media.album, &next.media.album)))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TrackSignature {
    title: String,
    artist: String,
    album: String,
}

fn track_signature(meta: &ParsedMetadata) -> Option<TrackSignature> {
    let title = meta.media.title.trim();
    if title.is_empty() {
        return None;
    }
    Some(TrackSignature {
        title: title.to_lowercase(),
        artist: meta.media.artist.trim().to_lowercase(),
        album: meta.media.album.trim().to_lowercase(),
    })
}

struct PlayerRecord {
    bus_name: String,
    identity: String,
    desktop_entry: String,
    status: PlaybackStatus,
    playing_seq: u64,
    meta: ParsedMetadata,
    track_generation: u64,
    position_seq: u64,
    can_go_previous: bool,
    can_go_next: bool,
    can_play: bool,
    can_pause: bool,
    can_seek: bool,
    raw_position_us: u64,
    position_anchor: Instant,
    rate: f64,
    raw_length_us: Option<u64>,
    stitched_stream: bool,
    stitched_since: Option<Instant>,
    prev_was_stitched: bool,
    prev_stitched_short_lived: bool,
    track_origin_us: u64,
    track_initial_length_us: Option<u64>,
    track_length_us: Option<u64>,
    catalog_length_us: Option<u64>,
    track_length_is_exact_stream: bool,
    prev_track_exact_end_us: Option<u64>,
    track_started_near_zero: bool,
    awaiting_track_position: bool,
    track_changed_at: Option<Instant>,
    prev_track_raw_pos_us: u64,
    prev_track_origin_us: u64,
    prev_track_raw_length_us: Option<u64>,
    prev_track_started_near_zero: bool,
    prev_track_sig: Option<TrackSignature>,
    same_track_id_transition: bool,
    known_track_lengths: HashMap<TrackSignature, u64>,
    /// Remembered `(track_origin_us, min_buffer_len_us)` for mid-buffer MSE tracks so
    /// switching to another browser tab (e.g. YouTube) and back restores the exact clock.
    known_track_origins: HashMap<TrackSignature, (u64, u64)>,
    app_icon: Option<Pixbuf>,
    app_icon_resolved: bool,
}

impl PlayerRecord {
    fn new(bus_name: String) -> Self {
        Self {
            bus_name,
            identity: String::new(),
            desktop_entry: String::new(),
            status: PlaybackStatus::Stopped,
            playing_seq: 0,
            meta: ParsedMetadata::default(),
            track_generation: 0,
            position_seq: 0,
            can_go_previous: true,
            can_go_next: true,
            can_play: true,
            can_pause: true,
            can_seek: false,
            raw_position_us: 0,
            position_anchor: Instant::now(),
            rate: 1.0,
            raw_length_us: None,
            stitched_stream: false,
            stitched_since: None,
            prev_was_stitched: false,
            prev_stitched_short_lived: false,
            track_origin_us: 0,
            track_initial_length_us: None,
            track_length_us: None,
            catalog_length_us: None,
            track_length_is_exact_stream: false,
            prev_track_exact_end_us: None,
            track_started_near_zero: false,
            awaiting_track_position: false,
            track_changed_at: None,
            prev_track_raw_pos_us: 0,
            prev_track_origin_us: 0,
            prev_track_raw_length_us: None,
            prev_track_started_near_zero: false,
            prev_track_sig: None,
            same_track_id_transition: false,
            known_track_lengths: HashMap::new(),
            known_track_origins: HashMap::new(),
            app_icon: None,
            app_icon_resolved: false,
        }
    }

    fn record_known_origin(&mut self, meta: &ParsedMetadata, origin_us: u64, buf_len_us: u64) {
        if origin_us == 0 {
            return;
        }
        let Some(sig) = track_signature(meta) else {
            return;
        };
        if self.known_track_origins.len() >= KNOWN_TRACK_CACHE_LIMIT
            && !self.known_track_origins.contains_key(&sig)
        {
            self.known_track_origins.clear();
        }
        self.known_track_origins.insert(sig, (origin_us, buf_len_us));
    }

    fn lookup_known_origin(&self, meta: &ParsedMetadata) -> Option<(u64, u64)> {
        let sig = track_signature(meta)?;
        self.known_track_origins.get(&sig).copied()
    }

    fn clear_known_origin(&mut self, meta: &ParsedMetadata) {
        if let Some(sig) = track_signature(meta) {
            self.known_track_origins.remove(&sig);
        }
    }

    fn matched_known_origin(&self, pos_us: u64, max_offset_us: Option<u64>) -> Option<u64> {
        let (origin, min_buf_len) = self.lookup_known_origin(&self.meta)?;
        if origin == 0 || pos_us < origin {
            return None;
        }
        if !self
            .raw_length_us
            .is_some_and(|r| r.saturating_add(STITCH_LENGTH_MATCH_TOL_US) >= min_buf_len)
        {
            return None;
        }
        if max_offset_us.is_some_and(|limit| pos_us.saturating_sub(origin) > limit) {
            return None;
        }
        Some(origin)
    }

    fn record_known_length(&mut self, meta: &ParsedMetadata, len_us: u64) {
        let Some(sig) = track_signature(meta) else {
            return;
        };
        let Some(valid) = valid_length_us(Some(len_us)).filter(|&l| l >= STITCH_MIN_BASE_LENGTH_US)
        else {
            return;
        };
        if self.known_track_lengths.len() >= KNOWN_TRACK_CACHE_LIMIT
            && !self.known_track_lengths.contains_key(&sig)
        {
            self.known_track_lengths.clear();
        }
        self.known_track_lengths.insert(sig, valid);
    }

    fn lookup_known_length(&self, meta: &ParsedMetadata) -> Option<u64> {
        let sig = track_signature(meta)?;
        self.known_track_lengths.get(&sig).copied()
    }

    fn is_browser(&self) -> bool {
        is_browser_player(
            &self.desktop_entry,
            &self.bus_name,
            &self.identity,
            &self.meta.track_id,
            &self.meta.art_url,
        )
    }

    fn display_player_name(&self) -> String {
        let id = self.identity.trim();
        if !id.is_empty() {
            return id.to_owned();
        }
        let short = short_bus_player_name(&self.bus_name);
        if short.is_empty() {
            String::from("Media")
        } else {
            let mut chars = short.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::from("Media"),
            }
        }
    }

    fn display_title(&self) -> String {
        if !self.meta.media.title.is_empty() {
            self.meta.media.title.clone()
        } else if !self.meta.media.artist.is_empty() {
            self.meta.media.artist.clone()
        } else {
            self.display_player_name()
        }
    }

    fn track_key(&self, owner: &str) -> String {
        if !self.meta.track_id.is_empty() {
            format!("{}::{}::{}", owner, self.meta.track_id, self.track_generation)
        } else {
            format!(
                "{}::{}::{}",
                owner,
                self.display_title(),
                self.track_generation
            )
        }
    }

    fn current_raw_position_us(&self, now: Instant) -> u64 {
        if self.status == PlaybackStatus::Playing {
            let elapsed = now
                .saturating_duration_since(self.position_anchor)
                .as_micros() as f64
                * self.rate.clamp(0.0, 8.0);
            self.raw_position_us
                .saturating_add(elapsed.round().max(0.0) as u64)
        } else {
            self.raw_position_us
        }
    }

    fn effective_length_us(&self) -> Option<u64> {
        valid_length_us(self.track_length_us)
    }

    fn effective_base_position_us(&self) -> u64 {
        self.raw_position_us.saturating_sub(self.track_origin_us)
    }

    fn reset_timeline(&mut self, now: Instant) {
        self.position_seq = self.position_seq.wrapping_add(1);
        self.raw_position_us = 0;
        self.position_anchor = now;
        self.stitched_stream = false;
        self.stitched_since = None;
        self.prev_was_stitched = false;
        self.prev_stitched_short_lived = false;
        self.track_origin_us = 0;
        self.track_initial_length_us = self.raw_length_us;
        self.track_length_us = self.raw_length_us;
        self.catalog_length_us = None;
        self.track_length_is_exact_stream = self.raw_length_us.is_some();
        self.prev_track_exact_end_us = None;
        self.track_started_near_zero = false;
        self.awaiting_track_position = false;
        self.track_changed_at = None;
        self.prev_track_raw_pos_us = 0;
        self.prev_track_origin_us = 0;
        self.prev_track_raw_length_us = None;
        self.prev_track_started_near_zero = false;
        self.prev_track_sig = None;
        self.same_track_id_transition = false;
    }

    fn is_stitched_transition(&self, pos_us: u64) -> bool {
        if !self.same_track_id_transition || pos_us < STITCH_CONTINUATION_MIN_POS_US {
            return false;
        }
        let (Some(prev_len), Some(new_len)) = (self.prev_track_raw_length_us, self.raw_length_us)
        else {
            return false;
        };
        if new_len <= pos_us.saturating_add(STITCH_REMAINING_MIN_US) {
            return false;
        }
        // 1. Unchanged cumulative MSE buffer length across a track change (covers both
        //    gapless continuation and manual Next/track selection inside a stitched buffer).
        if new_len.abs_diff(prev_len) <= STITCH_LENGTH_MATCH_TOL_US {
            return true;
        }
        // 2. Cumulative MSE buffer grew across a continuous non-resetting transition
        //    (covers both whole-track and incremental ~6s CMAF appends without dead zones).
        //    Playback must continue monotonically forward (never jumping backwards across tabs).
        new_len > prev_len.saturating_add(STITCH_LENGTH_MATCH_TOL_US)
            && pos_us.saturating_add(1_500_000) >= self.prev_track_raw_pos_us
            && pos_us <= self.prev_track_raw_pos_us.saturating_add(STITCH_CONTINUATION_DRIFT_US)
    }

    fn resolve_reset_at_zero(&mut self) -> bool {
        let prev_stitched = self.stitched_stream;
        let prev_origin = self.track_origin_us;
        let prev_len = self.track_length_us;

        let meta_snapshot = self.meta.clone();
        self.clear_known_origin(&meta_snapshot);
        self.track_origin_us = 0;
        self.track_started_near_zero = true;

        let known = self
            .catalog_length_us
            .or_else(|| self.lookup_known_length(&self.meta));

        if let Some(k_len) = known {
            if self
                .raw_length_us
                .is_some_and(|r| r >= k_len.saturating_add(STITCH_LENGTH_JUMP_US))
            {
                self.stitched_stream = true;
                self.catalog_length_us = Some(k_len);
                self.track_initial_length_us = Some(k_len);
                self.track_length_us = Some(k_len);
            } else {
                self.stitched_stream = false;
                self.stitched_since = None;
                self.track_initial_length_us = self.raw_length_us.or(Some(k_len));
                self.track_length_us = self.raw_length_us.or(Some(k_len));
            }
        } else {
            let same_buffer_len = matches!(
                (self.prev_track_raw_length_us, self.raw_length_us),
                (Some(prev), Some(curr)) if curr.abs_diff(prev) <= STITCH_LENGTH_MATCH_TOL_US
            );
            if !self.prev_was_stitched
                || !self.same_track_id_transition
                || self.prev_stitched_short_lived
                || !same_buffer_len
            {
                self.stitched_stream = false;
                self.stitched_since = None;
                self.track_initial_length_us = self.raw_length_us;
                self.track_length_us = self.raw_length_us;
            } else {
                // Seeked back to 0:00 of the exact same multi-song MSE buffer before catalog
                // duration resolved; suppress the combined multi-song length until resolved.
                self.stitched_stream = true;
                self.track_initial_length_us = None;
                self.track_length_us = None;
            }
        }

        self.track_length_is_exact_stream = !self.stitched_stream && self.raw_length_us.is_some();

        self.stitched_stream != prev_stitched
            || self.track_origin_us != prev_origin
            || self.track_length_us != prev_len
    }

    fn maybe_learn_prev_track_length(&mut self, pos_us: u64, is_seeked: bool) {
        if is_seeked
            || !self.prev_track_started_near_zero
            || pos_us.abs_diff(self.prev_track_raw_pos_us) > STITCH_RESET_POS_US
        {
            return;
        }
        let Some(sig) = self.prev_track_sig.clone() else {
            return;
        };
        if self.known_track_lengths.contains_key(&sig) {
            return;
        }
        let played_us = self
            .prev_track_raw_pos_us
            .saturating_sub(self.prev_track_origin_us);
        if played_us >= STITCH_MIN_BASE_LENGTH_US {
            if self.known_track_lengths.len() >= KNOWN_TRACK_CACHE_LIMIT {
                self.known_track_lengths.clear();
            }
            self.known_track_lengths.insert(sig, played_us);
        }
    }

    /// Applies a verified single-track catalog duration (e.g. from LRCLIB or yt-dlp)
    /// when MPRIS omits `mpris:length` or reports a multi-song MSE-stitched / pre-roll ad length.
    fn apply_catalog_duration(&mut self, catalog_len_us: u64, now: Instant) -> bool {
        let Some(cat_len) = valid_length_us(Some(catalog_len_us)) else {
            return false;
        };
        let meta_snapshot = self.meta.clone();
        self.record_known_length(&meta_snapshot, cat_len);

        // If the player's current `raw_length_us` actually matches the resolved single-track
        // catalog duration, the buffer holds ONLY this single track starting at 0:00 — never
        // a multi-song MSE stream — so un-stitch cleanly and clear any bogus non-zero origin.
        if self.stitched_stream
            && self
                .raw_length_us
                .is_some_and(|r| r.abs_diff(cat_len) <= CATALOG_SINGLE_TRACK_TOL_US)
        {
            let exact = self.raw_length_us.unwrap_or(cat_len);
            let meta_snapshot = self.meta.clone();
            self.clear_known_origin(&meta_snapshot);
            self.stitched_stream = false;
            self.stitched_since = None;
            self.track_origin_us = 0;
            self.catalog_length_us = Some(cat_len);
            self.track_initial_length_us = Some(exact);
            self.track_length_us = Some(exact);
            self.track_length_is_exact_stream = self.raw_length_us.is_some();
            return true;
        }

        let cur_track_pos = self
            .current_raw_position_us(now)
            .saturating_sub(self.track_origin_us);
        if cur_track_pos > cat_len.saturating_add(STITCH_END_BOUNDARY_TOL_US) {
            // Mid-session join where `track_origin_us` could not be observed yet: hide
            // the stitched multi-song buffer length immediately without clamping position.
            if !self.stitched_stream
                && cat_len >= STITCH_MIN_BASE_LENGTH_US
                && self
                    .raw_length_us
                    .is_some_and(|r| r >= cat_len.saturating_add(STITCH_LENGTH_JUMP_US))
            {
                self.stitched_stream = true;
                self.stitched_since = Some(now);
                self.track_length_us = None;
                self.track_length_is_exact_stream = false;
                return true;
            }
            return false;
        }

        if self.track_length_us.is_none() {
            self.catalog_length_us = Some(cat_len);
            self.track_length_us = Some(cat_len);
            self.track_length_is_exact_stream = false;
            if cat_len >= STITCH_MIN_BASE_LENGTH_US
                && self
                    .raw_length_us
                    .is_some_and(|r| r >= cat_len.saturating_add(STITCH_LENGTH_JUMP_US))
            {
                self.stitched_stream = true;
                self.stitched_since = Some(now);
                self.track_initial_length_us = Some(cat_len);
            }
            return true;
        }

        if let Some(cur_len) = self.track_length_us {
            if cat_len >= STITCH_MIN_BASE_LENGTH_US
                && cur_len >= cat_len.saturating_add(STITCH_LENGTH_JUMP_US)
            {
                self.stitched_stream = true;
                self.stitched_since = Some(now);
                self.catalog_length_us = Some(cat_len);
                self.track_initial_length_us = Some(cat_len);
                self.track_length_us = Some(cat_len);
                self.track_length_is_exact_stream = false;
                return true;
            }
        }

        self.catalog_length_us = Some(cat_len);
        false
    }

    /// Updates track metadata and detects MSE-stitched stream behavior.
    /// Returns `true` when an async `Position` fetch is needed for a new track.
    fn apply_metadata(
        &mut self,
        next_meta: ParsedMetadata,
        inline_pos_us: Option<u64>,
        initial_snapshot: bool,
        now: Instant,
    ) -> bool {
        let was_empty = self.meta.track_id.is_empty()
            && self.meta.media.title.is_empty()
            && self.meta.media.url.is_empty();
        let track_changed = !initial_snapshot && metadata_changed_track(&self.meta, &next_meta);
        let next_raw_len = valid_length_us(next_meta.media.length_us);

        if track_changed {
            let prev_raw_pos = self.current_raw_position_us(now);
            let prev_raw_len = self.raw_length_us;
            let prev_stitched = self.stitched_stream;
            let same_track_id =
                !next_meta.track_id.is_empty() && next_meta.track_id == self.meta.track_id;
            let prev_exact_end_us =
                if self.track_length_is_exact_stream && self.track_started_near_zero {
                    self.track_length_us
                        .map(|len| self.track_origin_us.saturating_add(len))
                } else {
                    None
                };

            if prev_stitched && self.track_origin_us > 0 {
                if let Some(buf_len) = prev_raw_len {
                    let prev_meta = self.meta.clone();
                    self.record_known_origin(&prev_meta, self.track_origin_us, buf_len);
                }
            }

            self.prev_track_sig = track_signature(&self.meta);
            self.prev_track_origin_us = self.track_origin_us;
            self.prev_track_started_near_zero = self.track_started_near_zero;
            self.prev_track_exact_end_us = prev_exact_end_us;
            self.prev_was_stitched = prev_stitched;
            self.prev_stitched_short_lived = prev_stitched
                && self
                    .stitched_since
                    .is_some_and(|t| now.saturating_duration_since(t) <= STITCH_POST_CHANGE_SYNC_WINDOW);

            self.track_generation = self.track_generation.wrapping_add(1);
            self.position_seq = self.position_seq.wrapping_add(1);
            self.track_changed_at = Some(now);
            self.prev_track_raw_pos_us = prev_raw_pos;
            self.prev_track_raw_length_us = prev_raw_len;
            self.same_track_id_transition = same_track_id;
            self.catalog_length_us = None;

            let known_len = self.lookup_known_length(&next_meta);
            let same_mse_buffer = matches!(
                (prev_raw_len, next_raw_len),
                (Some(prev), Some(next)) if next.saturating_add(STITCH_LENGTH_MATCH_TOL_US) >= prev
            );
            self.meta = next_meta;
            self.raw_length_us = next_raw_len;

            if !same_track_id {
                self.track_origin_us = 0;
                self.raw_position_us = 0;
                self.position_anchor = now;
                if let (Some(k_len), Some(r_len)) = (known_len, next_raw_len) {
                    if r_len >= k_len.saturating_add(STITCH_LENGTH_JUMP_US) {
                        self.stitched_stream = true;
                        self.stitched_since = Some(now);
                        self.catalog_length_us = Some(k_len);
                        self.track_initial_length_us = Some(k_len);
                        self.track_length_us = Some(k_len);
                    } else {
                        self.stitched_stream = false;
                        self.stitched_since = None;
                        self.track_initial_length_us = Some(r_len);
                        self.track_length_us = Some(r_len);
                    }
                } else {
                    self.stitched_stream = false;
                    self.stitched_since = None;
                    self.track_initial_length_us = next_raw_len;
                    self.track_length_us = next_raw_len;
                }
                self.track_length_is_exact_stream = !self.stitched_stream && next_raw_len.is_some();
                self.track_started_near_zero =
                    inline_pos_us.is_none_or(|p| p <= STITCH_NEAR_ZERO_US);
                self.awaiting_track_position = true;
            } else if self.stitched_stream && same_mse_buffer {
                // Tentatively rebase to the prior raw position so a genuine gapless transition
                // reads 0:00 immediately; `apply_raw_position` will verify `is_stitched_transition`
                // and un-stitch cleanly if this was actually a cross-tab switch.
                self.track_origin_us = prev_raw_pos;
                self.raw_position_us = prev_raw_pos;
                self.position_anchor = now;
                self.catalog_length_us = known_len;
                self.track_initial_length_us = known_len;
                self.track_length_us = known_len;
                self.track_length_is_exact_stream = false;
                self.track_started_near_zero = false;
                self.awaiting_track_position = true;
            } else {
                self.track_origin_us = 0;
                self.raw_position_us = 0;
                self.position_anchor = now;
                if let (Some(k_len), Some(r_len)) = (known_len, next_raw_len) {
                    if r_len >= k_len.saturating_add(STITCH_LENGTH_JUMP_US) {
                        self.stitched_stream = true;
                        self.stitched_since = Some(now);
                        self.catalog_length_us = Some(k_len);
                        self.track_initial_length_us = Some(k_len);
                        self.track_length_us = Some(k_len);
                    } else {
                        self.stitched_stream = false;
                        self.stitched_since = None;
                        self.track_initial_length_us = Some(r_len);
                        self.track_length_us = Some(r_len);
                    }
                } else {
                    self.stitched_stream = false;
                    self.stitched_since = None;
                    self.track_initial_length_us = next_raw_len;
                    self.track_length_us = next_raw_len;
                }
                self.track_length_is_exact_stream = !self.stitched_stream && next_raw_len.is_some();
                self.track_started_near_zero =
                    inline_pos_us.is_none_or(|p| p <= STITCH_NEAR_ZERO_US);
                self.awaiting_track_position = true;
            }
            return inline_pos_us.is_none();
        }

        if initial_snapshot || was_empty {
            let known_len = self.lookup_known_length(&next_meta);
            self.meta = next_meta;
            self.raw_length_us = next_raw_len;
            self.prev_was_stitched = false;
            self.prev_stitched_short_lived = false;
            self.track_origin_us = 0;
            self.catalog_length_us = None;

            if let (Some(k_len), Some(r_len)) = (known_len, next_raw_len) {
                if r_len >= k_len.saturating_add(STITCH_LENGTH_JUMP_US) {
                    self.stitched_stream = true;
                    self.stitched_since = Some(now);
                    self.catalog_length_us = Some(k_len);
                    self.track_initial_length_us = Some(k_len);
                    self.track_length_us = Some(k_len);
                } else {
                    self.stitched_stream = false;
                    self.stitched_since = None;
                    self.track_initial_length_us = Some(r_len);
                    self.track_length_us = Some(r_len);
                }
            } else {
                self.stitched_stream = false;
                self.stitched_since = None;
                self.track_initial_length_us = next_raw_len;
                self.track_length_us = next_raw_len;
            }
            self.track_length_is_exact_stream = !self.stitched_stream && next_raw_len.is_some();

            if let Some(pos) = inline_pos_us {
                self.track_started_near_zero = pos <= STITCH_NEAR_ZERO_US;
                self.awaiting_track_position = false;
                self.track_changed_at = None;
                return false;
            }

            // `PropertiesChanged` on a freshly started track omits `Position`; keep near-zero
            // provisional state when clock was at 0 and immediately request `Get("Position")`.
            self.track_started_near_zero =
                !initial_snapshot && self.raw_position_us <= STITCH_NEAR_ZERO_US;
            self.awaiting_track_position = true;
            self.track_changed_at = if initial_snapshot { None } else { Some(now) };
            return true;
        }

        self.meta = next_meta;

        if self.stitched_stream {
            let prev_raw_len = self.raw_length_us;
            let len_changed = next_raw_len.is_some() && next_raw_len != prev_raw_len;
            if let Some(new_len) = next_raw_len {
                self.raw_length_us = Some(new_len);
                let matches_catalog = self
                    .catalog_length_us
                    .is_some_and(|cat| new_len.abs_diff(cat) <= CATALOG_SINGLE_TRACK_TOL_US);
                let buffer_replaced_shorter = prev_raw_len
                    .is_some_and(|prev| new_len.saturating_add(STITCH_LENGTH_JUMP_US) <= prev)
                    || (self.track_origin_us > 0
                        && new_len <= self.track_origin_us.saturating_add(STITCH_REMAINING_MIN_US));
                if matches_catalog || buffer_replaced_shorter {
                    let meta_snapshot = self.meta.clone();
                    self.clear_known_origin(&meta_snapshot);
                    self.stitched_stream = false;
                    self.stitched_since = None;
                    self.track_origin_us = 0;
                    self.track_initial_length_us = Some(new_len);
                    self.track_length_us = Some(new_len);
                    self.track_length_is_exact_stream = true;
                    return inline_pos_us.is_none();
                }
            }
            if let Some(pos) = inline_pos_us {
                if pos <= STITCH_RESET_POS_US {
                    self.resolve_reset_at_zero();
                }
                return false;
            }
            let in_transition_window = self
                .track_changed_at
                .is_some_and(|t| now.saturating_duration_since(t) <= STITCH_POST_CHANGE_SYNC_WINDOW);
            return len_changed && in_transition_window;
        }

        let Some(new_len) = next_raw_len else {
            self.raw_length_us = None;
            if self.catalog_length_us.is_none() {
                self.track_length_us = None;
                self.track_length_is_exact_stream = false;
            }
            return false;
        };

        let Some(base_len) = self
            .track_initial_length_us
            .filter(|&b| b >= STITCH_MIN_BASE_LENGTH_US)
        else {
            // Initial stream probing (`None` or tiny <15s segment -> full finite length).
            self.raw_length_us = Some(new_len);
            self.track_initial_length_us = Some(new_len);
            if self.catalog_length_us.is_none() {
                self.track_length_us = Some(new_len);
                self.track_length_is_exact_stream = true;
            }
            return false;
        };

        self.raw_length_us = Some(new_len);

        if new_len >= base_len.saturating_add(STITCH_LENGTH_JUMP_US) {
            if self.track_origin_us == 0
                && self
                    .catalog_length_us
                    .is_some_and(|cat| new_len.abs_diff(cat) <= CATALOG_SINGLE_TRACK_TOL_US)
            {
                // Pre-roll ad ended and the real video matching `catalog_length_us` loaded.
                self.stitched_stream = false;
                self.stitched_since = None;
                self.track_initial_length_us = Some(new_len);
                self.track_length_us = Some(new_len);
                self.track_length_is_exact_stream = true;
                return inline_pos_us.is_none();
            }
            // Cumulative growth >= 15s above initial length (covers both single-step track
            // appends and incremental ~6s HLS/CMAF segment appends without ratcheting).
            self.stitched_stream = true;
            self.stitched_since = Some(now);
            let possible_preroll_ad = self.catalog_length_us.is_none()
                && base_len <= 65_000_000
                && self.meta.media.album.trim().is_empty()
                && self.is_browser();
            if let Some(cat_len) = self.catalog_length_us {
                self.track_length_us = Some(cat_len);
                self.track_length_is_exact_stream = false;
            } else if self.track_started_near_zero {
                if !possible_preroll_ad {
                    let meta_snapshot = self.meta.clone();
                    self.record_known_length(&meta_snapshot, base_len);
                }
                self.track_length_us = Some(base_len);
            } else {
                self.track_length_us = None;
                self.track_length_is_exact_stream = false;
            }
            return possible_preroll_ad && inline_pos_us.is_none();
        }

        if new_len <= base_len.saturating_add(STITCH_LENGTH_JITTER_US) {
            // Minor header refinement (<= +3s or shorter); never ratchet `base_len` upward.
            if new_len < base_len && new_len >= STITCH_MIN_BASE_LENGTH_US {
                self.track_initial_length_us = Some(new_len);
            }
            if self.catalog_length_us.is_none() {
                self.track_length_us = Some(new_len);
                self.track_length_is_exact_stream = true;
            }
        }
        // For intermediate growth (+3s..+15s, e.g. first 1-2 CMAF chunks of next song),
        // `raw_length_us` tracks the buffer while `track_length_us` holds steady at `base_len`.
        false
    }

    /// Applies an observed raw MPRIS position, un-stitching continuous MSE timelines.
    /// Returns `true` when the widget should re-emit `NowPlaying`.
    fn apply_raw_position(
        &mut self,
        pos_us: u64,
        now: Instant,
        force_emit: bool,
        is_seeked: bool,
    ) -> bool {
        let predicted = self.current_raw_position_us(now);
        let was_awaiting = std::mem::take(&mut self.awaiting_track_position);
        let mut layout_changed = false;

        let post_change_elapsed = if self.status == PlaybackStatus::Playing {
            self.track_changed_at
                .map_or(0, |t| now.saturating_duration_since(t).as_micros() as u64)
        } else {
            0
        };

        if was_awaiting {
            if pos_us <= STITCH_RESET_POS_US {
                layout_changed = self.resolve_reset_at_zero();
            } else if self.is_stitched_transition(pos_us) {
                self.maybe_learn_prev_track_length(pos_us, is_seeked);
                if !self.stitched_stream {
                    self.stitched_since = Some(now);
                }
                self.stitched_stream = true;
                let backdate = if is_seeked {
                    0
                } else if pos_us.abs_diff(self.prev_track_raw_pos_us)
                    <= STITCH_CONTINUATION_DRIFT_US
                {
                    post_change_elapsed.min(2_000_000)
                } else {
                    post_change_elapsed.min(500_000)
                };
                self.track_origin_us = self
                    .matched_known_origin(pos_us, Some(STITCH_END_BOUNDARY_TOL_US))
                    .or_else(|| {
                        (!is_seeked)
                            .then_some(self.prev_track_exact_end_us)
                            .flatten()
                            .filter(|&end_us| {
                                pos_us > end_us
                                    && pos_us <= end_us.saturating_add(STITCH_END_BOUNDARY_TOL_US)
                            })
                    })
                    .unwrap_or_else(|| pos_us.saturating_sub(backdate));
                self.track_length_us = self.catalog_length_us;
                self.track_length_is_exact_stream = false;
                self.track_started_near_zero = false;
                layout_changed = true;
            } else {
                let known = self
                    .catalog_length_us
                    .or_else(|| self.lookup_known_length(&self.meta));
                let restored_origin = self.matched_known_origin(
                    pos_us,
                    known.map(|k| k.saturating_add(STITCH_END_BOUNDARY_TOL_US)),
                );

                if let Some(origin) = restored_origin {
                    self.stitched_stream = true;
                    self.track_origin_us = origin;
                    self.track_started_near_zero = false;
                    self.catalog_length_us = known;
                    self.track_initial_length_us = known;
                    self.track_length_us = known;
                    self.track_length_is_exact_stream = false;
                    layout_changed = true;
                } else if let Some(k_len) = known.filter(|&k| {
                    self.raw_length_us
                        .is_some_and(|r| r >= k.saturating_add(STITCH_LENGTH_JUMP_US))
                }) {
                    // Returning to a known track whose MSE buffer has subsequent songs appended
                    // (e.g. switching back to an Apple Music tab at 1:30): anchor at 0 so the real
                    // elapsed time shows instead of rebasing to 0:00.
                    self.stitched_stream = true;
                    self.track_origin_us = 0;
                    self.catalog_length_us = Some(k_len);
                    self.track_initial_length_us = Some(k_len);
                    self.track_length_us = (pos_us <= k_len.saturating_add(STITCH_END_BOUNDARY_TOL_US))
                        .then_some(k_len);
                    self.track_length_is_exact_stream = false;
                    self.track_started_near_zero = pos_us <= STITCH_NEAR_ZERO_US;
                    layout_changed = true;
                } else {
                    let was_stitched = self.stitched_stream || self.track_origin_us != 0;
                    self.stitched_stream = false;
                    self.stitched_since = None;
                    self.track_origin_us = 0;
                    self.track_started_near_zero = pos_us <= STITCH_NEAR_ZERO_US;
                    self.track_initial_length_us = self.raw_length_us;
                    if self.catalog_length_us.is_none() {
                        self.track_length_us = self.raw_length_us;
                        self.track_length_is_exact_stream = self.raw_length_us.is_some();
                    } else {
                        self.track_length_is_exact_stream = false;
                    }
                    layout_changed = was_stitched;
                }
            }
        } else {
            if !self.stitched_stream && self.track_origin_us == 0 && pos_us <= STITCH_NEAR_ZERO_US {
                self.track_started_near_zero = true;
            }

            let in_late_seek_window = self
                .track_changed_at
                .is_some_and(|t| now.saturating_duration_since(t) <= STITCH_LATE_SEEK_WINDOW);
            let preroll_ad_reset = self.stitched_stream
                && self.track_origin_us == 0
                && self.catalog_length_us.is_none()
                && self.meta.media.album.trim().is_empty()
                && self.is_browser()
                && self.stitched_since.is_some_and(|t| {
                    now.saturating_duration_since(t) <= STITCH_POST_CHANGE_SYNC_WINDOW
                })
                && pos_us <= STITCH_RESET_POS_US
                && (pos_us.saturating_add(1_000_000) < predicted || is_seeked);

            let spa_replaced_stream = self.stitched_stream
                && self.track_origin_us > 0
                && in_late_seek_window
                && self.prev_track_raw_length_us.is_some_and(|prev| {
                    self.raw_length_us
                        .is_some_and(|curr| curr.abs_diff(prev) > STITCH_LENGTH_MATCH_TOL_US)
                })
                && !self.is_stitched_transition(pos_us);

            let late_seek_jump_thresh = if is_seeked {
                1_500_000
            } else {
                STITCH_CONTINUATION_DRIFT_US
            };

            if preroll_ad_reset {
                self.stitched_stream = false;
                self.stitched_since = None;
                self.track_initial_length_us = self.raw_length_us;
                self.track_length_us = self.raw_length_us;
                self.track_length_is_exact_stream = self.raw_length_us.is_some();
                self.track_started_near_zero = true;
                layout_changed = true;
            } else if spa_replaced_stream {
                // YouTube SPA updated `xesam:title` before `<video>` replaced its stream with
                // a new video of a different length that resumed mid-way (e.g. 3:55 / 20:51):
                // clear the tentative stale origin so the real playback position displays.
                let meta_snapshot = self.meta.clone();
                self.clear_known_origin(&meta_snapshot);
                self.stitched_stream = false;
                self.stitched_since = None;
                self.track_origin_us = 0;
                self.track_started_near_zero = pos_us <= STITCH_NEAR_ZERO_US;
                self.track_initial_length_us = self.raw_length_us;
                self.track_length_us = self.raw_length_us.or(self.catalog_length_us);
                self.track_length_is_exact_stream = self.raw_length_us.is_some();
                layout_changed = true;
            } else if (pos_us <= STITCH_RESET_POS_US
                && (self.track_origin_us > STITCH_NEAR_ZERO_US || in_late_seek_window))
                || (!is_seeked
                    && pos_us <= STITCH_NEAR_ZERO_US
                    && self.track_origin_us >= STITCH_CONTINUATION_MIN_POS_US)
            {
                layout_changed |= self.resolve_reset_at_zero();
            } else if in_late_seek_window
                && pos_us > STITCH_RESET_POS_US
                && pos_us.abs_diff(self.track_origin_us) > late_seek_jump_thresh
                && (is_seeked || pos_us.abs_diff(predicted) > late_seek_jump_thresh)
                && self.is_stitched_transition(pos_us)
            {
                if !self.stitched_stream {
                    self.stitched_since = Some(now);
                }
                self.stitched_stream = true;
                self.track_origin_us = self
                    .matched_known_origin(pos_us, Some(STITCH_END_BOUNDARY_TOL_US))
                    .or_else(|| {
                        self.prev_track_exact_end_us.filter(|&end_us| {
                            pos_us >= end_us
                                && pos_us <= end_us.saturating_add(STITCH_END_BOUNDARY_TOL_US)
                        })
                    })
                    .unwrap_or(pos_us);
                self.track_length_us = self.catalog_length_us;
                self.track_length_is_exact_stream = false;
                self.track_started_near_zero = false;
                layout_changed = true;
            } else if self.track_origin_us > 0 && pos_us < self.track_origin_us {
                if self.track_origin_us.saturating_sub(pos_us) <= STITCH_CONTINUATION_DRIFT_US
                    && self.raw_length_us.is_none_or(|r| {
                        r > self.track_origin_us.saturating_add(STITCH_REMAINING_MIN_US)
                    })
                {
                    // Small boundary slip before estimated Song 2 origin (e.g. 200s -> 198.5s).
                    self.track_origin_us = pos_us;
                } else {
                    // Large backward drop below `track_origin_us` means the player loaded a
                    // fresh/un-stitched timeline rather than seeking 1-2s inside the MSE buffer.
                    let meta_snapshot = self.meta.clone();
                    self.clear_known_origin(&meta_snapshot);
                    self.stitched_stream = false;
                    self.stitched_since = None;
                    self.track_origin_us = 0;
                    self.track_started_near_zero = pos_us <= STITCH_NEAR_ZERO_US;
                    self.track_initial_length_us = self.raw_length_us;
                    self.track_length_us = self.raw_length_us.or(self.catalog_length_us);
                    self.track_length_is_exact_stream = self.raw_length_us.is_some();
                }
                layout_changed = true;
            }

            if self.stitched_stream {
                if let Some(locked_len) = self.track_length_us {
                    if pos_us.saturating_sub(self.track_origin_us)
                        > locked_len.saturating_add(STITCH_END_BOUNDARY_TOL_US)
                    {
                        self.catalog_length_us = None;
                        if self.track_origin_us == 0 {
                            self.stitched_stream = false;
                            self.stitched_since = None;
                            self.track_initial_length_us = self.raw_length_us;
                            self.track_length_us = self.raw_length_us;
                            self.track_length_is_exact_stream = self.raw_length_us.is_some();
                        } else {
                            self.track_length_us = None;
                            self.track_length_is_exact_stream = false;
                        }
                        layout_changed = true;
                    }
                }
            }
        }

        if force_emit
            || is_seeked
            || was_awaiting
            || layout_changed
            || predicted.abs_diff(pos_us) > 50_000
        {
            self.position_seq = self.position_seq.wrapping_add(1);
            self.raw_position_us = pos_us;
            self.position_anchor = now;
            true
        } else {
            false
        }
    }

    fn ensure_app_icon(&mut self) {
        if self.app_icon_resolved {
            return;
        }
        self.app_icon =
            resolve_player_app_icon(&self.desktop_entry, &self.bus_name, &self.identity);
        self.app_icon_resolved = true;
    }
}

struct WatcherInner {
    conn: DBusConnection,
    players: HashMap<String, PlayerRecord>,
    well_known_owners: HashMap<String, String>,
    seq_counter: u64,
    art_cache: HashMap<String, Option<Pixbuf>>,
    art_inflight: HashSet<String>,
    on_change: Rc<dyn Fn(Vec<NowPlaying>)>,
    sync_timer: Option<glib::SourceId>,
}

impl WatcherInner {
    fn collect_tracks(&mut self) -> Vec<NowPlaying> {
        let mut active_owners: Vec<(u64, String)> = self
            .players
            .iter()
            .filter(|(_, p)| {
                p.status == PlaybackStatus::Playing
                    || (p.status == PlaybackStatus::Paused && p.playing_seq > 0)
            })
            .map(|(owner, p)| (p.playing_seq, owner.clone()))
            .collect();

        active_owners.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut out = Vec::with_capacity(active_owners.len());
        for (_, owner) in active_owners {
            let art_url = self
                .players
                .get(&owner)
                .map(|p| p.meta.art_url.clone())
                .unwrap_or_default();

            let cover = self.resolve_cover(&art_url);

            let Some(player) = self.players.get_mut(&owner) else {
                continue;
            };
            player.ensure_app_icon();

            let icon = if let Some(pb) = cover {
                TrackIcon::Cover(pb)
            } else if let Some(app_pb) = player.app_icon.clone() {
                TrackIcon::App(app_pb)
            } else {
                TrackIcon::Fallback
            };

            let player_label = player.display_player_name();
            let title = player.display_title();
            let track_key = player.track_key(&owner);
            let mut media = player.meta.media.clone();
            media.length_us = player.effective_length_us();
            media.is_browser = player.is_browser();

            let is_playing = player.status == PlaybackStatus::Playing;
            let can_toggle = if is_playing {
                player.can_pause
            } else {
                player.can_play
            };

            out.push(NowPlaying {
                track_key,
                player_owner: owner,
                player_name: player_label,
                title,
                media,
                subtitle_hint: SubtitleHint::default(),
                caption_options: Vec::new(),
                active_caption_index: None,
                written_lyrics: player.meta.written_lyrics.clone(),
                captions: None,
                plain_lyrics: None,
                live_captions: None,
                icon,
                playing: is_playing,
                can_go_previous: player.can_go_previous,
                can_go_next: player.can_go_next,
                can_toggle_play: can_toggle,
                can_seek: player.can_seek
                    && player.effective_length_us().is_some()
                    && seek_track_id(&player.meta.track_id).is_some(),
                base_position_us: player.effective_base_position_us(),
                position_anchor: player.position_anchor,
                rate: player.rate,
            });
        }
        out
    }

    fn resolve_cover(&mut self, art_url: &str) -> Option<Pixbuf> {
        let url = art_url.trim();
        if url.is_empty() {
            return None;
        }
        if let Some(cached) = self.art_cache.get(url) {
            return cached.clone();
        }
        if url.starts_with("http://") || url.starts_with("https://") {
            return None;
        }
        let loaded = load_local_or_data_art(url);
        if self.art_cache.len() >= ART_CACHE_LIMIT {
            self.art_cache.clear();
        }
        self.art_cache.insert(url.to_owned(), loaded.clone());
        loaded
    }
}

/// Builds the active track snapshot and drops the `RefCell` borrow BEFORE invoking `on_change`
/// so downstream callbacks can safely re-enter `MprisWatcher` without panicking.
fn emit_players(inner: &Rc<RefCell<WatcherInner>>) {
    sync_position_timer(inner);
    let (on_change, tracks) = {
        let mut st = inner.borrow_mut();
        (st.on_change.clone(), st.collect_tracks())
    };
    on_change(tracks);
}

fn sync_position_timer(inner: &Rc<RefCell<WatcherInner>>) {
    let mut st = inner.borrow_mut();
    let any_playing = st
        .players
        .values()
        .any(|p| p.status == PlaybackStatus::Playing);
    if any_playing {
        if st.sync_timer.is_none() {
            let weak_inner = Rc::downgrade(inner);
            let timer = glib::timeout_add_local(Duration::from_secs(2), move || {
                let Some(inner) = weak_inner.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                poll_active_position(&inner);
                glib::ControlFlow::Continue
            });
            st.sync_timer = Some(timer);
        }
    } else if let Some(timer) = st.sync_timer.take() {
        timer.remove();
    }
}

pub struct MprisWatcher {
    conn: DBusConnection,
    inner: Rc<RefCell<WatcherInner>>,
    subs: Vec<SignalSubscriptionId>,
}

impl MprisWatcher {
    pub fn start(conn: &DBusConnection, on_change: impl Fn(Vec<NowPlaying>) + 'static) -> Self {
        let inner = Rc::new(RefCell::new(WatcherInner {
            conn: conn.clone(),
            players: HashMap::new(),
            well_known_owners: HashMap::new(),
            seq_counter: 0,
            art_cache: HashMap::new(),
            art_inflight: HashSet::new(),
            on_change: Rc::new(on_change),
            sync_timer: None,
        }));

        let mut subs = Vec::with_capacity(3);

        // 1. PropertiesChanged on /org/mpris/MediaPlayer2 across all MPRIS players.
        let inner_props = inner.clone();
        subs.push(conn.signal_subscribe(
            None,
            Some(PROPS_IFACE),
            Some("PropertiesChanged"),
            Some(MPRIS_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, sender, _, _, _, params| {
                if !sender.is_empty() {
                    handle_properties_changed(&inner_props, sender, params);
                }
            },
        ));

        // 2. Seeked(x position_us) signal on /org/mpris/MediaPlayer2.
        let inner_seek = inner.clone();
        subs.push(conn.signal_subscribe(
            None,
            Some(PLAYER_IFACE),
            Some("Seeked"),
            Some(MPRIS_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, sender, _, _, _, params| {
                if sender.is_empty() {
                    return;
                }
                if let Some(pos_us) = extract_first_micros(params) {
                    let changed = {
                        let mut st = inner_seek.borrow_mut();
                        st.players.get_mut(sender).is_some_and(|player| {
                            player.apply_raw_position(pos_us, Instant::now(), false, true)
                        })
                    };
                    if changed {
                        emit_players(&inner_seek);
                    }
                }
            },
        ));

        // 3. NameOwnerChanged for MPRIS players appearing, changing owners, or exiting.
        let inner_names = inner.clone();
        subs.push(conn.signal_subscribe(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some("org.mpris.MediaPlayer2"),
            gio::DBusSignalFlags::MATCH_ARG0_NAMESPACE,
            move |_, _, _, _, _, params| {
                let Some((name, old_owner, new_owner)) = params.get::<(String, String, String)>()
                else {
                    return;
                };
                if !name.starts_with(MPRIS_PREFIX) {
                    return;
                }
                if !old_owner.is_empty() && old_owner != new_owner {
                    {
                        let mut st = inner_names.borrow_mut();
                        if new_owner.is_empty() {
                            st.well_known_owners.remove(&name);
                        } else {
                            st.well_known_owners.insert(name.clone(), new_owner.clone());
                        }
                        let still_referenced = st
                            .well_known_owners
                            .values()
                            .any(|owner| owner == &old_owner);
                        if !still_referenced {
                            st.players.remove(&old_owner);
                        }
                    }
                    if new_owner.is_empty() {
                        emit_players(&inner_names);
                    }
                }
                if !new_owner.is_empty() {
                    register_and_fetch_player(&inner_names, name, new_owner);
                }
            },
        ));

        // 4. Discover all currently running MPRIS players on startup.
        //    Position sync (every 2s) is started/stopped dynamically in `sync_position_timer`
        //    only while at least one player is `Playing`.
        discover_existing_players(&inner);

        Self {
            conn: conn.clone(),
            inner,
            subs,
        }
    }

    pub fn send_command(&self, owner: &str, cmd: MediaCommand) {
        if owner.is_empty() {
            return;
        }
        let method = match cmd {
            MediaCommand::Previous => "Previous",
            MediaCommand::PlayPause => "PlayPause",
            MediaCommand::Next => "Next",
        };
        let inner = self.inner.clone();
        let owner_owned = owner.to_owned();
        self.conn.call(
            Some(owner),
            MPRIS_PATH,
            PLAYER_IFACE,
            method,
            None,
            None,
            gio::DBusCallFlags::NONE,
            2_000,
            gio::Cancellable::NONE,
            move |res| {
                if res.is_ok() && matches!(cmd, MediaCommand::Previous | MediaCommand::Next) {
                    fetch_player_position(&inner, owner_owned, false);
                }
            },
        );
    }

    pub fn set_position(&self, owner: &str, track_key: &str, position_us: u64) -> bool {
        let Some(params) = ({
            let mut st = self.inner.borrow_mut();
            st.players.get_mut(owner).and_then(|player| {
                let id = &player.meta.track_id;
                let length = player.effective_length_us()?;
                if !player.can_seek || track_key != player.track_key(owner) {
                    return None;
                }
                let raw_target = player
                    .track_origin_us
                    .saturating_add(position_us.min(length));
                let position = i64::try_from(raw_target).ok()?;
                let path = seek_track_id(id)?;
                // Disarm post-transition late-seek re-anchoring when the user seeks manually.
                player.track_changed_at = None;
                Some((path, position).to_variant())
            })
        }) else {
            return false;
        };
        let inner = self.inner.clone();
        let dest = owner.to_owned();
        self.conn.call(
            Some(owner),
            MPRIS_PATH,
            PLAYER_IFACE,
            "SetPosition",
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            2_000,
            gio::Cancellable::NONE,
            move |result| {
                if result.is_ok() {
                    fetch_player_position(&inner, dest, true);
                } else {
                    emit_players(&inner);
                }
            },
        );
        true
    }

    /// Applies a verified single-track catalog duration (e.g. from LRCLIB) to an active MPRIS
    /// player when `mpris:length` is missing or MSE-stitched. Returns `Some(new_effective_len)`
    /// when the player's effective duration changed and tracks were re-emitted.
    pub fn apply_catalog_duration(
        &self,
        owner: &str,
        track_key: &str,
        duration_us: u64,
    ) -> Option<Option<u64>> {
        let (changed, effective_len) = {
            let mut st = self.inner.borrow_mut();
            let player = st.players.get_mut(owner)?;
            if player.track_key(owner) != track_key {
                return None;
            }
            let changed = player.apply_catalog_duration(duration_us, Instant::now());
            (changed, player.effective_length_us())
        };
        if changed {
            emit_players(&self.inner);
            Some(effective_len)
        } else {
            None
        }
    }
}

fn seek_track_id(id: &str) -> Option<glib::variant::ObjectPath> {
    if id == "/org/mpris/MediaPlayer2/TrackList/NoTrack" {
        return None;
    }
    glib::variant::ObjectPath::try_from(id).ok()
}

impl Drop for MprisWatcher {
    fn drop(&mut self) {
        if let Some(timer) = self.inner.borrow_mut().sync_timer.take() {
            timer.remove();
        }
        for sub in self.subs.drain(..) {
            self.conn.signal_unsubscribe(sub);
        }
    }
}

fn discover_existing_players(inner: &Rc<RefCell<WatcherInner>>) {
    let conn = inner.borrow().conn.clone();
    let inner_clone = inner.clone();
    conn.call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "ListNames",
        None,
        None,
        gio::DBusCallFlags::NONE,
        3_000,
        gio::Cancellable::NONE,
        move |res| {
            let Ok(reply) = res else {
                return;
            };
            let Some((names,)) = reply.get::<(Vec<String>,)>() else {
                return;
            };
            for bus_name in names.into_iter().filter(|n| n.starts_with(MPRIS_PREFIX)) {
                resolve_owner_and_fetch(&inner_clone, bus_name);
            }
        },
    );
}

fn resolve_owner_and_fetch(inner: &Rc<RefCell<WatcherInner>>, bus_name: String) {
    let conn = inner.borrow().conn.clone();
    let inner_clone = inner.clone();
    conn.call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetNameOwner",
        Some(&(bus_name.as_str(),).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        2_000,
        gio::Cancellable::NONE,
        move |res| {
            if let Ok(reply) = res {
                if let Some((owner,)) = reply.get::<(String,)>() {
                    if !owner.is_empty() {
                        register_and_fetch_player(&inner_clone, bus_name, owner);
                    }
                }
            }
        },
    );
}

fn register_and_fetch_player(inner: &Rc<RefCell<WatcherInner>>, bus_name: String, owner: String) {
    let (conn, updated_bus) = {
        let mut st = inner.borrow_mut();
        st.well_known_owners.insert(bus_name.clone(), owner.clone());
        let mut updated_bus = false;
        st.players
            .entry(owner.clone())
            .and_modify(|rec| {
                if rec.bus_name.is_empty() {
                    rec.bus_name = bus_name.clone();
                    updated_bus = true;
                }
            })
            .or_insert_with(|| PlayerRecord::new(bus_name));
        (st.conn.clone(), updated_bus)
    };
    if updated_bus {
        emit_players(inner);
    }

    // Fetch org.mpris.MediaPlayer2 root properties (Identity, DesktopEntry).
    let inner_root = inner.clone();
    let owner_root = owner.clone();
    conn.call(
        Some(&owner),
        MPRIS_PATH,
        PROPS_IFACE,
        "GetAll",
        Some(&(ROOT_IFACE,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        2_500,
        gio::Cancellable::NONE,
        move |res| {
            if let Ok(reply) = res {
                if let Some(props) = unpack_vardict_reply(&reply) {
                    apply_root_props(&inner_root, &owner_root, &props);
                }
            }
        },
    );

    // Fetch org.mpris.MediaPlayer2.Player properties (PlaybackStatus, Metadata, Position, Rate).
    let inner_player = inner.clone();
    let owner_dest = owner.clone();
    conn.call(
        Some(&owner_dest),
        MPRIS_PATH,
        PROPS_IFACE,
        "GetAll",
        Some(&(PLAYER_IFACE,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        2_500,
        gio::Cancellable::NONE,
        move |res| {
            if let Ok(reply) = res {
                if let Some(props) = unpack_vardict_reply(&reply) {
                    apply_player_props(&inner_player, &owner, &props, true);
                }
            }
        },
    );
}

fn handle_properties_changed(inner: &Rc<RefCell<WatcherInner>>, sender: &str, params: &Variant) {
    if params.n_children() < 2 {
        return;
    }
    let Some(iface) = params.child_value(0).str().map(str::to_owned) else {
        return;
    };
    let changed_dict = params.child_value(1);
    let Some(props) = parse_vardict(&changed_dict) else {
        return;
    };
    match iface.as_str() {
        ROOT_IFACE => apply_root_props(inner, sender, &props),
        PLAYER_IFACE => apply_player_props(inner, sender, &props, false),
        _ => {}
    }
}

fn apply_root_props(
    inner: &Rc<RefCell<WatcherInner>>,
    owner: &str,
    props: &HashMap<String, Variant>,
) {
    let changed = {
        let mut st = inner.borrow_mut();
        let Some(player) = st.players.get_mut(owner) else {
            return;
        };
        let mut changed = false;
        if let Some(id) = props.get("Identity").and_then(variant_string) {
            if player.identity != id {
                player.identity = id;
                player.app_icon_resolved = false;
                changed = true;
            }
        }
        if let Some(de) = props.get("DesktopEntry").and_then(variant_string) {
            if player.desktop_entry != de {
                player.desktop_entry = de;
                player.app_icon_resolved = false;
                changed = true;
            }
        }
        changed
    };
    if changed {
        emit_players(inner);
    }
}

fn apply_player_props(
    inner: &Rc<RefCell<WatcherInner>>,
    owner: &str,
    props: &HashMap<String, Variant>,
    initial_snapshot: bool,
) {
    let mut need_position_fetch = false;
    let mut remote_art_to_fetch: Option<String> = None;

    {
        let mut st = inner.borrow_mut();
        if !st.players.contains_key(owner) {
            st.players
                .insert(owner.to_owned(), PlayerRecord::new(String::new()));
        }

        let now = Instant::now();
        let next_pos_us = props.get("Position").and_then(variant_micros);

        if let Some(status_str) = props.get("PlaybackStatus").and_then(variant_string) {
            let next_status = PlaybackStatus::from_str(&status_str);
            let prev_status = st.players.get(owner).map(|p| p.status).unwrap_or_default();
            if next_status == PlaybackStatus::Playing && prev_status != PlaybackStatus::Playing {
                st.seq_counter = st.seq_counter.wrapping_add(1);
                let seq = st.seq_counter;
                if let Some(p) = st.players.get_mut(owner) {
                    p.status = next_status;
                    p.playing_seq = seq;
                    p.position_anchor = now;
                }
                need_position_fetch = next_pos_us.is_none();
            } else if let Some(p) = st.players.get_mut(owner) {
                if next_status == PlaybackStatus::Stopped {
                    p.status = PlaybackStatus::Stopped;
                    p.reset_timeline(now);
                } else {
                    if prev_status == PlaybackStatus::Playing && next_status != PlaybackStatus::Playing
                    {
                        p.raw_position_us = p.current_raw_position_us(now);
                        p.position_anchor = now;
                    }
                    p.status = next_status;
                }
            }
        }

        if let Some(rate_v) = props.get("Rate") {
            if let Some(r) = variant_f64(rate_v) {
                if let Some(p) = st.players.get_mut(owner) {
                    if p.status == PlaybackStatus::Playing {
                        p.raw_position_us = p.current_raw_position_us(now);
                    }
                    p.position_anchor = now;
                    p.rate = if r.is_finite() && r > 0.0 { r } else { 1.0 };
                }
            }
        }

        if let Some(meta_v) = props.get("Metadata") {
            let next_meta = parse_metadata(meta_v);
            if let Some(p) = st.players.get_mut(owner) {
                if p.apply_metadata(next_meta.clone(), next_pos_us, initial_snapshot, now) {
                    need_position_fetch = true;
                }
            }
            let art = next_meta.art_url.trim().to_owned();
            if (art.starts_with("http://") || art.starts_with("https://"))
                && !st.art_cache.contains_key(&art)
                && !st.art_inflight.contains(&art)
            {
                st.art_inflight.insert(art.clone());
                remote_art_to_fetch = Some(art);
            }
        }

        if let Some(pos_us) = next_pos_us {
            if let Some(p) = st.players.get_mut(owner) {
                p.apply_raw_position(pos_us, now, true, false);
            }
        }

        if let Some(p) = st.players.get_mut(owner) {
            if let Some(v) = props.get("CanGoPrevious").and_then(variant_bool) {
                p.can_go_previous = v;
            }
            if let Some(v) = props.get("CanGoNext").and_then(variant_bool) {
                p.can_go_next = v;
            }
            if let Some(v) = props.get("CanPlay").and_then(variant_bool) {
                p.can_play = v;
            }
            if let Some(v) = props.get("CanPause").and_then(variant_bool) {
                p.can_pause = v;
            }
            if let Some(v) = props.get("CanSeek").and_then(variant_bool) {
                p.can_seek = v;
            }
        }
    }
    emit_players(inner);

    if need_position_fetch {
        fetch_player_position(inner, owner.to_owned(), false);
        if !initial_snapshot {
            schedule_followup_sync(inner, owner.to_owned());
        }
    }
    if let Some(url) = remote_art_to_fetch {
        fetch_remote_art_async(inner, url);
    }
}

fn schedule_followup_sync(inner: &Rc<RefCell<WatcherInner>>, owner: String) {
    let requested_gen = {
        let st = inner.borrow();
        let Some(p) = st.players.get(&owner) else {
            return;
        };
        p.track_generation
    };
    for (delay_ms, stitched_only) in [(150_u64, false), (450, false), (1000, true)] {
        let weak = Rc::downgrade(inner);
        let owner_cloned = owner.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let need_meta = {
                let st = inner.borrow();
                let Some(p) = st.players.get(&owner_cloned) else {
                    return;
                };
                if p.track_generation != requested_gen || p.status == PlaybackStatus::Stopped {
                    return;
                }
                if stitched_only && (!p.stitched_stream || p.status != PlaybackStatus::Playing) {
                    return;
                }
                p.raw_length_us.is_none() || p.effective_length_us().is_none()
            };
            if need_meta {
                fetch_player_metadata(&inner, owner_cloned.clone());
            }
            fetch_player_position(&inner, owner_cloned, false);
        });
    }
}

fn poll_active_position(inner: &Rc<RefCell<WatcherInner>>) {
    let active_list: Vec<(String, bool)> = {
        let st = inner.borrow();
        st.players
            .iter()
            .filter(|(_, p)| p.status == PlaybackStatus::Playing)
            .map(|(owner, p)| {
                let need_meta = p.raw_length_us.is_none()
                    || (!p.stitched_stream && p.effective_length_us().is_none());
                (owner.clone(), need_meta)
            })
            .collect()
    };
    for (owner, need_meta) in active_list {
        if need_meta {
            fetch_player_metadata(inner, owner.clone());
        }
        fetch_player_position(inner, owner, false);
    }
}

fn fetch_player_metadata(inner: &Rc<RefCell<WatcherInner>>, owner: String) {
    let conn = {
        let st = inner.borrow();
        if !st.players.contains_key(&owner) {
            return;
        }
        st.conn.clone()
    };
    let inner_clone = inner.clone();
    let dest = owner.clone();
    conn.call(
        Some(&dest),
        MPRIS_PATH,
        PROPS_IFACE,
        "Get",
        Some(&(PLAYER_IFACE, "Metadata").to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        1_500,
        gio::Cancellable::NONE,
        move |res| {
            let Some(reply) = res.ok().filter(|r| r.n_children() > 0) else {
                return;
            };
            let meta_v = unbox_variant(reply.child_value(0));
            let next_meta = parse_metadata(&meta_v);
            let (need_pos, should_emit) = {
                let mut st = inner_clone.borrow_mut();
                let now = Instant::now();
                let Some(p) = st.players.get_mut(&owner) else {
                    return;
                };
                let prev_eff_len = p.effective_length_us();
                let prev_gen = p.track_generation;
                let need_pos = p.apply_metadata(next_meta, None, false, now);
                let should_emit = need_pos
                    || p.effective_length_us() != prev_eff_len
                    || p.track_generation != prev_gen;
                (need_pos, should_emit)
            };
            if should_emit {
                emit_players(&inner_clone);
            }
            if need_pos {
                fetch_player_position(&inner_clone, owner, false);
            }
        },
    );
}

fn fetch_player_position(inner: &Rc<RefCell<WatcherInner>>, owner: String, force_emit: bool) {
    let (conn, requested_gen, requested_seq) = {
        let st = inner.borrow();
        let Some(player) = st.players.get(&owner) else {
            return;
        };
        (
            st.conn.clone(),
            player.track_generation,
            player.position_seq,
        )
    };
    let inner_clone = inner.clone();
    let dest = owner.clone();
    conn.call(
        Some(&dest),
        MPRIS_PATH,
        PROPS_IFACE,
        "Get",
        Some(&(PLAYER_IFACE, "Position").to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        1_500,
        gio::Cancellable::NONE,
        move |res| {
            let position = res.ok().and_then(|reply| {
                (reply.n_children() > 0)
                    .then(|| variant_micros(&reply.child_value(0)))
                    .flatten()
            });
            let should_emit = {
                let mut st = inner_clone.borrow_mut();
                let mut should_emit = force_emit;
                if let Some((p, pos_us)) = st.players.get_mut(&owner).zip(position).filter(|(p, _)| {
                    p.track_generation == requested_gen
                        && (p.position_seq == requested_seq || p.awaiting_track_position)
                }) {
                    should_emit |= p.apply_raw_position(pos_us, Instant::now(), force_emit, false);
                }
                should_emit
            };
            if should_emit {
                emit_players(&inner_clone);
            }
        },
    );
}

fn fetch_remote_art_async(inner: &Rc<RefCell<WatcherInner>>, url: String) {
    let Ok(proc) = gio::Subprocess::newv(
        &[
            std::ffi::OsStr::new("curl"),
            std::ffi::OsStr::new("-fsSL"),
            std::ffi::OsStr::new("--max-time"),
            std::ffi::OsStr::new("5"),
            std::ffi::OsStr::new("--max-filesize"),
            std::ffi::OsStr::new("8388608"),
            std::ffi::OsStr::new("--"),
            std::ffi::OsStr::new(&url),
        ],
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE,
    ) else {
        inner.borrow_mut().art_inflight.remove(&url);
        return;
    };

    let inner_clone = inner.clone();
    let proc_check = proc.clone();
    proc.communicate_async(None, gio::Cancellable::NONE, move |res| {
        let loaded = match res {
            Ok((Some(stdout), _)) if proc_check.has_exited() && proc_check.exit_status() == 0 => {
                decode_art_bytes(stdout.as_ref())
            }
            _ => None,
        };
        let should_emit = {
            let mut st = inner_clone.borrow_mut();
            st.art_inflight.remove(&url);
            if st.art_cache.len() >= ART_CACHE_LIMIT {
                st.art_cache.clear();
            }
            st.art_cache.insert(url, loaded.clone());
            loaded.is_some()
        };
        if should_emit {
            emit_players(&inner_clone);
        }
    });
}

fn unbox_variant(mut v: Variant) -> Variant {
    while v.type_().as_str() == "v" {
        if let Some(inner) = v.as_variant() {
            v = inner;
        } else {
            break;
        }
    }
    v
}

fn unpack_vardict_reply(reply: &Variant) -> Option<HashMap<String, Variant>> {
    if reply.n_children() < 1 {
        return None;
    }
    parse_vardict(&reply.child_value(0))
}

fn parse_vardict(dict: &Variant) -> Option<HashMap<String, Variant>> {
    let dict = unbox_variant(dict.clone());
    if dict.type_().as_str() != "a{sv}" {
        return None;
    }
    let n = dict.n_children();
    let mut out = HashMap::with_capacity(n);
    for i in 0..n {
        let entry = dict.child_value(i);
        if entry.n_children() == 2 {
            if let Some(key) = entry.child_value(0).str() {
                let val = unbox_variant(entry.child_value(1));
                out.insert(key.to_owned(), val);
            }
        }
    }
    Some(out)
}

fn variant_string(v: &Variant) -> Option<String> {
    let v = unbox_variant(v.clone());
    if let Some(s) = v.str() {
        return Some(s.to_owned());
    }
    if v.type_().as_str() == "as" {
        let mut parts = Vec::new();
        for i in 0..v.n_children() {
            if let Some(s) = v.child_value(i).str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join(", "));
        }
    }
    None
}

fn variant_micros(v: &Variant) -> Option<u64> {
    let v = unbox_variant(v.clone());
    let micros = match v.type_().as_str() {
        "x" => v.get::<i64>().and_then(|x| u64::try_from(x).ok())?,
        "t" => v.get::<u64>()?,
        "i" => v.get::<i32>().and_then(|x| u64::try_from(x).ok())?,
        "u" => u64::from(v.get::<u32>()?),
        "d" => {
            let f = v.get::<f64>()?;
            if !f.is_finite() || f < 0.0 || f > MAX_MPRIS_TIME_US as f64 {
                return None;
            }
            f.round() as u64
        }
        _ => return None,
    };
    (micros <= MAX_MPRIS_TIME_US).then_some(micros)
}

fn variant_f64(v: &Variant) -> Option<f64> {
    let v = unbox_variant(v.clone());
    match v.type_().as_str() {
        "d" => v.get::<f64>(),
        "x" => v.get::<i64>().map(|x| x as f64),
        "i" => v.get::<i32>().map(f64::from),
        _ => None,
    }
}

fn variant_bool(v: &Variant) -> Option<bool> {
    unbox_variant(v.clone()).get::<bool>()
}

fn extract_first_micros(params: &Variant) -> Option<u64> {
    if params.n_children() < 1 {
        return variant_micros(params);
    }
    variant_micros(&params.child_value(0))
}

fn parse_metadata(v: &Variant) -> ParsedMetadata {
    let Some(map) = parse_vardict(v) else {
        return ParsedMetadata::default();
    };
    let track_id = map
        .get("mpris:trackid")
        .and_then(variant_string)
        .unwrap_or_default();
    let field = |key| map.get(key).and_then(variant_string)
        .map(|s| s.trim().to_owned()).unwrap_or_default();
    let length_us = valid_length_us(map.get("mpris:length").and_then(variant_micros));
    let art_url = map
        .get("mpris:artUrl")
        .and_then(variant_string)
        .unwrap_or_default();
    ParsedMetadata {
        track_id,
        media: MediaInfo {
            title: field("xesam:title"),
            artist: field("xesam:artist"),
            album: field("xesam:album"),
            url: field("xesam:url"),
            length_us,
            is_browser: false,
        },
        written_lyrics: map.get("xesam:asText").and_then(Variant::str)
            .filter(|s| s.len() <= 256 * 1024).unwrap_or_default().into(),
        art_url,
    }
}

fn short_bus_player_name(bus_name: &str) -> &str {
    let stripped = bus_name.strip_prefix(MPRIS_PREFIX).unwrap_or(bus_name);
    stripped.split('.').next().unwrap_or(stripped)
}

fn strip_desktop_suffix_ci(s: &str) -> &str {
    const SUFFIX: &[u8] = b".desktop";
    let bytes = s.as_bytes();
    if bytes.len() >= SUFFIX.len() && bytes[bytes.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX)
    {
        &s[..bytes.len() - SUFFIX.len()]
    } else {
        s
    }
}

fn is_browser_token(raw: &str) -> bool {
    let token = strip_desktop_suffix_ci(raw.trim());
    if token.is_empty() {
        return false;
    }
    const BROWSERS: &[&str] = &[
        "brave",
        "chromium",
        "chrome",
        "google-chrome",
        "vivaldi",
        "microsoft-edge",
        "msedge",
        "opera",
        "thorium",
        "helium",
        "ungoogled-chromium",
        "firefox",
        "librewolf",
        "zen",
        "floorp",
        "waterfox",
        "epiphany",
        "falkon",
        "qutebrowser",
        "ladybird",
        "plasma-browser-integration",
    ];
    let tb = token.as_bytes();
    BROWSERS.iter().any(|b| {
        let bb = b.as_bytes();
        tb.eq_ignore_ascii_case(bb)
            || (tb.len() > bb.len()
                && tb[bb.len()] == b'-'
                && tb[..bb.len()].eq_ignore_ascii_case(bb))
            || (tb.len() > bb.len()
                && tb[tb.len() - bb.len() - 1] == b'.'
                && tb[tb.len() - bb.len()..].eq_ignore_ascii_case(bb))
    })
}

fn is_browser_player(
    desktop_entry: &str,
    bus_name: &str,
    identity: &str,
    track_id: &str,
    art_url: &str,
) -> bool {
    is_browser_token(desktop_entry)
        || is_browser_token(short_bus_player_name(bus_name))
        || is_browser_token(identity)
        || identity
            .split_whitespace()
            .next()
            .is_some_and(is_browser_token)
        || track_id.starts_with("/org/chromium/")
        || track_id.starts_with("/com/brave/")
        || track_id.starts_with("/com/google/Chrome/")
        || track_id.starts_with("/org/mozilla/")
        || art_url.contains(".org.chromium.Chromium")
}

pub(crate) fn resolve_player_app_icon(
    desktop_entry: &str,
    bus_name: &str,
    identity: &str,
) -> Option<Pixbuf> {
    let theme = gtk::IconTheme::default()?;

    let mut candidates = Vec::with_capacity(4);
    if !desktop_entry.trim().is_empty() {
        candidates.push(desktop_entry.trim().to_owned());
    }
    let short_bus = short_bus_player_name(bus_name);
    if !short_bus.is_empty() {
        candidates.push(short_bus.to_ascii_lowercase());
    }
    if !identity.trim().is_empty() {
        candidates.push(identity.trim().to_ascii_lowercase());
    }

    for entry in &candidates {
        let desktop_file = if entry.ends_with(".desktop") {
            entry.clone()
        } else {
            format!("{entry}.desktop")
        };
        if let Some(app_info) = gio::DesktopAppInfo::new(&desktop_file) {
            if let Some(icon) = app_info.icon() {
                if let Some(info) =
                    theme.lookup_by_gicon(&icon, ART_TARGET_PX, gtk::IconLookupFlags::FORCE_SIZE)
                {
                    if let Ok(pb) = info.load_icon() {
                        return Some(pb);
                    }
                }
            }
        }
        if let Ok(Some(pb)) =
            theme.load_icon(entry, ART_TARGET_PX, gtk::IconLookupFlags::FORCE_SIZE)
        {
            return Some(pb);
        }
    }
    None
}

fn load_local_or_data_art(url: &str) -> Option<Pixbuf> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (_, b64) = rest.split_once(";base64,")?;
        if b64.len() > 12 * 1024 * 1024 {
            return None;
        }
        let decoded = glib::base64_decode(b64);
        return decode_art_bytes(&decoded);
    }

    let path = if url.starts_with("file://") {
        let (path, host) = glib::filename_from_uri(url).ok()?;
        if host
            .as_deref()
            .is_some_and(|h| !h.is_empty() && h != "localhost")
        {
            return None;
        }
        path
    } else if url.starts_with('/') {
        PathBuf::from(url)
    } else {
        return None;
    };

    if !path.is_absolute() {
        return None;
    }
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return None;
    }
    let pb = Pixbuf::from_file(&path).ok()?;
    Some(scale_and_crop_cover(pb))
}

fn decode_art_bytes(bytes: &[u8]) -> Option<Pixbuf> {
    if bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    let gbytes = glib::Bytes::from(bytes);
    let stream = gio::MemoryInputStream::from_bytes(&gbytes);
    let pb = Pixbuf::from_stream(&stream, gio::Cancellable::NONE).ok()?;
    Some(scale_and_crop_cover(pb))
}

/// Center-crops rectangular thumbnails (e.g. 16:9 YouTube frames) to a clean 1:1 square
/// and scales down to `ART_TARGET_PX × ART_TARGET_PX` for crisp rendering.
pub fn scale_and_crop_cover(pb: Pixbuf) -> Pixbuf {
    let w = pb.width().max(1);
    let h = pb.height().max(1);
    let side = w.min(h);
    let cropped = if w != h {
        let x = (w - side) / 2;
        let y = (h - side) / 2;
        pb.new_subpixbuf(x, y, side, side)
    } else {
        pb
    };
    if side <= ART_TARGET_PX {
        cropped
    } else {
        cropped
            .scale_simple(ART_TARGET_PX, ART_TARGET_PX, InterpType::Bilinear)
            .unwrap_or(cropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_song_timer_accurately_for_short_long_and_live_tracks() {
        assert_eq!(format_song_timer(50_000_000, Some(90_000_000)), "0:50/1:30");
        assert_eq!(format_song_timer(0, Some(215_000_000)), "0:00/3:35");
        assert_eq!(
            format_song_timer(3_725_000_000, Some(5_400_000_000)),
            "1:02:05/1:30:00"
        );
        // Live stream without total length:
        assert_eq!(format_song_timer(65_000_000, None), "1:05");
        assert_eq!(format_song_timer(65_000_000, Some(0)), "1:05");
    }

    #[test]
    fn parses_mpris_metadata_with_signed_and_unsigned_lengths() {
        let mut dict = HashMap::<String, Variant>::new();
        dict.insert("xesam:title".into(), "Midnight City".to_variant());
        dict.insert("xesam:artist".into(), vec!["M83"].to_variant());
        dict.insert("mpris:length".into(), 243_000_000u64.to_variant());
        dict.insert(
            "mpris:artUrl".into(),
            "https://example.com/cover.jpg".to_variant(),
        );
        let meta = parse_metadata(&dict.to_variant());
        assert_eq!(meta.media.title, "Midnight City");
        assert_eq!(meta.media.artist, "M83");
        assert_eq!(meta.media.length_us, Some(243_000_000));
        assert_eq!(meta.art_url, "https://example.com/cover.jpg");

        let mut dict_i64 = HashMap::<String, Variant>::new();
        dict_i64.insert("mpris:length".into(), (-5i64).to_variant());
        assert_eq!(parse_metadata(&dict_i64.to_variant()).media.length_us, None);
    }

    #[test]
    fn rejects_sentinel_and_implausible_mpris_lengths_and_positions() {
        let bad_lengths: [Variant; 11] = [
            // Chromium `base::TimeDelta::Max()` -> 2562047788:00:54
            i64::MAX.to_variant(),
            (i64::MAX as u64).to_variant(),
            u64::MAX.to_variant(),
            // FFmpeg `AV_NOPTS_VALUE` cast to u64
            (i64::MIN as u64).to_variant(),
            // GStreamer `GST_CLOCK_TIME_NONE` converted ns -> us
            (u64::MAX / 1_000).to_variant(),
            // 32-bit ms sentinel converted to us (~596 hours)
            (i32::MAX as i64 * 1_000).to_variant(),
            // Negative / zero / non-finite / overflowing floats
            i64::MIN.to_variant(),
            0i64.to_variant(),
            f64::INFINITY.to_variant(),
            f64::NAN.to_variant(),
            1e30_f64.to_variant(),
        ];
        for raw in bad_lengths {
            let mut dict = HashMap::<String, Variant>::new();
            dict.insert("mpris:length".into(), raw);
            assert_eq!(parse_metadata(&dict.to_variant()).media.length_us, None);
        }

        // Valid lengths up to the cap still parse normally.
        for valid in [236_000_000i64, 5_400_000_000i64, MAX_MPRIS_TIME_US as i64] {
            let mut dict = HashMap::<String, Variant>::new();
            dict.insert("mpris:length".into(), valid.to_variant());
            assert_eq!(
                parse_metadata(&dict.to_variant()).media.length_us,
                Some(valid as u64)
            );
        }

        // Position parsing allows 0 and normal positions, but ignores negative or sentinel values.
        assert_eq!(variant_micros(&0i64.to_variant()), Some(0));
        assert_eq!(variant_micros(&3_000_000i64.to_variant()), Some(3_000_000));
        assert_eq!(variant_micros(&(-1i64).to_variant()), None);
        assert_eq!(variant_micros(&i64::MIN.to_variant()), None);
        assert_eq!(variant_micros(&i64::MAX.to_variant()), None);
        assert_eq!(variant_micros(&u64::MAX.to_variant()), None);
        assert_eq!(variant_micros(&1e30_f64.to_variant()), None);

        // Defense-in-depth in timer formatting and progress reporting.
        assert_eq!(format_song_timer(3_000_000, Some(i64::MAX as u64)), "0:03");
        assert_eq!(format_song_timer(3_000_000, Some(u64::MAX)), "0:03");
        assert_eq!(
            format_song_timer(240_000_000, Some(236_000_000)),
            "3:56/3:56"
        );
        assert_eq!(format_song_timer(i64::MAX as u64, None), "0:00");
        assert_eq!(
            format_song_timer(i64::MAX as u64, Some(236_000_000)),
            "0:00/3:56"
        );

        let now = Instant::now();
        let np = NowPlaying {
            track_key: "chromium::1".into(),
            player_owner: ":1.20".into(),
            player_name: "Chromium".into(),
            title: "CAN'T STOP THE FEELING!".into(),
            media: MediaInfo {
                title: "CAN'T STOP THE FEELING!".into(),
                length_us: Some(i64::MAX as u64),
                ..Default::default()
            },
            subtitle_hint: SubtitleHint::default(),
            caption_options: Vec::new(),
            active_caption_index: None,
            written_lyrics: "".into(),
            captions: None,
            plain_lyrics: None,
            live_captions: None,
            icon: TrackIcon::Fallback,
            playing: false,
            can_go_previous: true,
            can_go_next: true,
            can_toggle_play: true,
            can_seek: false,
            base_position_us: 3_000_000,
            position_anchor: now,
            rate: 1.0,
        };
        assert_eq!(np.progress(now), None);
        assert_eq!(np.timer_label(now), "0:03");
    }

    #[test]
    fn media_desk_expands_on_hover_and_stays_compact_on_unhover_until_stopped() {
        let mut desk = MediaDesk::default();
        assert!(desk.active().is_none());
        assert_eq!(desk.stage(), Stage::Compact);

        let sample = NowPlaying {
            track_key: "spotify::1".into(),
            player_owner: ":1.10".into(),
            player_name: "Spotify".into(),
            title: "Starlight".into(),
            media: MediaInfo { artist: "Muse".into(), length_us: Some(240_000_000), ..Default::default() },
            subtitle_hint: SubtitleHint::default(),
            caption_options: Vec::new(),
            active_caption_index: None,
            written_lyrics: "".into(),
            captions: None,
            plain_lyrics: None,
            live_captions: None,
            icon: TrackIcon::Fallback,
            playing: true,
            can_go_previous: true,
            can_go_next: true,
            can_toggle_play: true,
            can_seek: true,
            base_position_us: 50_000_000,
            position_anchor: Instant::now(),
            rate: 1.0,
        };
        desk.set_now_playing(Some(sample.clone()));
        assert_eq!(desk.stage(), Stage::Compact);

        assert!(desk.hover(true));
        assert_eq!(desk.stage(), Stage::Expanded);

        // Minimizing from Expanded tucks to Minimized and ignores residual hover until cursor leaves.
        assert!(desk.minimize());
        assert_eq!(desk.stage(), Stage::Minimized);
        assert!(!desk.hover(true));
        assert_eq!(desk.stage(), Stage::Minimized);
        assert!(!desk.hover(false));
        assert_eq!(desk.stage(), Stage::Minimized);

        // Hovering the minimized pill expands to Full View, then unhovering stays as normal Compact pill.
        assert!(desk.hover(true));
        assert_eq!(desk.stage(), Stage::Expanded);
        assert!(desk.hover(false));
        assert_eq!(desk.stage(), Stage::Compact);

        // Another island opening the shared lip brings it back as the pill.
        assert!(!desk.unroll());
        assert!(desk.minimize());
        assert!(desk.unroll());
        assert_eq!(desk.stage(), Stage::Compact);
        assert!(desk.active().is_some());

        // Pausing while hovered in Expanded keeps card visible until unhovered.
        assert!(desk.hover(true));
        let mut paused = sample;
        paused.playing = false;
        desk.set_now_playing(Some(paused));
        assert_eq!(desk.stage(), Stage::Expanded);
        assert!(desk.active().is_some_and(|np| !np.playing));
        assert!(desk.hover(false));
        assert!(desk.active().is_none());
        assert_eq!(desk.stage(), Stage::Compact);
    }

    #[test]
    fn media_desk_tracks_multiple_soundtracks_newest_first_and_preserves_user_switch() {
        let make = |owner: &str, player: &str, title: &str, playing: bool| NowPlaying {
            track_key: format!("{owner}::{title}"),
            player_owner: owner.into(),
            player_name: player.into(),
            title: title.into(),
            media: MediaInfo {
                title: title.into(),
                length_us: Some(180_000_000),
                ..Default::default()
            },
            subtitle_hint: SubtitleHint::default(),
            caption_options: Vec::new(),
            active_caption_index: None,
            written_lyrics: "".into(),
            captions: None,
            plain_lyrics: None,
            live_captions: None,
            icon: TrackIcon::Fallback,
            playing,
            can_go_previous: true,
            can_go_next: true,
            can_toggle_play: true,
            can_seek: true,
            base_position_us: 10_000_000,
            position_anchor: Instant::now(),
            rate: 1.0,
        };

        let mut desk = MediaDesk::default();
        let spotify = make(":1.10", "Spotify", "Song A", true);
        let youtube = make(":1.20", "Brave", "Video B", true);
        let mpv = make("mpv:4242", "mpv", "Clip C", true);

        // 1. First soundtrack plays -> 1/1.
        desk.set_tracks(vec![spotify.clone()]);
        assert_eq!(desk.stack_position(), Some((0, 1)));
        assert_eq!(desk.active().unwrap().title, "Song A");

        // 2. Second soundtrack starts playing -> newest (Video B) becomes 1/2 and is shown by default.
        desk.set_tracks(vec![spotify.clone(), youtube.clone()]);
        assert_eq!(desk.stack_position(), Some((0, 2)));
        assert_eq!(desk.active().unwrap().title, "Video B");

        // 3. User switches to 2/2 (Song A) via switcher (`select_next_track`).
        assert!(!desk.select_prev_track());
        assert!(desk.select_next_track());
        assert_eq!(desk.stack_position(), Some((1, 2)));
        assert_eq!(desk.active().unwrap().title, "Song A");
        assert!(!desk.select_next_track());

        // 4. Background updates on Video B (e.g. position/title tick) do NOT hijack Song A (2/2).
        let mut youtube_updated = youtube.clone();
        youtube_updated.base_position_us = 25_000_000;
        desk.set_tracks(vec![spotify.clone(), youtube_updated.clone()]);
        assert_eq!(desk.stack_position(), Some((1, 2)));
        assert_eq!(desk.active().unwrap().title, "Song A");

        // 5. A brand-new 3rd soundtrack (Clip C) starts playing -> becomes 1/3 and auto-switches to it.
        desk.set_tracks(vec![spotify.clone(), youtube_updated.clone(), mpv.clone()]);
        assert_eq!(desk.stack_position(), Some((0, 3)));
        assert_eq!(desk.active().unwrap().title, "Clip C");

        // 6. Step through 1/3 -> 2/3 (Video B) -> 3/3 (Song A) -> 2/3 (Video B).
        assert!(desk.select_next_track());
        assert_eq!(desk.stack_position(), Some((1, 3)));
        assert_eq!(desk.active().unwrap().title, "Video B");
        assert!(desk.select_next_track());
        assert_eq!(desk.stack_position(), Some((2, 3)));
        assert_eq!(desk.active().unwrap().title, "Song A");
        assert!(desk.select_prev_track());
        assert_eq!(desk.stack_position(), Some((1, 3)));
        assert_eq!(desk.active().unwrap().title, "Video B");

        // 7. Pausing Video B while hovering Expanded keeps it visible at 2/3 until unhover;
        //    unhovering drops the paused track and falls back cleanly to a remaining playing track.
        assert!(desk.hover(true));
        assert_eq!(desk.stage(), Stage::Expanded);
        let mut youtube_paused = youtube_updated.clone();
        youtube_paused.playing = false;
        desk.set_tracks(vec![spotify.clone(), youtube_paused, mpv.clone()]);
        assert_eq!(desk.stack_position(), Some((1, 3)));
        assert_eq!(desk.active().unwrap().title, "Video B");
        assert!(!desk.active().unwrap().playing);

        assert!(desk.hover(false));
        assert_eq!(desk.stage(), Stage::Compact);
        assert_eq!(desk.stack_position(), Some((1, 2)));
        assert_eq!(desk.active().unwrap().title, "Song A");
        assert!(desk.active().unwrap().playing);

        // 8. Status snapshot reports 1-based track_index and track_count when multiple tracks play.
        let snap = desk.snapshot(Instant::now());
        assert_eq!(snap.track_index, Some(2));
        assert_eq!(snap.track_count, Some(2));

        // 9. Stopping Clip C collapses cleanly back to single track (Song A, 1/1) with no count badge.
        desk.set_tracks(vec![spotify]);
        assert_eq!(desk.stack_position(), Some((0, 1)));
        assert_eq!(desk.active().unwrap().title, "Song A");
        let single_snap = desk.snapshot(Instant::now());
        assert_eq!(single_snap.track_index, None);
        assert_eq!(single_snap.track_count, None);
    }

    fn make_meta(
        track_id: &str,
        title: &str,
        artist: &str,
        album: &str,
        url: &str,
        length_us: Option<u64>,
    ) -> ParsedMetadata {
        ParsedMetadata {
            track_id: track_id.to_owned(),
            media: MediaInfo {
                title: title.to_owned(),
                artist: artist.to_owned(),
                album: album.to_owned(),
                url: url.to_owned(),
                length_us,
                is_browser: false,
            },
            written_lyrics: Arc::from(""),
            art_url: String::new(),
        }
    }

    fn make_playing_player(owner: &str, bus: &str) -> PlayerRecord {
        let mut p = PlayerRecord::new(bus.to_owned());
        p.status = PlaybackStatus::Playing;
        let _ = owner;
        p
    }

    #[test]
    fn mse_mid_track_length_jump_keeps_song1_length_and_unstitches_song2() {
        let owner = ":1.42";
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackD1DED0DCD41F2F706A57E8DA310C1479";
        let song1_len = 236_462_085; // ~3:56
        let t0 = Instant::now();

        let mut p = make_playing_player(owner, "org.mpris.MediaPlayer2.brave.instance1");
        let meta1 = make_meta(
            tid,
            "Don't Blame Me",
            "Taylor Swift",
            "reputation",
            "",
            Some(song1_len),
        );
        assert!(!p.apply_metadata(meta1.clone(), Some(0), true, t0));
        assert!(p.apply_raw_position(0, t0, true, false));
        assert_eq!(p.effective_length_us(), Some(song1_len));
        assert_eq!(p.effective_base_position_us(), 0);
        let key1 = p.track_key(owner);

        // Brave appends Song 2 and Song 3 into the same MSE SourceBuffer mid-playback.
        let t1 = t0 + Duration::from_secs(60);
        // Zero drift against predicted clock needs no re-emit, while raw clock advances smoothly.
        assert!(!p.apply_raw_position(60_000_000, t1, false, false));
        assert_eq!(p.current_raw_position_us(t1), 60_000_000);
        assert!(!p.apply_metadata(
            make_meta(
                tid,
                "Don't Blame Me",
                "Taylor Swift",
                "reputation",
                "",
                Some(434_000_000)
            ),
            None,
            false,
            t1,
        ));
        assert!(p.stitched_stream);
        assert_eq!(p.effective_length_us(), Some(song1_len));

        let t2 = t0 + Duration::from_secs(120);
        assert!(!p.apply_metadata(
            make_meta(
                tid,
                "Don't Blame Me",
                "Taylor Swift",
                "reputation",
                "",
                Some(821_000_000)
            ),
            None,
            false,
            t2,
        ));
        assert_eq!(p.effective_length_us(), Some(song1_len));

        // Gapless transition into Song 2 ("Danza Kuduro") on the same mpris:trackid.
        let t3 = t0 + Duration::from_secs(236);
        assert!(!p.apply_raw_position(236_000_000, t3, false, false));
        let meta2 = make_meta(
            tid,
            "Danza Kuduro (feat. Don Omar)",
            "Lucenzo",
            "Danza Kuduro",
            "",
            Some(821_000_000),
        );
        assert!(p.apply_metadata(meta2, None, false, t3));
        assert!(p.apply_raw_position(236_000_000, t3, false, false));

        let key2 = p.track_key(owner);
        assert_ne!(key1, key2);
        assert_eq!(p.effective_length_us(), None);
        assert_eq!(p.effective_base_position_us(), 0);

        // 28 seconds into Song 2 (raw 4:24 / 13:41 -> displayed 0:28 without fake 13:41).
        let t4 = t3 + Duration::from_secs(28);
        p.apply_raw_position(264_000_000, t4, false, false);
        assert_eq!(p.effective_length_us(), None);
        assert_eq!(
            p.current_raw_position_us(t4) - p.track_origin_us,
            28_000_000
        );
    }

    #[test]
    fn mse_mid_song1_start_with_already_stitched_length_unstitches_at_song2() {
        let owner = ":1.42";
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackABC";
        let combined_len = 821_000_000; // 13:41
        let t0 = Instant::now();

        let mut p = make_playing_player(owner, "org.mpris.MediaPlayer2.brave.instance1");
        assert!(!p.apply_metadata(
            make_meta(
                tid,
                "Song One",
                "Artist A",
                "Album A",
                "",
                Some(combined_len)
            ),
            Some(60_000_000),
            true,
            t0,
        ));
        p.apply_raw_position(60_000_000, t0, true, false);
        assert!(!p.stitched_stream);
        assert_eq!(p.effective_length_us(), Some(combined_len));

        // Advances to 3:16, then transitions seamlessly to Song 2 without resetting Position.
        let t1 = t0 + Duration::from_secs(136);
        p.apply_raw_position(196_000_000, t1, false, false);
        assert!(p.apply_metadata(
            make_meta(
                tid,
                "Danza Kuduro (feat. Don Omar)",
                "Lucenzo",
                "Album B",
                "",
                Some(combined_len)
            ),
            None,
            false,
            t1,
        ));
        assert!(p.apply_raw_position(196_000_000, t1, false, false));
        assert!(p.stitched_stream);
        assert_eq!(p.effective_length_us(), None);
        assert_eq!(p.effective_base_position_us(), 0);

        // Raw 3:44 -> 0:28 into Song 2 (including slight drift sync).
        let t2 = t1 + Duration::from_secs(28);
        assert!(p.apply_raw_position(224_100_000, t2, false, false));
        assert_eq!(p.effective_base_position_us(), 28_100_000);
        assert_eq!(p.effective_length_us(), None);
    }

    #[test]
    fn mse_mid_session_join_drops_untrusted_length_on_next_append() {
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackABC";
        let t0 = Instant::now();

        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p.apply_metadata(
            make_meta(
                tid,
                "Danza Kuduro",
                "Lucenzo",
                "Album",
                "",
                Some(821_000_000),
            ),
            Some(224_000_000),
            true,
            t0,
        );
        p.apply_raw_position(224_000_000, t0, true, false);
        assert!(!p.track_started_near_zero);

        // Another song appends to the MSE buffer (13:41 -> 17:00).
        let t1 = t0 + Duration::from_secs(20);
        p.apply_raw_position(244_000_000, t1, false, false);
        p.apply_metadata(
            make_meta(
                tid,
                "Danza Kuduro",
                "Lucenzo",
                "Album",
                "",
                Some(1_020_000_000),
            ),
            None,
            false,
            t1,
        );
        assert!(p.stitched_stream);
        assert_eq!(p.effective_length_us(), None);
    }

    #[test]
    fn mse_exits_stitched_mode_on_shorter_reset_track_id_change_or_stop() {
        let tid1 = "/com/brave/MediaPlayer2/TrackList/Track1";
        let tid2 = "/com/brave/MediaPlayer2/TrackList/Track2";
        let t0 = Instant::now();

        // Case 1: Same track_id, fresh shorter buffer (13:41 -> 4:05) starting at 0:00.
        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p.stitched_stream = true;
        p.raw_length_us = Some(821_000_000);
        p.track_origin_us = 196_000_000;
        p.raw_position_us = 224_000_000;
        p.position_anchor = t0;
        p.meta = make_meta(tid1, "Danza Kuduro", "Lucenzo", "", "", Some(821_000_000));

        let t1 = t0 + Duration::from_secs(1);
        assert!(p.apply_metadata(
            make_meta(tid1, "Fresh Track", "Artist", "", "", Some(245_000_000)),
            None,
            false,
            t1,
        ));
        p.apply_raw_position(0, t1, false, false);
        assert!(!p.stitched_stream);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.effective_length_us(), Some(245_000_000));
        assert_eq!(p.effective_base_position_us(), 0);

        // Case 2: New track_id clears stitched state.
        p.stitched_stream = true;
        p.track_origin_us = 300_000_000;
        p.track_length_us = None;
        let t2 = t1 + Duration::from_secs(1);
        assert!(p.apply_metadata(
            make_meta(tid2, "New Tab Video", "Creator", "", "", Some(600_000_000)),
            None,
            false,
            t2,
        ));
        p.apply_raw_position(500_000, t2, false, false);
        assert!(!p.stitched_stream);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.effective_length_us(), Some(600_000_000));

        // Case 3: Stopped resets timeline.
        p.stitched_stream = true;
        p.track_origin_us = 100_000_000;
        p.raw_position_us = 150_000_000;
        p.status = PlaybackStatus::Stopped;
        p.reset_timeline(t2);
        assert!(!p.stitched_stream);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.raw_position_us, 0);
        assert_eq!(p.effective_length_us(), Some(600_000_000));
    }

    #[test]
    fn mse_post_transition_late_seek_reanchors_manual_next() {
        let tid = "/com/brave/MediaPlayer2/TrackList/Track1";
        let t0 = Instant::now();

        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p.stitched_stream = true;
        p.raw_length_us = Some(821_000_000);
        p.track_origin_us = 196_000_000;
        p.raw_position_us = 224_000_000;
        p.position_anchor = t0;
        p.meta = make_meta(tid, "Song 2", "Artist", "", "", Some(821_000_000));

        // User hits Next; metadata updates first while Get(Position) still returns stale 3:44.
        let t1 = t0 + Duration::from_millis(10);
        p.apply_metadata(
            make_meta(tid, "Song 3", "Artist", "", "", Some(821_000_000)),
            None,
            false,
            t1,
        );
        p.apply_raw_position(224_000_000, t1 + Duration::from_millis(5), false, false);

        // 80ms later, Brave emits Seeked to 6:34 (394s) where Song 3 actually begins.
        let t2 = t1 + Duration::from_millis(80);
        assert!(p.apply_raw_position(394_000_000, t2, false, true));
        assert_eq!(p.track_origin_us, 394_000_000);
        assert_eq!(p.effective_base_position_us(), 0);
        assert_eq!(p.effective_length_us(), None);
    }

    #[test]
    fn avoids_false_positives_on_resumed_videos_metadata_enrichment_and_overshoot() {
        let owner = ":1.42";
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackYT";
        let t0 = Instant::now();

        // 1. Resumed YouTube video -> next resumed YouTube video on the same Chromium track_id.
        let mut p = make_playing_player(owner, "org.mpris.MediaPlayer2.brave.instance1");
        p.apply_metadata(
            make_meta(tid, "Video A", "Channel A", "", "https://youtube.com/watch?v=1", Some(821_000_000)),
            Some(300_000_000),
            true,
            t0,
        );
        p.apply_raw_position(300_000_000, t0, true, false);
        let t1 = t0 + Duration::from_secs(5);
        p.apply_metadata(
            make_meta(tid, "Video B", "Channel B", "", "https://youtube.com/watch?v=2", Some(1_500_000_000)),
            None,
            false,
            t1,
        );
        p.apply_raw_position(720_000_000, t1 + Duration::from_millis(5), false, false);
        assert!(!p.stitched_stream);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.effective_length_us(), Some(1_500_000_000));
        assert_eq!(p.effective_base_position_us(), 720_000_000);

        // 2. Metadata enrichment (empty -> populated artist/album/length) must not bump track_key.
        let mut p2 = make_playing_player(owner, "org.mpris.MediaPlayer2.vlc");
        p2.apply_metadata(
            make_meta("/track/1", "Midnight City", "", "", "", None),
            Some(0),
            true,
            t0,
        );
        let key_before = p2.track_key(owner);
        p2.apply_metadata(
            make_meta(
                "/track/1",
                "Midnight City",
                "M83",
                "Hurry Up, We're Dreaming",
                "",
                Some(243_000_000),
            ),
            None,
            false,
            t0 + Duration::from_millis(50),
        );
        assert_eq!(p2.track_key(owner), key_before);
        assert_eq!(p2.effective_length_us(), Some(243_000_000));

        // 3. Self-healing: non-stitched stream playing >5s past a locked length recovers raw_length_us.
        let mut p3 = make_playing_player(owner, "org.mpris.MediaPlayer2.brave.instance2");
        p3.apply_metadata(
            make_meta(tid, "DVR Stream", "Channel", "", "", Some(60_000_000)),
            Some(0),
            true,
            t0,
        );
        p3.apply_raw_position(0, t0, true, false);
        // Length grows from 1:00 to 5:00 while playing.
        p3.apply_metadata(
            make_meta(tid, "DVR Stream", "Channel", "", "", Some(300_000_000)),
            None,
            false,
            t0 + Duration::from_secs(30),
        );
        assert!(p3.stitched_stream);
        assert_eq!(p3.effective_length_us(), Some(60_000_000));
        // Still playing at 1:06 (>5s past locked 1:00 on the same track) -> heals back to 5:00!
        assert!(p3.apply_raw_position(66_000_000, t0 + Duration::from_secs(66), false, false));
        assert!(!p3.stitched_stream);
        assert_eq!(p3.effective_length_us(), Some(300_000_000));
    }

    #[test]
    fn mse_backward_seek_before_track_origin_clamps_without_underflow() {
        let tid = "/com/brave/MediaPlayer2/TrackList/Track1";
        let t0 = Instant::now();

        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p.stitched_stream = true;
        p.raw_length_us = Some(821_000_000);
        p.track_origin_us = 200_000_000;
        p.raw_position_us = 210_000_000;
        p.position_anchor = t0;
        p.meta = make_meta(tid, "Song 2", "Artist", "", "", Some(821_000_000));

        assert!(p.apply_raw_position(198_500_000, t0 + Duration::from_millis(50), false, true));
        assert_eq!(p.track_origin_us, 198_500_000);
        assert_eq!(p.effective_base_position_us(), 0);
    }

    #[test]
    fn mse_incremental_cmaf_segment_appends_do_not_ratchet_song1_into_two_songs() {
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackHEX";
        let song1_len = 250_000_000; // 4:10 ("Keď Sme Sami")
        let t0 = Instant::now();

        // Player starts from empty state via PropertiesChanged (no inline Position).
        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        assert!(p.apply_metadata(
            make_meta(
                tid,
                "Keď Sme Sami",
                "HEX",
                "Všetko Najlepšie 2013 - 1992",
                "",
                Some(song1_len),
            ),
            None,
            false,
            t0,
        ));
        assert!(p.track_started_near_zero);
        assert_eq!(p.effective_length_us(), Some(song1_len));

        // Async Get("Position") arrives near 0:00.
        assert!(p.apply_raw_position(200_000, t0 + Duration::from_millis(15), false, false));
        assert!(p.track_started_near_zero);

        // MusicKit JS appends Song 2 ("Tak Sa Mi Zdá", 3:55 = 235s) in 6-second CMAF segments:
        // 250s -> 256s -> 262s -> 268s -> ... -> 485s (8:05).
        let mut elapsed_ms = 1_000u64;
        let mut buffered = song1_len;
        while buffered < 485_000_000 {
            buffered = (buffered + 6_000_000).min(485_000_000);
            let tick = t0 + Duration::from_millis(elapsed_ms);
            p.apply_metadata(
                make_meta(
                    tid,
                    "Keď Sme Sami",
                    "HEX",
                    "Všetko Najlepšie 2013 - 1992",
                    "",
                    Some(buffered),
                ),
                None,
                false,
                tick,
            );
            // Song 1 must NEVER ratchet upward toward 8:05 or drop to None.
            assert_eq!(p.effective_length_us(), Some(song1_len));
            elapsed_ms += 150;
        }
        assert!(p.stitched_stream);
        assert_eq!(p.effective_length_us(), Some(song1_len));
    }

    #[test]
    fn mse_catalog_duration_and_replay_back_to_song1_preserve_exact_progress_bars() {
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackHEX";
        let song1_len = 250_000_000; // 4:10 ("Keď Sme Sami")
        let song2_len = 235_000_000; // 3:55 ("Tak Sa Mi Zdá")
        let combined_len = song1_len + song2_len; // 8:05 (485s)
        let t0 = Instant::now();

        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p.apply_metadata(
            make_meta(
                tid,
                "Keď Sme Sami",
                "HEX",
                "Všetko Najlepšie 2013 - 1992",
                "",
                Some(song1_len),
            ),
            Some(0),
            true,
            t0,
        );
        p.apply_raw_position(0, t0, true, false);
        p.apply_metadata(
            make_meta(
                tid,
                "Keď Sme Sami",
                "HEX",
                "Všetko Najlepšie 2013 - 1992",
                "",
                Some(combined_len),
            ),
            None,
            false,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(p.effective_length_us(), Some(song1_len));

        // Transition to Song 2 at 4:10; catalog duration resolves Song 2's exact 3:55 length.
        let t_song2 = t0 + Duration::from_secs(250);
        p.apply_raw_position(song1_len, t_song2, false, false);
        p.apply_metadata(
            make_meta(
                tid,
                "Tak Sa Mi Zdá",
                "HEX",
                "Všetko Najlepšie 2013 - 1992",
                "",
                Some(combined_len),
            ),
            None,
            false,
            t_song2,
        );
        p.apply_raw_position(song1_len, t_song2, false, false);
        assert_eq!(p.effective_length_us(), None);
        assert!(p.apply_catalog_duration(song2_len, t_song2 + Duration::from_millis(80)));
        assert_eq!(p.effective_length_us(), Some(song2_len));

        // User clicks back to Song 1 while MSE buffer is STILL 8:05:
        // Get("Position") returns stale 260s first, then Seeked(0) arrives 40ms later.
        let t_back = t_song2 + Duration::from_secs(10);
        p.apply_raw_position(260_000_000, t_back, false, false);
        p.apply_metadata(
            make_meta(
                tid,
                "Keď Sme Sami",
                "HEX",
                "Všetko Najlepšie 2013 - 1992",
                "",
                Some(combined_len),
            ),
            None,
            false,
            t_back,
        );
        p.apply_raw_position(260_000_000, t_back + Duration::from_millis(5), false, false);
        assert!(p.apply_raw_position(0, t_back + Duration::from_millis(45), false, true));

        // At 0:33 into replayed Song 1, timer must be 0:33/4:10 (not "0:33" and not "0:33/8:05").
        let t_33s = t_back + Duration::from_millis(33_045);
        p.apply_raw_position(33_000_000, t_33s, false, false);
        let live_pos_us = p.current_raw_position_us(t_33s) - p.track_origin_us;
        assert_eq!(live_pos_us, 33_000_000);
        assert_eq!(p.effective_length_us(), Some(song1_len));
        assert_eq!(
            format_song_timer(live_pos_us, p.effective_length_us()),
            "0:33/4:10"
        );
    }

    #[test]
    fn mse_pre_stitched_buffer_manual_next_and_catalog_override() {
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackHEX";
        let combined_len = 485_000_000; // 8:05 already buffered before first Metadata
        let t0 = Instant::now();

        // 1. Offline manual Next from 1:15 -> 4:10 inside an unchanged 8:05 MSE buffer.
        let mut p = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p.apply_metadata(
            make_meta(tid, "Keď Sme Sami", "HEX", "Album", "", Some(combined_len)),
            Some(0),
            true,
            t0,
        );
        p.apply_raw_position(0, t0, true, false);
        let t_skip = t0 + Duration::from_secs(75);
        p.apply_raw_position(75_000_000, t_skip, false, false);
        p.apply_metadata(
            make_meta(tid, "Tak Sa Mi Zdá", "HEX", "Album", "", Some(combined_len)),
            None,
            false,
            t_skip,
        );
        assert!(p.apply_raw_position(250_000_000, t_skip + Duration::from_millis(20), false, true));
        assert!(p.stitched_stream);
        assert_eq!(p.track_origin_us, 250_000_000);
        assert_eq!(p.effective_base_position_us(), 0);
        assert_eq!(p.effective_length_us(), None);

        // 2. Pre-stitched Song 1 at 0:00 immediately snaps from 8:05 to 4:10 when catalog resolves.
        let mut p2 = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p2.apply_metadata(
            make_meta(tid, "Keď Sme Sami", "HEX", "Album", "", Some(combined_len)),
            Some(0),
            true,
            t0,
        );
        p2.apply_raw_position(0, t0, true, false);
        assert_eq!(p2.effective_length_us(), Some(combined_len));
        assert!(p2.apply_catalog_duration(250_000_000, t0 + Duration::from_millis(120)));
        assert!(p2.stitched_stream);
        assert_eq!(p2.effective_length_us(), Some(250_000_000));

        // 3. Mid-session join at raw 3:44 / 13:41 on a 3:20 song drops 13:41 immediately without clamping.
        let mut p3 = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1");
        p3.apply_metadata(
            make_meta(tid, "Danza Kuduro", "Lucenzo", "Album", "", Some(821_000_000)),
            Some(224_000_000),
            true,
            t0,
        );
        p3.apply_raw_position(224_000_000, t0, true, false);
        assert!(p3.apply_catalog_duration(200_000_000, t0 + Duration::from_millis(100)));
        assert!(p3.stitched_stream);
        assert_eq!(p3.effective_length_us(), None);
        assert_eq!(p3.effective_base_position_us(), 224_000_000);
    }

    #[test]
    fn browser_youtube_spa_transitions_and_preroll_ads_keep_accurate_video_length() {
        let tid = "/com/brave/MediaPlayer2/TrackList/Track3E3A0A603059D35A6D316E3952EDDC01";
        let t0 = Instant::now();

        assert!(is_browser_player(
            "",
            "org.mpris.MediaPlayer2.brave.instance1734",
            "Brave",
            tid,
            "file:///tmp/.org.chromium.Chromium.TRdpjX",
        ));
        assert!(!is_browser_player(
            "spotify",
            "org.mpris.MediaPlayer2.spotify",
            "Spotify",
            "/com/spotify/track/123",
            "",
        ));

        // Order A: `<video>` loads Video 2's longer duration (13:46) 40ms BEFORE JS updates `xesam:title`,
        // then `Position` resets to 0:00. Must NOT stay stuck with `effective_length_us() == None`.
        let mut p_a = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1734");
        p_a.apply_metadata(
            make_meta(tid, "Short Video", "Creator A", "", "", Some(300_000_000)),
            Some(120_000_000),
            true,
            t0,
        );
        p_a.apply_raw_position(120_000_000, t0, true, false);

        let t_dom = t0 + Duration::from_secs(5);
        p_a.apply_metadata(
            make_meta(tid, "Short Video", "Creator A", "", "", Some(826_501_000)),
            None,
            false,
            t_dom,
        );
        let t_title = t_dom + Duration::from_millis(40);
        assert!(p_a.apply_metadata(
            make_meta(
                tid,
                "Windows K2 – Microsoft is FIXING Windows",
                "TrigrZolt",
                "",
                "",
                Some(826_501_000)
            ),
            None,
            false,
            t_title,
        ));
        assert!(p_a.apply_raw_position(150_000, t_title + Duration::from_millis(10), false, false));
        assert!(!p_a.stitched_stream);
        assert_eq!(p_a.track_origin_us, 0);
        assert_eq!(p_a.effective_length_us(), Some(826_501_000));

        // Order B: JS updates `xesam:title` first while `<video>` still reports stale `Position` (120s)
        // and stale `mpris:length` (300s); 200ms later `<video>` loads 826.5s and resets `Position` to 0:00
        // (even if observed at 3.6s without `Seeked`).
        let mut p_b = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1734");
        p_b.apply_metadata(
            make_meta(tid, "Short Video", "Creator A", "", "", Some(300_000_000)),
            Some(120_000_000),
            true,
            t0,
        );
        p_b.apply_raw_position(120_000_000, t0, true, false);

        let t_nav = t0 + Duration::from_secs(5);
        assert!(p_b.apply_metadata(
            make_meta(
                tid,
                "Windows K2 – Microsoft is FIXING Windows",
                "TrigrZolt",
                "",
                "",
                Some(300_000_000)
            ),
            None,
            false,
            t_nav,
        ));
        // Immediate Get("Position") still sees outgoing video's 120s.
        p_b.apply_raw_position(120_050_000, t_nav + Duration::from_millis(5), false, false);
        assert!(p_b.stitched_stream);

        // 200ms later, `<video>` loads 826.5s -> triggers immediate Position re-check!
        assert!(p_b.apply_metadata(
            make_meta(
                tid,
                "Windows K2 – Microsoft is FIXING Windows",
                "TrigrZolt",
                "",
                "",
                Some(826_501_000)
            ),
            None,
            false,
            t_nav + Duration::from_millis(200),
        ));
        assert!(p_b.apply_raw_position(
            3_600_000,
            t_nav + Duration::from_millis(3_800),
            false,
            false
        ));
        assert!(!p_b.stitched_stream);
        assert_eq!(p_b.track_origin_us, 0);
        assert_eq!(p_b.effective_length_us(), Some(826_501_000));
        assert_eq!(p_b.effective_base_position_us(), 3_600_000);

        // A 20s pre-roll ad transitions into an 826.5s video that yt-dlp reports as 827s.
        let mut p_c = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance1734");
        p_c.apply_metadata(
            make_meta(
                tid,
                "Windows K2 – Microsoft is FIXING Windows",
                "TrigrZolt",
                "",
                "",
                Some(20_000_000),
            ),
            Some(0),
            true,
            t0,
        );
        p_c.apply_raw_position(0, t0, true, false);
        p_c.apply_catalog_duration(827_000_000, t0 + Duration::from_millis(400));
        // Ad skipped at 5s -> real 826.5s video loads!
        assert!(p_c.apply_metadata(
            make_meta(
                tid,
                "Windows K2 – Microsoft is FIXING Windows",
                "TrigrZolt",
                "",
                "",
                Some(826_501_000),
            ),
            None,
            false,
            t0 + Duration::from_secs(5),
        ));
        assert!(!p_c.stitched_stream);
        assert_eq!(p_c.effective_length_us(), Some(826_501_000));

        // Order D: 15s pre-roll ad without resolved catalog duration yet -> real 9:24 video starts at 0:00.
        let mut p_d = make_playing_player(":1.42", "org.mpris.MediaPlayer2.brave.instance821854");
        p_d.apply_metadata(
            make_meta(
                tid,
                "*NEW* PRIME 3.0 SKIN BUNDLE WORTH IT?",
                "Kaemi",
                "",
                "",
                Some(15_000_000),
            ),
            Some(0),
            true,
            t0,
        );
        p_d.apply_raw_position(0, t0, true, false);
        // After 5s of ad, ad finishes/skips and 563.9s video loads with Position back at 0:00.
        let t_real = t0 + Duration::from_secs(5);
        assert!(p_d.apply_metadata(
            make_meta(
                tid,
                "*NEW* PRIME 3.0 SKIN BUNDLE WORTH IT?",
                "Kaemi",
                "",
                "",
                Some(563_943_000),
            ),
            None,
            false,
            t_real,
        ));
        assert!(p_d.apply_raw_position(100_000, t_real + Duration::from_millis(20), false, false));
        assert!(!p_d.stitched_stream);
        assert_eq!(p_d.effective_length_us(), Some(563_943_000));
    }

    #[test]
    fn browser_cross_tab_switch_between_apple_music_and_youtube_preserves_exact_timestamps() {
        let tid = "/com/brave/MediaPlayer2/TrackList/Track240CF5CD880F574C26420FC5B4E9C6B3";
        let song1_len = 250_000_000; // 4:10
        let song2_len = 235_000_000; // 3:55
        let mse_buf_len = song1_len + song2_len; // 8:05
        let yt_len = 804_321_000; // 13:24
        let t0 = Instant::now();

        // 1. Apple Music Song 1 plays in Brave and appends Song 2 into its MSE buffer.
        let mut p = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        let apple_song1 = make_meta(
            tid,
            "Keď Sme Sami",
            "HEX",
            "Všetko Najlepšie 2013 - 1992",
            "",
            Some(song1_len),
        );
        p.apply_metadata(apple_song1, Some(0), true, t0);
        p.apply_raw_position(0, t0, true, false);
        let apple_song1_stitched = make_meta(
            tid,
            "Keď Sme Sami",
            "HEX",
            "Všetko Najlepšie 2013 - 1992",
            "",
            Some(mse_buf_len),
        );
        p.apply_metadata(apple_song1_stitched.clone(), None, false, t0 + Duration::from_secs(5));
        assert!(p.stitched_stream);
        assert_eq!(p.effective_length_us(), Some(song1_len));

        // 2. Switch to YouTube tab and start video at 0:00 -> plays to 0:30, then pauses.
        let t1 = t0 + Duration::from_secs(40);
        p.apply_raw_position(40_000_000, t1, false, false);
        let yt_meta = make_meta(
            tid,
            "Why Devs Love DLLs (And You Should Too)",
            "KeatDev",
            "",
            "",
            Some(yt_len),
        );
        assert!(p.apply_metadata(yt_meta.clone(), None, false, t1));
        assert!(p.apply_raw_position(200_000, t1 + Duration::from_millis(15), false, false));
        assert!(!p.stitched_stream);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.effective_length_us(), Some(yt_len));

        let t2 = t1 + Duration::from_secs(30);
        p.apply_raw_position(30_000_000, t2, false, false);
        p.status = PlaybackStatus::Paused;

        // 3. Switch back to Apple Music tab while Song 1 is already at 1:30 (90s).
        let t3 = t2 + Duration::from_secs(20);
        p.status = PlaybackStatus::Playing;
        assert!(p.apply_metadata(apple_song1_stitched.clone(), None, false, t3));
        assert!(p.apply_raw_position(90_000_000, t3 + Duration::from_millis(15), false, false));
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.effective_base_position_us(), 90_000_000);
        assert_eq!(p.effective_length_us(), Some(song1_len));
        // 450ms follow-up sync must NOT falsely re-anchor origin to 90s.
        let t3_followup = t3 + Duration::from_millis(465);
        p.apply_raw_position(90_450_000, t3_followup, false, false);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(
            p.current_raw_position_us(t3_followup) - p.track_origin_us,
            90_450_000
        );

        // 4. Start the YouTube video again while it's already at 0:30 (30s).
        let t4 = t3 + Duration::from_secs(5);
        p.apply_raw_position(95_000_000, t4, false, false);
        assert!(p.apply_metadata(yt_meta.clone(), None, false, t4));
        assert!(p.apply_raw_position(30_000_000, t4 + Duration::from_millis(15), false, false));
        assert!(!p.stitched_stream);
        assert_eq!(p.track_origin_us, 0);
        assert_eq!(p.effective_base_position_us(), 30_000_000);
        assert_eq!(p.effective_length_us(), Some(yt_len));

        // 5. Bonus: Apple Music advances to Song 2 (origin = 250s), switches to YouTube at 0:45,
        //    and returns to Apple Music Song 2 at 1:30 into Song 2 (raw 340s) -> restores 1:30/3:55.
        let t5 = t4 + Duration::from_secs(160);
        assert!(p.apply_metadata(apple_song1_stitched, None, false, t5));
        p.apply_raw_position(250_000_000, t5 + Duration::from_millis(10), false, false);
        let apple_song2 = make_meta(
            tid,
            "Tak Sa Mi Zdá",
            "HEX",
            "Všetko Najlepšie 2013 - 1992",
            "",
            Some(mse_buf_len),
        );
        let t6 = t5 + Duration::from_millis(100);
        assert!(p.apply_metadata(apple_song2.clone(), None, false, t6));
        assert!(p.apply_raw_position(250_000_000, t6, false, false));
        assert!(p.apply_catalog_duration(song2_len, t6 + Duration::from_millis(50)));
        assert_eq!(p.track_origin_us, 250_000_000);

        // Switch away to YouTube at 0:45, then return to Song 2 at raw 340s (1:30 into Song 2).
        let t7 = t6 + Duration::from_secs(60);
        p.apply_raw_position(310_000_000, t7, false, false);
        p.apply_metadata(yt_meta, None, false, t7);
        p.apply_raw_position(45_000_000, t7 + Duration::from_millis(10), false, false);
        assert_eq!(p.effective_base_position_us(), 45_000_000);

        let t8 = t7 + Duration::from_secs(30);
        p.apply_metadata(apple_song2, None, false, t8);
        p.apply_raw_position(340_000_000, t8 + Duration::from_millis(10), false, false);
        assert_eq!(p.track_origin_us, 250_000_000);
        assert_eq!(p.effective_base_position_us(), 90_000_000);
        assert_eq!(p.effective_length_us(), Some(song2_len));
    }

    #[test]
    fn browser_spa_resumed_video_and_single_track_buffer_reset_never_stick_at_zero() {
        let yt_tid = "/com/brave/MediaPlayer2/TrackList/Track240CF5CD880F574C26420FC5B4E9C6B3";
        let am_tid = "/com/brave/MediaPlayer2/TrackList/Track53FAF2BBF3DAC95AC7BB8C933C547F47";
        let t0 = Instant::now();

        // 1. YouTube SPA Order B: Video 1 (7:27 at 5:00) -> title updates to Video 2 (20:51)
        //    with stale length/pos -> 200ms later `<video>` loads 20:51 and resumes at 3:55 (235s).
        let mut p1 = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        p1.apply_metadata(
            make_meta(yt_tid, "Video 1", "Datastream", "", "", Some(447_101_000)),
            Some(300_000_000),
            true,
            t0,
        );
        p1.apply_raw_position(300_000_000, t0, true, false);

        let t_nav = t0 + Duration::from_secs(2);
        p1.apply_metadata(
            make_meta(
                yt_tid,
                "Martin vs A Literal Fly. Who Wins?",
                "GothamChess",
                "",
                "",
                Some(447_101_000),
            ),
            None,
            false,
            t_nav,
        );
        // Stale Get("Position") from outgoing Video 1 trips tentative stitched_stream at 302s.
        p1.apply_raw_position(302_000_000, t_nav + Duration::from_millis(5), false, false);
        assert!(p1.stitched_stream);
        assert!(p1.track_origin_us >= 300_000_000);

        // 200ms later `<video>` loads 20:51 (1251.321s) and resumes mid-video at 3:55 (235s).
        let t_load = t_nav + Duration::from_millis(200);
        p1.apply_metadata(
            make_meta(
                yt_tid,
                "Martin vs A Literal Fly. Who Wins?",
                "GothamChess",
                "",
                "",
                Some(1_251_321_000),
            ),
            None,
            false,
            t_load,
        );
        p1.apply_raw_position(235_000_000, t_load + Duration::from_millis(10), false, false);
        p1.apply_catalog_duration(1_251_000_000, t_load + Duration::from_millis(150));

        // 25 seconds later (raw 4:20 = 260s), timer must read 4:20/20:51 (NOT 0:25/20:51).
        let t_420 = t_load + Duration::from_millis(25_010);
        p1.apply_raw_position(260_000_000, t_420, false, false);
        assert!(!p1.stitched_stream);
        assert_eq!(p1.track_origin_us, 0);
        assert_eq!(p1.current_raw_position_us(t_420) - p1.track_origin_us, 260_000_000);
        assert_eq!(p1.effective_length_us(), Some(1_251_321_000));

        // 2. Same YouTube SPA Order B when Video 2 resumes AFTER Video 1's position (2:00 -> 3:55).
        let mut p2 = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        p2.apply_metadata(
            make_meta(yt_tid, "Video 1", "Datastream", "", "", Some(447_101_000)),
            Some(120_000_000),
            true,
            t0,
        );
        p2.apply_raw_position(120_000_000, t0, true, false);
        p2.apply_metadata(
            make_meta(
                yt_tid,
                "Martin vs A Literal Fly. Who Wins?",
                "GothamChess",
                "",
                "",
                Some(447_101_000),
            ),
            None,
            false,
            t_nav,
        );
        p2.apply_raw_position(122_000_000, t_nav + Duration::from_millis(5), false, false);
        p2.apply_metadata(
            make_meta(
                yt_tid,
                "Martin vs A Literal Fly. Who Wins?",
                "GothamChess",
                "",
                "",
                Some(1_251_321_000),
            ),
            None,
            false,
            t_load,
        );
        p2.apply_raw_position(235_000_000, t_load + Duration::from_millis(10), false, false);
        assert!(!p2.stitched_stream);
        assert_eq!(p2.track_origin_us, 0);
        assert_eq!(p2.effective_base_position_us(), 235_000_000);
        assert_eq!(p2.effective_length_us(), Some(1_251_321_000));

        // 3. Apple Music Song 2 ("Ferrari", 3:05) after Song 1 ("Moves Like Jagger", 3:21)
        //    replaces its MSE buffer with a single-track 3:05 buffer at 0:59, and LRCLIB
        //    returns 3:07 (187s): must un-stitch to 1:22/3:05 (NOT 0:23/3:07).
        let mut p3 = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        p3.stitched_stream = true;
        p3.track_origin_us = 201_000_000;
        p3.raw_length_us = Some(386_709_772);
        p3.raw_position_us = 260_000_000;
        p3.position_anchor = t0;
        p3.meta = make_meta(
            am_tid,
            "Ferrari",
            "James Hype & Miggy Dela Rosa",
            "Ferrari - Single",
            "",
            Some(386_709_772),
        );

        let t_reset = t0 + Duration::from_secs(1);
        p3.apply_metadata(
            make_meta(
                am_tid,
                "Ferrari",
                "James Hype & Miggy Dela Rosa",
                "Ferrari - Single",
                "",
                Some(185_709_772),
            ),
            None,
            false,
            t_reset,
        );
        p3.apply_raw_position(59_000_000, t_reset + Duration::from_millis(10), false, false);
        p3.apply_catalog_duration(187_000_000, t_reset + Duration::from_millis(50));
        let t_82 = t_reset + Duration::from_millis(23_010);
        p3.apply_raw_position(82_000_000, t_82, false, false);
        assert!(!p3.stitched_stream);
        assert_eq!(p3.track_origin_us, 0);
        assert_eq!(p3.current_raw_position_us(t_82) - p3.track_origin_us, 82_000_000);
        assert_eq!(p3.effective_length_us(), Some(185_709_772));
    }

    #[test]
    fn mse_gapless_transition_snaps_to_exact_prev_track_end_when_metadata_lags() {
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackKesha";
        let song1_len = 211_967_891;
        let combined_len = 432_000_000;
        let t0 = Instant::now();

        let mut p = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        p.apply_metadata(
            make_meta(
                tid,
                "Die Young",
                "Kesha",
                "Warrior (Expanded Edition)",
                "",
                Some(song1_len),
            ),
            Some(0),
            true,
            t0,
        );
        p.apply_raw_position(0, t0, true, false);
        assert!(p.track_length_is_exact_stream);

        // Buffer grows to include Song 2 while Song 1 is playing.
        p.apply_metadata(
            make_meta(
                tid,
                "Die Young",
                "Kesha",
                "Warrior (Expanded Edition)",
                "",
                Some(combined_len),
            ),
            None,
            false,
            t0 + Duration::from_secs(10),
        );
        assert!(p.stitched_stream);
        assert!(p.track_length_is_exact_stream);

        // Song 1 finishes at 211_967_891us, but MusicKit JS + D-Bus deliver Song 2 metadata and
        // Get("Position") 682ms late at 212_650_000us.
        let t_change = t0 + Duration::from_micros(212_600_000);
        p.apply_raw_position(212_600_000, t_change, false, false);
        assert!(p.apply_metadata(
            make_meta(
                tid,
                "Blow",
                "Kesha",
                "Cannibal",
                "",
                Some(combined_len),
            ),
            None,
            false,
            t_change,
        ));
        assert!(p.apply_raw_position(
            212_650_000,
            t_change + Duration::from_millis(50),
            false,
            false
        ));

        assert_eq!(p.track_origin_us, song1_len);
        assert_eq!(p.effective_base_position_us(), 212_650_000 - song1_len);
    }

    #[test]
    fn mse_late_seek_reanchors_short_next_skip_and_snaps_exact_boundary() {
        let tid = "/com/brave/MediaPlayer2/TrackList/TrackSkip";
        let song1_len = 212_000_000;
        let combined_len = 420_000_000;
        let t0 = Instant::now();

        // Part 1: User skips Next 7s before Song 1 ends (`Seeked(212s)` after stale `205s`).
        let mut p1 = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        p1.apply_metadata(
            make_meta(tid, "Song 1", "Artist", "Album", "", Some(song1_len)),
            Some(0),
            true,
            t0,
        );
        p1.apply_raw_position(0, t0, true, false);
        p1.apply_metadata(
            make_meta(tid, "Song 1", "Artist", "Album", "", Some(combined_len)),
            None,
            false,
            t0 + Duration::from_secs(5),
        );

        let t_skip = t0 + Duration::from_secs(205);
        p1.apply_raw_position(205_000_000, t_skip, false, false);
        p1.apply_metadata(
            make_meta(tid, "Song 2", "Artist", "Album", "", Some(combined_len)),
            None,
            false,
            t_skip,
        );
        // Stale Get("Position") arrives first at 205s (5ms after track_changed -> backdated 5ms).
        p1.apply_raw_position(205_000_000, t_skip + Duration::from_millis(5), false, false);
        assert_eq!(p1.track_origin_us, 204_995_000);

        // 60ms later, Seeked(212s) arrives (only 7s jump < 10s, must still re-anchor).
        assert!(p1.apply_raw_position(
            212_000_000,
            t_skip + Duration::from_millis(60),
            false,
            true
        ));
        assert_eq!(p1.track_origin_us, 212_000_000);
        assert_eq!(p1.effective_base_position_us(), 0);

        // Part 2: Un-signalled followup (>10s jump from stale 200s) landing at 212_350_000
        // snaps `track_origin_us` to `prev_track_exact_end_us` (212s) rather than 212.35s.
        let mut p2 = make_playing_player(":1.50", "org.mpris.MediaPlayer2.brave.instance1948");
        p2.apply_metadata(
            make_meta(tid, "Song 1", "Artist", "Album", "", Some(song1_len)),
            Some(0),
            true,
            t0,
        );
        p2.apply_raw_position(0, t0, true, false);
        p2.apply_metadata(
            make_meta(tid, "Song 1", "Artist", "Album", "", Some(combined_len)),
            None,
            false,
            t0 + Duration::from_secs(5),
        );
        let t_skip2 = t0 + Duration::from_secs(200);
        p2.apply_raw_position(200_000_000, t_skip2, false, false);
        p2.apply_metadata(
            make_meta(tid, "Song 2", "Artist", "Album", "", Some(combined_len)),
            None,
            false,
            t_skip2,
        );
        p2.apply_raw_position(200_000_000, t_skip2 + Duration::from_millis(5), false, false);
        assert_eq!(p2.track_origin_us, 199_995_000);

        assert!(p2.apply_raw_position(
            212_350_000,
            t_skip2 + Duration::from_millis(150),
            false,
            false
        ));
        assert_eq!(p2.track_origin_us, song1_len);
        assert_eq!(p2.effective_base_position_us(), 350_000);
    }
}
