mod captions;
mod island;
mod lrclib;
mod motion;
mod mpris;
mod mpv;
mod peer;
mod subtitles;

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::OsString;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use gtk::{
    gdk,
    gio::DBusConnection,
    glib,
};
use reko_lib::appearance::{ConfigStore, ConfigWatcher, Palette, RekoConfig};
use reko_lib::island_peer::{IslandRole, IslandSlotState, MultiPeerWatcher};
use serde::Deserialize;

use crate::island::{Input, Island};
use crate::mpris::{MediaCommand, MediaDesk, MprisWatcher, NowPlaying, TrackIcon};
use crate::mpv::{MpvWatcher, MPV_OWNER_PREFIX};

const USAGE: &str = "\
JAMeWi — Just Another Media Widget

Usage:
  jamewi [--demo] [--no-animation]
  jamewi status [--json | -j]

Daemon options:
  --demo              Show a simulated playing track without requiring an MPRIS player
  --no-animation      Switch states immediately and freeze looping wave motion

Commands (talk to the running JAMeWi daemon):
  status              Print current playback state (--json for scripts / ReCircles)
  -h, --help          Print this help message
  -V, --version       Print the JAMeWi version";

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Daemon { demo: bool, animation: bool },
    Status { json: bool },
    Help,
    Version,
}

fn parse_cli<I>(args: I) -> Result<CliCommand>
where
    I: IntoIterator<Item = OsString>,
{
    let mut iter = args.into_iter().peekable();
    match iter.peek().and_then(|a| a.to_str()) {
        Some("status") => {
            iter.next();
            let mut json = false;
            for arg in iter {
                match arg.to_str() {
                    Some("--json" | "-j") => json = true,
                    Some("--help" | "-h") => return Ok(CliCommand::Help),
                    _ => bail!(
                        "Unknown argument {:?} for `jamewi status`. Usage: jamewi status [--json]",
                        arg
                    ),
                }
            }
            Ok(CliCommand::Status { json })
        }
        _ => {
            let mut demo = false;
            let mut animation = true;
            for arg in iter {
                match arg.to_str() {
                    Some("--demo") => demo = true,
                    Some("--no-animation") => animation = false,
                    Some("--help" | "-h") => return Ok(CliCommand::Help),
                    Some("--version" | "-V") => return Ok(CliCommand::Version),
                    _ => bail!("Unknown argument {:?}. Run `jamewi --help` for usage.", arg),
                }
            }
            Ok(CliCommand::Daemon { demo, animation })
        }
    }
}

#[derive(Default)]
struct SourceArbiter {
    mpris: Vec<NowPlaying>,
    mpv: Vec<NowPlaying>,
}

impl SourceArbiter {
    fn update_mpris(&mut self, next: Vec<NowPlaying>) -> Vec<NowPlaying> {
        self.mpris = next;
        self.tracks()
    }

    fn update_mpv(&mut self, next: Vec<NowPlaying>) -> Vec<NowPlaying> {
        self.mpv = next;
        self.tracks()
    }

    fn tracks(&self) -> Vec<NowPlaying> {
        // Avoid duplicating mpv when both native mpv IPC and mpv-mpris are active.
        let has_native_mpv = !self.mpv.is_empty();
        let mut out = Vec::with_capacity(self.mpris.len() + self.mpv.len());
        for np in &self.mpris {
            if has_native_mpv && np.player_name.eq_ignore_ascii_case("mpv") {
                continue;
            }
            out.push(np.clone());
        }
        out.extend(self.mpv.iter().cloned());
        out
    }
}

fn subtitle_sources_match(a: &captions::SubtitleSourceHint, b: &captions::SubtitleSourceHint) -> bool {
    match (a, b) {
        (
            captions::SubtitleSourceHint::EmbeddedStream { ff_index: ia, .. },
            captions::SubtitleSourceHint::EmbeddedStream { ff_index: ib, .. },
        ) => ia == ib,
        (
            captions::SubtitleSourceHint::ExternalFile(pa),
            captions::SubtitleSourceHint::ExternalFile(pb),
        ) => pa == pb,
        (
            captions::SubtitleSourceHint::Language(la),
            captions::SubtitleSourceHint::Language(lb),
        ) => {
            let na = subtitles::normalize_lang_code(la);
            let nb = subtitles::normalize_lang_code(lb);
            na.is_some() && na == nb || la.eq_ignore_ascii_case(lb)
        }
        _ => a == b,
    }
}

fn merge_caption_options(
    primary: &[captions::CaptionOption],
    discovered: &[captions::CaptionOption],
) -> Vec<captions::CaptionOption> {
    let mut merged = primary.to_vec();
    let mut added = false;
    for opt in discovered {
        if !merged
            .iter()
            .any(|existing| subtitle_sources_match(&existing.source, &opt.source))
        {
            merged.push(opt.clone());
            added = true;
        }
    }
    if added && !primary.is_empty() {
        // Strip numeric suffixes before re-deduplicating so badges stay consistent.
        captions::deduplicate_caption_badges(&mut merged);
    }
    merged
}

fn find_active_caption_index(
    options: &[captions::CaptionOption],
    active: Option<&captions::SubtitleSourceHint>,
) -> Option<usize> {
    let target = active?;
    if matches!(
        target,
        captions::SubtitleSourceHint::Auto | captions::SubtitleSourceHint::Disabled
    ) {
        return None;
    }
    options
        .iter()
        .position(|opt| subtitle_sources_match(&opt.source, target))
}

fn resolve_effective_captions(
    extracted: Option<&Rc<captions::Timeline>>,
    np: &NowPlaying,
    effective_source: &captions::SubtitleSourceHint,
    has_override: bool,
) -> Option<Rc<captions::Timeline>> {
    if *effective_source == captions::SubtitleSourceHint::Disabled {
        return None;
    }
    extracted
        .and_then(|tl| {
            let delay_us = np.subtitle_hint.delay_us;
            if delay_us == 0 {
                return Some(tl.clone());
            }
            thread_local! {
                static SHIFT_MEMO: RefCell<Option<(std::rc::Weak<captions::Timeline>, i64, Option<Rc<captions::Timeline>>)>> =
                    const { RefCell::new(None) };
            }
            SHIFT_MEMO.with(|memo| {
                if let Some((weak, cached_delay, cached)) = memo.borrow().as_ref() {
                    if *cached_delay == delay_us
                        && weak.upgrade().is_some_and(|alive| Rc::ptr_eq(&alive, tl))
                    {
                        return cached.clone();
                    }
                }
                let shifted = captions::shift_timeline(tl, delay_us);
                *memo.borrow_mut() = Some((Rc::downgrade(tl), delay_us, shifted.clone()));
                shifted
            })
        })
        .or_else(|| (!has_override).then(|| np.live_captions.clone()).flatten())
}

pub struct App {
    demo: bool,
    demo_track_idx: Cell<usize>,
    desk: RefCell<MediaDesk>,
    sources: RefCell<SourceArbiter>,
    caption_override: RefCell<Option<(String, captions::SubtitleSourceHint)>>,
    caption_loader: RefCell<captions::Loader>,
    island: Rc<Island>,
    store: Option<ConfigStore>,
    bus: Option<DBusConnection>,
    control_registered: Cell<bool>,
    _peer_watcher: RefCell<Option<MultiPeerWatcher>>,
    _mpris_watcher: RefCell<Option<MprisWatcher>>,
    _mpv_watcher: RefCell<Option<MpvWatcher>>,
    clock_timer: RefCell<Option<glib::SourceId>>,
    reload_timer: RefCell<Option<glib::SourceId>>,
    _config_watcher: RefCell<Option<ConfigWatcher>>,
}

impl App {
    fn update_mpris(self: &Rc<Self>, next: Vec<NowPlaying>) {
        let tracks = self.sources.borrow_mut().update_mpris(next);
        self.set_tracks(tracks);
    }

    fn update_mpv(self: &Rc<Self>, next: Vec<NowPlaying>) {
        let tracks = self.sources.borrow_mut().update_mpv(next);
        self.set_tracks(tracks);
    }

    pub fn set_now_playing(self: &Rc<Self>, next: Option<NowPlaying>) {
        match next {
            Some(np) => self.set_tracks(vec![np]),
            None => self.set_tracks(Vec::new()),
        }
    }

    fn set_tracks(self: &Rc<Self>, tracks: Vec<NowPlaying>) {
        let prev_key = self
            .desk
            .borrow()
            .active()
            .map(|np| np.track_key.clone());
        let prev_pos = self.desk.borrow().stack_position();
        self.desk.borrow_mut().set_tracks(tracks);
        let next_key = self
            .desk
            .borrow()
            .active()
            .map(|np| np.track_key.clone());
        let next_pos = self.desk.borrow().stack_position();
        if prev_key.is_some() && next_key.is_some() && prev_key != next_key {
            // When a new soundtrack automatically jumps to 1/N, glide smoothly toward newest (-1).
            if let (Some((pi, pn)), Some((ni, nn))) = (prev_pos, next_pos) {
                if nn > pn && ni == 0 {
                    self.island.set_pending_switch_dir(-1);
                } else if ni != pi {
                    self.island
                        .set_pending_switch_dir(if ni > pi { 1 } else { -1 });
                }
            }
        }
        self.sync_active_captions();
        self.refresh();
    }

    fn sync_active_captions(self: &Rc<Self>) {
        if self.demo {
            return;
        }
        let active_meta = {
            let desk = self.desk.borrow();
            desk.active().map(|np| {
                (
                    np.track_key.clone(),
                    np.media.clone(),
                    np.subtitle_hint.source.clone(),
                    np.written_lyrics.clone(),
                )
            })
        };

        let override_source = {
            let mut slot = self.caption_override.borrow_mut();
            match (&active_meta, slot.as_ref()) {
                (Some((track_key, _, _, _)), Some((key, src))) if *key == *track_key => {
                    Some(src.clone())
                }
                _ => {
                    *slot = None;
                    None
                }
            }
        };
        let has_override = override_source.is_some();

        let effective_source = active_meta
            .as_ref()
            .map(|(_, _, src, _)| override_source.clone().unwrap_or_else(|| src.clone()));

        let request = active_meta.as_ref().zip(effective_source.as_ref()).map(
            |((track_key, media, _, written_lyrics), src)| captions::Request {
                track_key: track_key.clone(),
                media: media.clone(),
                subtitle_source: src.clone(),
                written_lyrics: written_lyrics.clone(),
            },
        );

        let mut loader = self.caption_loader.borrow_mut();
        let pending = loader.select(request);
        if let (Some(np), Some(src)) = (self.desk.borrow_mut().active_mut(), &effective_source) {
            np.caption_options = merge_caption_options(&np.caption_options, &loader.options);
            np.active_caption_index = find_active_caption_index(
                &np.caption_options,
                override_source
                    .as_ref()
                    .or(loader.active_source.as_ref())
                    .or(Some(src)),
            );
            np.captions =
                resolve_effective_captions(loader.timeline.as_ref(), np, src, has_override);
            np.plain_lyrics = loader.plain_lyrics.clone();
        }
        if let Some(job) = pending {
            let weak = Rc::downgrade(self);
            glib::MainContext::default().spawn_local(async move {
                let (Ok(result), Some(app)) = (job.result.await, weak.upgrade()) else {
                    return;
                };
                let mut loader = app.caption_loader.borrow_mut();
                if loader.finish(&job.cancelled, result) {
                    let resolved_dur = loader.catalog_duration_us;
                    let active_target = app.desk.borrow_mut().active_mut().map(|np| {
                        let override_src = app
                            .caption_override
                            .borrow()
                            .as_ref()
                            .filter(|(k, _)| *k == np.track_key)
                            .map(|(_, s)| s.clone());
                        let has_ov = override_src.is_some();
                        let eff_src = override_src
                            .clone()
                            .unwrap_or_else(|| np.subtitle_hint.source.clone());
                        np.caption_options =
                            merge_caption_options(&np.caption_options, &loader.options);
                        np.active_caption_index = find_active_caption_index(
                            &np.caption_options,
                            override_src
                                .as_ref()
                                .or(loader.active_source.as_ref())
                                .or(Some(&eff_src)),
                        );
                        np.captions = resolve_effective_captions(
                            loader.timeline.as_ref(),
                            np,
                            &eff_src,
                            has_ov,
                        );
                        np.plain_lyrics = loader.plain_lyrics.clone();
                        (np.player_owner.clone(), np.track_key.clone())
                    });
                    drop(loader);

                    let reemitted = resolved_dur
                        .zip(active_target)
                        .filter(|(_, (owner, _))| {
                            !owner.is_empty() && !owner.starts_with(MPV_OWNER_PREFIX)
                        })
                        .and_then(|(dur_us, (owner, track_key))| {
                            app._mpris_watcher
                                .borrow()
                                .as_ref()
                                .and_then(|w| w.apply_catalog_duration(&owner, &track_key, dur_us))
                        })
                        .is_some();
                    if !reemitted {
                        app.refresh();
                    }
                }
            });
        }
    }

    pub fn status_json(&self) -> String {
        let snap = self.desk.borrow().snapshot(Instant::now());
        serde_json::to_string(&snap).unwrap_or_else(|_| String::from("{}"))
    }

    pub fn island_slot_state(&self) -> IslandSlotState {
        self.island.slot_state()
    }

    fn emit_island_slot_state(&self, state: IslandSlotState) {
        if self.control_registered.get() {
            if let Some(conn) = &self.bus {
                peer::emit_island_state_changed(conn, state);
            }
        }
    }

    fn input(self: &Rc<Self>, input: Input) {
        match input {
            Input::Hover(inside) => {
                let prev_key = self.desk.borrow().active().map(|np| np.track_key.clone());
                if !self.desk.borrow_mut().hover(inside) {
                    return;
                }
                let next_key = self.desk.borrow().active().map(|np| np.track_key.clone());
                if prev_key != next_key {
                    self.sync_active_captions();
                }
            }
            Input::ToggleExpand => {
                if !self.desk.borrow_mut().toggle_expand() {
                    return;
                }
            }
            Input::Minimize => {
                let prev_key = self.desk.borrow().active().map(|np| np.track_key.clone());
                if !self.desk.borrow_mut().minimize() {
                    return;
                }
                let next_key = self.desk.borrow().active().map(|np| np.track_key.clone());
                if prev_key != next_key {
                    self.sync_active_captions();
                }
            }
            Input::Unroll => {
                if !self.desk.borrow_mut().unroll() {
                    return;
                }
            }
            Input::SelectPrevTrack => {
                if !self.desk.borrow_mut().select_prev_track() {
                    return;
                }
                self.island.set_pending_switch_dir(-1);
                self.sync_active_captions();
            }
            Input::SelectNextTrack => {
                if !self.desk.borrow_mut().select_next_track() {
                    return;
                }
                self.island.set_pending_switch_dir(1);
                self.sync_active_captions();
            }
            Input::Command(cmd) => {
                self.handle_media_command(cmd);
                return;
            }
            Input::CycleCaptions => {
                self.cycle_captions();
                return;
            }
            Input::Seek {
                track_key,
                position_us,
            } => {
                let mut desk = self.desk.borrow_mut();
                let Some(track) = desk
                    .active_mut()
                    .filter(|track| track.track_key == track_key && track.can_seek)
                else {
                    return;
                };
                let accepted = self.demo
                    || if track.player_owner.starts_with(MPV_OWNER_PREFIX) {
                        self._mpv_watcher.borrow().as_ref().is_some_and(|watcher| {
                            watcher.set_position(&track.player_owner, &track_key, position_us)
                        })
                    } else {
                        self._mpris_watcher.borrow().as_ref().is_some_and(|watcher| {
                            watcher.set_position(&track.player_owner, &track_key, position_us)
                        })
                    };
                if accepted {
                    track.base_position_us = position_us;
                    track.position_anchor = Instant::now();
                }
            }
            Input::SlotChanged(state) => {
                self.emit_island_slot_state(state);
                return;
            }
        }
        self.refresh();
    }

    fn cycle_captions(self: &Rc<Self>) {
        if self.demo {
            return;
        }
        let next_selection = {
            let desk = self.desk.borrow();
            let Some(active) = desk.active() else {
                return;
            };
            if active.caption_options.len() <= 1 {
                return;
            }
            let next_idx = active
                .active_caption_index
                .map_or(0, |i| (i + 1) % active.caption_options.len());
            (
                active.track_key.clone(),
                active.caption_options[next_idx].source.clone(),
            )
        };
        *self.caption_override.borrow_mut() = Some(next_selection);
        let tracks = self.sources.borrow().tracks();
        if !tracks.is_empty() {
            self.set_tracks(tracks);
        }
    }

    fn handle_media_command(self: &Rc<Self>, cmd: MediaCommand) {
        if self.demo {
            match cmd {
                MediaCommand::PlayPause => {
                    let changed = {
                        let mut desk = self.desk.borrow_mut();
                        if let Some(np) = desk.active_mut() {
                            let now = Instant::now();
                            np.base_position_us = np.position_us(now);
                            np.position_anchor = now;
                            np.playing = !np.playing;
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        self.refresh();
                    }
                }
                MediaCommand::Previous => {
                    let count = DEMO_TRACKS.len();
                    let next_idx = (self.demo_track_idx.get() + count - 1) % count;
                    self.demo_track_idx.set(next_idx);
                    self.set_now_playing(Some(make_demo_track(next_idx, 0)));
                }
                MediaCommand::Next => {
                    let next_idx = (self.demo_track_idx.get() + 1) % DEMO_TRACKS.len();
                    self.demo_track_idx.set(next_idx);
                    self.set_now_playing(Some(make_demo_track(next_idx, 0)));
                }
            }
            return;
        }

        let owner = {
            let mut desk = self.desk.borrow_mut();
            let Some(np) = desk.active_mut() else {
                return;
            };
            let owner = np.player_owner.clone();
            if cmd == MediaCommand::PlayPause && np.can_toggle_play {
                let now = Instant::now();
                np.base_position_us = np.position_us(now);
                np.position_anchor = now;
                np.playing = !np.playing;
            }
            owner
        };
        if cmd == MediaCommand::PlayPause {
            self.refresh();
        }
        if owner.starts_with(MPV_OWNER_PREFIX) {
            if let Some(watcher) = self._mpv_watcher.borrow().as_ref() {
                watcher.send_command(&owner, cmd);
            }
        } else if let Some(watcher) = self._mpris_watcher.borrow().as_ref() {
            watcher.send_command(&owner, cmd);
        }
    }

    fn needs_reduced_motion_clock(desk: &MediaDesk) -> bool {
        desk.stage() != mpris::Stage::Minimized
            && desk.active().is_some_and(|np| {
                np.playing
                    && (np.media.length_us.is_some()
                        || np.captions.is_some()
                        || np.live_captions.is_some())
            })
    }

    fn refresh(self: &Rc<Self>) {
        let show_clock = {
            let desk = self.desk.borrow();
            self.island.render(&desk);
            Self::needs_reduced_motion_clock(&desk)
        };
        self.sync_reduced_motion_clock(show_clock && !self.island.animations_enabled());
    }

    fn sync_reduced_motion_clock(self: &Rc<Self>, want: bool) {
        let mut slot = self.clock_timer.borrow_mut();
        if !want {
            if let Some(prev) = slot.take() {
                prev.remove();
            }
            return;
        }
        if slot.is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let src = glib::timeout_add_local(Duration::from_millis(250), move || {
            let Some(app) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if app.desk.borrow().active().is_none() || app.island.animations_enabled() {
                app.clock_timer.borrow_mut().take();
                return glib::ControlFlow::Break;
            }
            app.island.tick_reduced_motion_clock();
            glib::ControlFlow::Continue
        });
        *slot = Some(src);
    }

    fn schedule_config_reload(self: &Rc<Self>) {
        let mut slot = self.reload_timer.borrow_mut();
        if let Some(prev) = slot.take() {
            prev.remove();
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(Duration::from_millis(60), move || {
            if let Some(app) = weak.upgrade() {
                app.reload_timer.borrow_mut().take();
                app.reload_config();
            }
        });
        *slot = Some(source);
    }

    fn reload_config(self: &Rc<Self>) {
        let Some(store) = &self.store else {
            return;
        };
        match store.load_config() {
            Ok((cfg, palette)) => {
                let show_clock = {
                    let desk = self.desk.borrow();
                    self.island.apply_config(&cfg.appearance, palette, &desk);
                    Self::needs_reduced_motion_clock(&desk)
                };
                self.sync_reduced_motion_clock(show_clock && !self.island.animations_enabled());
            }
            Err(err) => {
                eprintln!("JAMeWi: {err}");
            }
        }
    }

    fn watch_config(self: &Rc<Self>) {
        let Some(store) = &self.store else {
            return;
        };
        let weak = Rc::downgrade(self);
        let watcher = ConfigWatcher::watch(store, move || {
            if let Some(app) = weak.upgrade() {
                app.schedule_config_reload();
            }
        });
        *self._config_watcher.borrow_mut() = Some(watcher);
    }

    fn shutdown(&self) {
        self.caption_loader.borrow_mut().shutdown();
        self.emit_island_slot_state(IslandSlotState::HIDDEN);
        if let Some(timer) = self.clock_timer.borrow_mut().take() {
            timer.remove();
        }
        self._mpv_watcher.borrow_mut().take();
        self._mpris_watcher.borrow_mut().take();
        self._peer_watcher.borrow_mut().take();
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("JAMeWi: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    match parse_cli(std::env::args_os().skip(1))? {
        CliCommand::Help => {
            println!("{USAGE}");
            Ok(())
        }
        CliCommand::Version => {
            println!("JAMeWi {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        CliCommand::Status { json } => run_status_command(json),
        CliCommand::Daemon { demo, animation } => run_daemon(demo, animation),
    }
}

#[derive(Deserialize)]
struct PrintableStatus {
    playing: bool,
    stage: String,
    #[serde(default)]
    player: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    timer: String,
    #[serde(default)]
    track_index: Option<usize>,
    #[serde(default)]
    track_count: Option<usize>,
}

fn run_status_command(json: bool) -> Result<()> {
    let raw_json = peer::client_get_status_json()?;
    if json {
        let value: serde_json::Value =
            serde_json::from_str(&raw_json).context("Invalid JSON from JAMeWi daemon")?;
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let status: PrintableStatus =
        serde_json::from_str(&raw_json).context("Invalid JSON from JAMeWi daemon")?;
    if !status.playing && status.stage == "hidden" {
        println!("No media currently playing.");
        return Ok(());
    }
    if let (Some(idx), Some(count)) = (status.track_index, status.track_count) {
        println!(
            "[{} {idx}/{count}] {} — {} ({})",
            status.stage, status.player, status.title, status.timer
        );
    } else {
        println!(
            "[{}] {} — {} ({})",
            status.stage, status.player, status.title, status.timer
        );
    }
    Ok(())
}

fn run_daemon(demo: bool, animation: bool) -> Result<()> {
    let (store, reko_cfg, palette) = match ConfigStore::open() {
        Ok(store) => match store.load_config() {
            Ok((cfg, palette)) => (Some(store), cfg, palette),
            Err(err) => {
                eprintln!("JAMeWi: {err}; using default appearance");
                (Some(store), RekoConfig::default(), Palette::default())
            }
        },
        Err(err) => {
            eprintln!("JAMeWi: {err}; using default appearance");
            (None, RekoConfig::default(), Palette::default())
        }
    };

    gdk::set_allowed_backends("wayland");
    gtk::init().context("Could not open a GTK window. Start JAMeWi from a Wayland session.")?;
    reko_lib::wayland_blur::Blur::prewarm();
    if !gtk_layer_shell::is_supported() {
        bail!("The compositor does not support the Wayland layer-shell protocol.");
    }
    let screen = gdk::Screen::default().context("Wayland session has no display")?;
    let bus_conn = if demo {
        peer::connect_session().ok()
    } else {
        Some(peer::connect_session()?)
    };

    let owner = Rc::new(OnceCell::<std::rc::Weak<App>>::new());
    let input = {
        let owner = owner.clone();
        Rc::new(move |event| {
            let Some(app) = owner.get().cloned() else {
                return;
            };
            glib::idle_add_local_once(move || {
                if let Some(app) = app.upgrade() {
                    app.input(event);
                }
            });
        })
    };

    let island = Island::new(&screen, animation, &reko_cfg.appearance, palette, input)?;
    let app = Rc::new(App {
        demo,
        demo_track_idx: Cell::new(0),
        desk: RefCell::new(MediaDesk::default()),
        sources: RefCell::new(SourceArbiter::default()),
        caption_override: RefCell::new(None),
        caption_loader: RefCell::new(captions::Loader::new()),
        island,
        store,
        bus: bus_conn,
        control_registered: Cell::new(false),
        _peer_watcher: RefCell::new(None),
        _mpris_watcher: RefCell::new(None),
        _mpv_watcher: RefCell::new(None),
        clock_timer: RefCell::new(None),
        reload_timer: RefCell::new(None),
        _config_watcher: RefCell::new(None),
    });
    owner
        .set(Rc::downgrade(&app))
        .expect("App is initialized once");

    app.watch_config();
    if let Some(connection) = &app.bus {
        let registered = peer::register_control(connection, &app, !demo)
            .context("Could not start JAMeWi control service")?;
        app.control_registered.set(registered);

        let weak_peer_app = Rc::downgrade(&app);
        let peer_watcher =
            MultiPeerWatcher::connect_for_role(connection, IslandRole::Jamewi, move |peers| {
                if let Some(app) = weak_peer_app.upgrade() {
                    app.island.set_peers(peers);
                }
            });
        app.island.set_peers(&peer_watcher.states());
        *app._peer_watcher.borrow_mut() = Some(peer_watcher);

        if !demo {
            let weak_mpris_app = Rc::downgrade(&app);
            let mpris_watcher = MprisWatcher::start(connection, move |now_playing| {
                if let Some(app) = weak_mpris_app.upgrade() {
                    app.update_mpris(now_playing);
                }
            });
            *app._mpris_watcher.borrow_mut() = Some(mpris_watcher);

            let weak_mpv_app = Rc::downgrade(&app);
            glib::idle_add_local_once(move || {
                let Some(app) = weak_mpv_app.upgrade() else {
                    return;
                };
                let weak_cb = Rc::downgrade(&app);
                let mpv_watcher = MpvWatcher::start(move |now_playing| {
                    if let Some(app) = weak_cb.upgrade() {
                        app.update_mpv(now_playing);
                    }
                });
                *app._mpv_watcher.borrow_mut() = Some(mpv_watcher);
            });
        }
    }

    app.refresh();
    glib::unix_signal_add_local_once(libc::SIGINT, gtk::main_quit);
    glib::unix_signal_add_local_once(libc::SIGTERM, gtk::main_quit);

    if demo {
        start_demo_playback(&app);
    }

    gtk::main();
    app.shutdown();
    Ok(())
}

const DEMO_TRACKS: [(&str, &str, &str, u64); 6] = [
    ("demo::water", "Light on the Water", "JAMeWi demo", 90),
    (
        "demo::paper-boats",
        "Paper Boats (Plain Lyrics)",
        "JAMeWi demo",
        180,
    ),
    (
        "demo::night-drive",
        "Neon Rain (Full Verses)",
        "JAMeWi demo",
        90,
    ),
    ("demo::midnight-city", "Midnight City — M83", "M83", 90),
    (
        "demo::veridis-quo",
        "Veridis Quo — Daft Punk",
        "Daft Punk",
        145,
    ),
    ("demo::starlight", "Starlight — Muse", "Muse", 120),
];

const DEMO_PLAIN_LYRICS: &str = "\
The corner shop has closed for rain,
Its painted sign swings on a chain.
I fold a boat from yesterday's news
And set it down beside my shoes.

The gutter takes it past the door,
Past chalk marks washed across the floor.
It catches on a maple leaf,
Then slips away beyond the street.

Under the bridge the water slows,
And every window turns to gold.
I walk the bank as far as I can see,
The paper boat a little ahead of me.

A bicycle hums along the lane.
The evening bus comes round again.
You wave at me from the other side,
Your coat still holding the afternoon light.

Tomorrow the road will dry by noon.
The corner shop will open soon.
I'll find another page below the stairs
And leave another boat out there.";

fn make_demo_track(index: usize, start_secs: u64) -> NowPlaying {
    let (key, title, artist, len_secs) = DEMO_TRACKS[index % DEMO_TRACKS.len()];
    let captions = match key {
        "demo::water" => demo_lyrics(),
        "demo::night-drive" => demo_full_verse_lyrics(),
        _ => None,
    }
    .map(Rc::new);
    NowPlaying {
        track_key: String::from(key),
        player_owner: String::new(),
        player_name: String::from("Spotify"),
        title: String::from(title),
        media: captions::MediaInfo {
            title: title.into(),
            artist: artist.into(),
            length_us: Some(len_secs * 1_000_000),
            ..Default::default()
        },
        subtitle_hint: captions::SubtitleHint::default(),
        caption_options: Vec::new(),
        active_caption_index: None,
        written_lyrics: "".into(),
        captions,
        plain_lyrics: (key == "demo::paper-boats").then(|| DEMO_PLAIN_LYRICS.into()),
        live_captions: None,
        icon: TrackIcon::Fallback,
        playing: true,
        can_go_previous: true,
        can_go_next: true,
        can_toggle_play: true,
        can_seek: true,
        base_position_us: start_secs * 1_000_000,
        position_anchor: Instant::now(),
        rate: 1.0,
    }
}

// Original demonstration verses with authored syllable/word boundaries and vocal gaps.
// Demo mode has no audio and never queries a provider for its simulated recordings.
fn demo_lyrics() -> Option<captions::Timeline> {
    type DemoSpan = (std::ops::Range<usize>, u64, u64);
    let verses: [(&str, &[DemoSpan]); 6] = [
        (
            "Follow the light",
            &[
                (0..3, 0, 420),
                (3..6, 420, 1080),
                (7..10, 1240, 1550),
                (11..16, 1700, 3850),
            ],
        ),
        (
            "Over the water",
            &[
                (0..1, 4550, 4850),
                (1..4, 4850, 5480),
                (5..8, 5550, 6050),
                (9..11, 6300, 7800),
                (11..14, 7800, 8750),
            ],
        ),
        (
            "Drift with the tide tonight",
            &[
                (0..5, 9600, 10250),
                (6..10, 10300, 10680),
                (11..14, 10720, 11020),
                (15..19, 11100, 12200),
                (20..22, 12350, 12750),
                (22..27, 12750, 14100),
            ],
        ),
        (
            "Stars on the harbor glow",
            &[
                (0..5, 14900, 15650),
                (6..8, 15750, 16050),
                (9..12, 16100, 16420),
                (13..16, 16500, 17150),
                (16..19, 17150, 17750),
                (20..24, 17900, 19350),
            ],
        ),
        (
            "Hold on until the dawn",
            &[
                (0..4, 20200, 20950),
                (5..7, 21050, 21450),
                (8..10, 21550, 21950),
                (10..13, 21950, 22450),
                (14..17, 22550, 22880),
                (18..22, 23000, 24500),
            ],
        ),
        (
            "Quiet before the morning",
            &[
                (0..3, 25300, 25950),
                (3..5, 25950, 26450),
                (6..8, 26550, 26900),
                (8..12, 26900, 27650),
                (13..16, 27750, 28050),
                (17..21, 28150, 28800),
                (21..24, 28800, 29450),
            ],
        ),
    ];
    let mut cues = Vec::new();
    for cycle in (0..90_000_000).step_by(30_000_000) {
        for (text, words) in verses {
            let spans: Vec<_> = words
                .iter()
                .map(|(bytes, a, b)| captions::TimedSpan {
                    bytes: bytes.clone(),
                    start_us: cycle + a * 1000,
                    end_us: cycle + b * 1000,
                })
                .collect();
            cues.push(captions::Cue {
                start_us: spans.first()?.start_us,
                end_us: spans.last()?.end_us,
                text: text.into(),
                spans,
            });
        }
    }
    captions::Timeline::new(cues).map(captions::Timeline::with_pauses)
}

// Original line-synced (full-verse) demonstration lyrics with short, medium, and long verses
// to showcase smooth Dynamic Island resizing without trailing ellipsis.
fn demo_full_verse_lyrics() -> Option<captions::Timeline> {
    let verses: [(&str, u64, u64); 6] = [
        ("Stay right here", 0, 3_600),
        (
            "Driving past the sodium streetlights while the rain streaks across the windshield",
            4_000,
            9_400,
        ),
        (
            "City reflections fading in the rearview mirror",
            9_900,
            14_400,
        ),
        ("Breathe", 14_900, 18_200),
        (
            "Every turn along the harbor road brings back the hum of an old summer radio",
            18_700,
            24_400,
        ),
        ("We keep rolling through the quiet night", 24_900, 29_400),
    ];
    let mut cues = Vec::new();
    for cycle in (0..90_000_000).step_by(30_000_000) {
        for (text, start_ms, end_ms) in verses {
            cues.push(captions::Cue {
                start_us: cycle + start_ms * 1000,
                end_us: cycle + end_ms * 1000,
                text: text.into(),
                spans: Vec::new(),
            });
        }
    }
    captions::Timeline::new(cues).map(captions::Timeline::with_pauses)
}

fn start_demo_playback(app: &Rc<App>) {
    let weak_initial = Rc::downgrade(app);
    glib::timeout_add_local_once(Duration::from_millis(350), move || {
        if let Some(app) = weak_initial.upgrade() {
            app.demo_track_idx.set(0);
            app.set_now_playing(Some(make_demo_track(0, 50))); // Starts at 0:50/1:30
        }
    });

    // Advance cleanly to the next demo track if left playing past the end.
    let weak_loop = Rc::downgrade(app);
    glib::timeout_add_local(Duration::from_secs(1), move || {
        let Some(app) = weak_loop.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let reached_end = app.desk.borrow().active().is_some_and(|np| {
            np.playing
                && np
                    .media
                    .length_us
                    .is_some_and(|len| np.position_us(Instant::now()) >= len)
        });
        if reached_end {
            let next_idx = (app.demo_track_idx.get() + 1) % DEMO_TRACKS.len();
            app.demo_track_idx.set(next_idx);
            app.set_now_playing(Some(make_demo_track(next_idx, 0)));
        }
        glib::ControlFlow::Continue
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(slice: &[&str]) -> Vec<OsString> {
        slice.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_daemon_and_status_cli_subcommands() {
        assert_eq!(
            parse_cli(args(&[])).unwrap(),
            CliCommand::Daemon {
                demo: false,
                animation: true
            }
        );
        assert_eq!(
            parse_cli(args(&["--demo", "--no-animation"])).unwrap(),
            CliCommand::Daemon {
                demo: true,
                animation: false
            }
        );
        assert_eq!(
            parse_cli(args(&["status", "--json"])).unwrap(),
            CliCommand::Status { json: true }
        );
    }

    #[test]
    fn demo_next_track_provides_untimed_lyrics_for_scrolling() {
        let demo = make_demo_track(1, 0);
        assert_eq!(demo.track_key, "demo::paper-boats");
        assert!(demo.captions.is_none());
        let lyrics = demo.plain_lyrics.as_deref().unwrap();
        assert!(lyrics.lines().filter(|line| !line.is_empty()).count() >= 20);
    }

    #[test]
    fn demo_lyrics_keep_all_timed_verses() {
        let timeline = demo_lyrics().expect("demo lyrics timeline");
        assert_eq!(timeline.len(), 18);
        for i in 0..timeline.len() {
            assert!(
                !timeline.get(i).unwrap().spans.is_empty(),
                "demo cue {i} has valid timed spans"
            );
        }
    }

    #[test]
    fn demo_full_verse_lyrics_have_line_only_cues_with_varying_lengths() {
        let timeline = demo_full_verse_lyrics().expect("full-verse demo lyrics timeline");
        assert_eq!(timeline.len(), 18);
        let mut min_len = usize::MAX;
        let mut max_len = 0;
        for i in 0..timeline.len() {
            let cue = timeline.get(i).unwrap();
            assert!(
                cue.spans.is_empty(),
                "full-verse demo cue {i} must have no word spans"
            );
            min_len = min_len.min(cue.text.len());
            max_len = max_len.max(cue.text.len());
        }
        assert!(min_len <= 10 && max_len >= 70);
    }

    #[test]
    fn source_arbiter_prefers_most_recent_playing_and_deduplicates_mpv_mpris() {
        let make_np = |owner: &str, name: &str, key: &str, playing: bool| NowPlaying {
            track_key: key.into(),
            player_owner: owner.into(),
            player_name: name.into(),
            title: key.into(),
            media: captions::MediaInfo::default(),
            subtitle_hint: captions::SubtitleHint::default(),
            caption_options: Vec::new(),
            active_caption_index: None,
            written_lyrics: "".into(),
            captions: None,
            plain_lyrics: None,
            live_captions: None,
            icon: TrackIcon::Fallback,
            playing,
            can_go_previous: false,
            can_go_next: false,
            can_toggle_play: true,
            can_seek: true,
            base_position_us: 0,
            position_anchor: Instant::now(),
            rate: 1.0,
        };

        let mut arbiter = SourceArbiter::default();
        let mut desk = MediaDesk::default();

        let tracks = arbiter.update_mpris(vec![make_np(":1.10", "Brave", "brave::1", true)]);
        desk.set_tracks(tracks);
        assert_eq!(desk.active().unwrap().player_owner, ":1.10");
        assert_eq!(desk.stack_position(), Some((0, 1)));

        // Starting playback in mpv adds a 2nd soundtrack and automatically switches to newest (1/2).
        let tracks = arbiter.update_mpv(vec![make_np("mpv:1234", "mpv", "mpv:1234::a", true)]);
        desk.set_tracks(tracks);
        assert_eq!(desk.active().unwrap().player_owner, "mpv:1234");
        assert_eq!(desk.stack_position(), Some((0, 2)));

        // Duplicate mpv-mpris signal does not shadow or duplicate native mpv IPC.
        let tracks = arbiter.update_mpris(vec![
            make_np(":1.10", "Brave", "brave::1", true),
            make_np(":1.99", "mpv", "mpris-mpv::a", true),
        ]);
        desk.set_tracks(tracks);
        assert_eq!(desk.active().unwrap().player_owner, "mpv:1234");
        assert_eq!(desk.stack_position(), Some((0, 2)));

        // Closing mpv hands back cleanly to the remaining MPRIS soundtrack.
        let tracks = arbiter.update_mpv(Vec::new());
        desk.set_tracks(tracks);
        assert_eq!(desk.active().unwrap().player_owner, ":1.99");
        assert_eq!(desk.stack_position(), Some((0, 2)));
    }

    #[test]
    fn merge_caption_options_deduplicates_and_matches_active_index() {
        let primary = vec![
            captions::CaptionOption {
                source: captions::SubtitleSourceHint::EmbeddedStream {
                    ff_index: 2,
                    lang: Some("en".into()),
                },
                badge: "EN".into(),
                label: "ENG".into(),
            },
            captions::CaptionOption {
                source: captions::SubtitleSourceHint::EmbeddedStream {
                    ff_index: 3,
                    lang: Some("sk".into()),
                },
                badge: "SK".into(),
                label: "SLK".into(),
            },
        ];
        let discovered = vec![
            captions::CaptionOption {
                source: captions::SubtitleSourceHint::EmbeddedStream {
                    ff_index: 2,
                    lang: Some("en".into()),
                },
                badge: "EN".into(),
                label: "ENG".into(),
            },
            captions::CaptionOption {
                source: captions::SubtitleSourceHint::ExternalFile(std::path::PathBuf::from(
                    "/videos/movie.en.srt",
                )),
                badge: "EN".into(),
                label: "EN (Sidecar)".into(),
            },
        ];
        let merged = merge_caption_options(&primary, &discovered);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].badge, "EN");
        assert_eq!(merged[1].badge, "SK");
        assert_eq!(merged[2].badge, "EN2");
        assert_eq!(
            find_active_caption_index(
                &merged,
                Some(&captions::SubtitleSourceHint::EmbeddedStream {
                    ff_index: 3,
                    lang: Some("sk".into()),
                })
            ),
            Some(1)
        );
    }
}
