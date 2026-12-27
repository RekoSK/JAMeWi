use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::f64::consts::TAU;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

use anyhow::Result;
use gtk::cairo::{self, Context, Format, ImageSurface, LineCap, LineJoin};
use gtk::gdk::prelude::GdkContextExt;
use gtk::gdk_pixbuf::Pixbuf;
use gtk::pango::{
    Alignment, AttrFontFeatures, AttrList, EllipsizeMode, FontDescription, Layout as PangoLayout,
    Weight, SCALE,
};
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use reko_lib::appearance::{lerp_rgb, AppearanceConfig, Palette, Rgb};
use reko_lib::island_peer::{dock_opened, IslandSlotState, PeerSlot};
use reko_lib::lens::{self, Glass};
use reko_lib::silk_progress::SilkBar;
use reko_lib::wayland_blur::{Blur, RegionScratch};

use crate::captions::{Cue, Row, Timeline, LINE_LEAD_US};
use crate::motion::{
    color, lerp, press_scale, rounded_rect, shell_rim, smoothstep, ControlId, CounterRoll, Face, IconPose, Material,
    Motion, TargetLayout, EXPANDED_HEIGHT, EXPANDED_ICON_PAD, EXPANDED_ICON_SIZE,
    EXPANDED_LYRICS_HEIGHT, ISLAND_GAP, PILL_ICON_PAD, PILL_ICON_SIZE, SHADOW_STEPS,
    UNDER_MINIMIZED_TOP,
};
#[cfg(test)]
use crate::motion::SURFACE_TOP;
use crate::mpris::{format_song_timer, MediaCommand, MediaDesk, NowPlaying, Stage, TrackIcon};

mod karaoke;
mod plain_lyrics;

use plain_lyrics::PlainLyrics;

const BASE_PANEL_WIDTH: f64 = 380.0;
const MIN_PANEL_WIDTH: f64 = 248.0;
const MIN_PILL_WIDTH: f64 = 224.0;
const MAX_PILL_WIDTH: f64 = 332.0;
const MAX_VERSE_WIDTH: f64 = 960.0;
const MIN_EXPANDED_WIDTH: f64 = 304.0;
const MAX_SURFACE_CARD_HEIGHT: f64 = EXPANDED_LYRICS_HEIGHT + 8.0;
const SHADOW_GUTTER: f64 = 14.0;

const COMPACT_RIGHT_X: f64 = PILL_ICON_PAD + PILL_ICON_SIZE + 10.0; // 54.0
const COMPACT_RIGHT_PAD: f64 = 18.0;
const EXPANDED_RIGHT_X: f64 = EXPANDED_ICON_PAD + EXPANDED_ICON_SIZE + 14.0; // 80.0
const EXPANDED_RIGHT_PAD: f64 = 16.0;
const EXPANDED_HEADER_BOTTOM_Y: f64 = EXPANDED_ICON_PAD + EXPANDED_ICON_SIZE; // 66.0
const LYRICS_REEL_SIDE_PAD: f64 = 14.0;

const MINIMIZE_BTN_SIZE: f64 = 26.0;
const MINIMIZE_BTN_PAD_RIGHT: f64 = 14.0;
const MINIMIZE_BTN_Y: f64 = 12.0;

const NAV_ROW_Y: f64 = 74.0;
const NAV_BOTTOM_PAD: f64 = 12.0;
const NAV_BTN_H: f64 = 28.0;
const NAV_SIDE_W: f64 = 38.0;
const NAV_CENTER_W: f64 = 48.0;
const NAV_CAPTION_W: f64 = 52.0;
const NAV_GAP: f64 = 8.0;
const NAV_GROUP_W: f64 = NAV_SIDE_W + NAV_GAP + NAV_CENTER_W + NAV_GAP + NAV_SIDE_W; // 140.0

const COMPACT_TITLE_SIZE: f64 = 13.5;
const EXPANDED_TITLE_SIZE: f64 = 16.5;
const COMPACT_TIMER_SIZE: f64 = 11.0;
const EXPANDED_TIMER_SIZE: f64 = 13.0;
const COMPACT_BADGE_FONT: f64 = 10.5;
const COMPACT_BADGE_H: f64 = 17.5;
const COMPACT_BADGE_GAP: f64 = 8.0;
const STEPPER_PAD_RIGHT: f64 = MINIMIZE_BTN_PAD_RIGHT;
const STEPPER_ARROW_SIZE: f64 = 24.0;
const STEPPER_FONT_SIZE: f64 = 11.5;

const MAX_TICK_DT: f64 = 1.0 / 30.0;

pub enum Input {
    Hover(bool),
    ToggleExpand,
    Minimize,
    /// Another island opened the lip at the top edge that they share.
    Unroll,
    SelectPrevTrack,
    SelectNextTrack,
    Command(MediaCommand),
    CycleCaptions,
    Seek { track_key: String, position_us: u64 },
    SlotChanged(IslandSlotState),
}

type Handler = Rc<dyn Fn(Input)>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    const fn square(x: f64, y: f64, size: f64) -> Self {
        Self {
            x,
            y,
            w: size,
            h: size,
        }
    }

    fn contains(self, px: f64, py: f64, pad: f64) -> bool {
        px >= self.x - pad
            && px <= self.x + self.w + pad
            && py >= self.y - pad
            && py <= self.y + self.h + pad
    }

    fn center(self) -> (f64, f64) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone, Copy, Debug)]
struct MediaMetrics {
    pill_width: f64,
    expanded_width: f64,
    expanded_height: f64,
    compact_right_w: f64,
    expanded_title_w: f64,
    compact_timer_w: f64,
    expanded_timer_w: f64,
    compact_badge_w: Option<f64>,
    stepper_w: Option<f64>,
    stepper_count_w: f64,
}

struct ProgressDrag {
    track_key: String,
    device: Option<gdk::Device>,
    x: f64,
}

#[derive(Clone)]
struct MediaCardView {
    track_key: String,
    stack_pos: (usize, usize),
    player_name: String,
    title: String,
    captions: Option<Rc<Timeline>>,
    plain_lyrics: Option<Rc<PlainLyrics>>,
    caption_track_badge: Option<String>,
    caption_track_label: Option<String>,
    icon: TrackIcon,
    playing: bool,
    can_go_previous: bool,
    can_go_next: bool,
    can_toggle_play: bool,
    can_seek: bool,
    length_us: Option<u64>,
    base_position_us: u64,
    position_anchor: Instant,
    rate: f64,
    displayed_pos_secs: u64,
    displayed_cue_index: Option<usize>,
    timer_text: String,
    metrics: MediaMetrics,
}

impl MediaCardView {
    fn same_track(&self, other: &Self) -> bool {
        self.track_key == other.track_key
    }

    fn is_stacked(&self) -> bool {
        self.stack_pos.1 > 1
    }

    fn track_prev_enabled(&self) -> bool {
        self.is_stacked() && self.stack_pos.0 > 0
    }

    fn track_next_enabled(&self) -> bool {
        self.is_stacked() && self.stack_pos.0 + 1 < self.stack_pos.1
    }

    fn counter_label(&self) -> Option<String> {
        self.is_stacked()
            .then(|| format!("{}/{}", self.stack_pos.0 + 1, self.stack_pos.1))
    }

    fn position_us(&self, now: Instant) -> u64 {
        let raw = if self.playing {
            let elapsed = now
                .saturating_duration_since(self.position_anchor)
                .as_micros() as f64
                * self.rate.clamp(0.0, 8.0);
            self.base_position_us
                .saturating_add(elapsed.round().max(0.0) as u64)
        } else {
            self.base_position_us
        };
        match self.length_us {
            Some(len) if len > 0 => raw.min(len),
            _ => raw,
        }
    }

    fn live_progress(&self, now: Instant) -> Option<f64> {
        let len = self.length_us.filter(|&l| l > 0)?;
        let pos = self.position_us(now).min(len);
        Some((pos as f64 / len as f64).clamp(0.0, 1.0))
    }

    fn focus_caption_index(&self, pos_us: u64) -> Option<usize> {
        Some(
            self.captions
                .as_ref()?
                .display_focus_index(pos_us, LINE_LEAD_US),
        )
    }

    /// Row of the lyrics that is sung at a position.
    fn lyric_row(&self, pos_us: u64) -> Option<usize> {
        Some(self.captions.as_ref()?.row_at(pos_us, LINE_LEAD_US))
    }

    fn focus_caption(&self, pos_us: u64) -> Option<&Cue> {
        let timeline = self.captions.as_ref()?;
        timeline.get(timeline.display_focus_index(pos_us, LINE_LEAD_US))
    }

    fn target_layout(&self) -> TargetLayout {
        TargetLayout {
            pill_width: self.metrics.pill_width,
            expanded_size: (self.metrics.expanded_width, self.metrics.expanded_height),
            stacked: self.is_stacked(),
        }
    }

    fn sync_live_clock(
        &mut self,
        now: Instant,
        panel_w: f64,
        max_verse_w: f64,
        font_family: &str,
    ) -> bool {
        let pos_us = self.position_us(now);
        let secs = pos_us / 1_000_000;
        let cue_index = self.focus_caption_index(pos_us);
        let line_changed = self.displayed_cue_index != cue_index;
        self.displayed_cue_index = cue_index;

        let mut digits_changed = false;
        let secs_changed = secs != self.displayed_pos_secs;
        if secs_changed {
            let prev_digits = self.timer_text.len();
            self.displayed_pos_secs = secs;
            self.timer_text = format_song_timer(pos_us, self.length_us);
            digits_changed = self.timer_text.len() != prev_digits;
        }

        // Re-measure when the active verse changes (for full-verse dynamic island resizing)
        // or when timestamp digit count changes (e.g. 9:59 -> 10:00).
        if line_changed || digits_changed {
            self.metrics = measure_media_card(self, panel_w, max_verse_w, font_family);
        }

        line_changed || secs_changed
    }
}

#[derive(Clone, Copy)]
struct AppearanceFlags {
    animate: bool,
    high_contrast: bool,
    translucency: u8,
    blur_enabled: bool,
    ui_scale: f64,
}

fn compute_appearance_flags(appearance: &AppearanceConfig, cli_animation: bool) -> AppearanceFlags {
    let settings = gtk::Settings::default();
    let animate = cli_animation
        && appearance.animations
        && settings
            .as_ref()
            .is_none_or(|s| s.is_gtk_enable_animations())
        && std::env::var_os("RECIRCLES_REDUCED_MOTION").is_none();
    let high_contrast = appearance.high_contrast
        || settings
            .and_then(|s| s.gtk_theme_name())
            .is_some_and(|s| s.to_ascii_lowercase().contains("highcontrast"));
    let solid = appearance.translucency == 0
        || high_contrast
        || std::env::var_os("RECIRCLES_REDUCED_TRANSPARENCY").is_some();
    let translucency = if solid {
        0
    } else {
        appearance.translucency.min(100)
    };
    let blur_enabled = appearance.blur && !solid;
    let ui_scale = if appearance.scale.is_finite() {
        appearance.scale.clamp(0.6, 2.0)
    } else {
        1.0
    };
    AppearanceFlags {
        animate,
        high_contrast,
        translucency,
        blur_enabled,
        ui_scale,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputShapeKey {
    active: bool,
    bridge_top: bool,
    surface_w: i32,
    x_q: i32,
    w_q: i32,
    h_q: i32,
    r_q: i32,
    y_q: i32,
}

pub struct Island {
    window: gtk::Window,
    canvas: gtk::DrawingArea,
    cli_animation: bool,
    flags: Cell<AppearanceFlags>,
    palette: Cell<Palette>,
    font_family: RefCell<String>,
    panel_width: Cell<f64>,
    dual_logical_width: Cell<f64>,
    eff_scale: Cell<f64>,
    motion: RefCell<Motion<MediaCardView>>,
    last_emitted_slot: Cell<IslandSlotState>,
    blur: RefCell<Option<Option<Blur>>>,
    last_input_shape: Cell<Option<InputShapeKey>>,
    ticking: Cell<bool>,
    pointer_inside: Cell<bool>,
    pointer_pos: Cell<Option<(f64, f64)>>,
    pointer_cursor_active: Cell<bool>,
    pending_switch_dir: Cell<i8>,
    progress_drag: RefCell<Option<ProgressDrag>>,
    live: LiveParts,
    input: Handler,
}

/// What keeps changing while the island itself rests: the lyrics and the progress bar.
#[derive(Default)]
struct LiveParts {
    /// Frames left to paint after the sung line, or the rows, came to rest.
    line: Cell<u8>,
    rows: Cell<u8>,
}

impl LiveParts {
    /// Follow one frame of `motion`. Call it for every frame, painted or not.
    fn follow(&self, motion: &Motion<MediaCardView>, now: Instant) {
        let keep = |cell: &Cell<u8>, moving: bool| {
            cell.set(if moving { 2 } else { cell.get().saturating_sub(1) });
        };
        let busy = motion.faces.last().is_some_and(|face| {
            face.card.captions.as_ref().is_some_and(|timeline| {
                let pos = face.card.position_us(now);
                face.card.playing && karaoke::busy(timeline, pos, timeline.row_at(pos, LINE_LEAD_US))
            })
        });
        keep(&self.line, busy);
        keep(&self.rows, motion.lyrics_moving());
    }

    /// The areas to paint, in logical units, or `None` when more than these changed.
    fn areas(&self, motion: &Motion<MediaCardView>, center_x: f64, palette: &Palette, material: Material) -> Option<[Option<Rect>; 2]> {
        let pose = motion.pose();
        let open = motion.expand_blend();
        let at_rest = motion.is_quiet()
            && motion.lift() == 0.0
            && pose.pop_scale == 1.0
            && (open == 0.0 || open == 1.0)
            && matches!(motion.stage_goal(), Some(Stage::Compact | Stage::Expanded));
        let face = motion.faces.last().filter(|_| at_rest)?;
        let left = center_x + pose.x_offset - pose.width * 0.5;
        let (row, right_edge) = progress_row(motion, &face.card.metrics, pose.width);
        let bar = progress_bar(Rect { x: left + row.x, y: pose.top_y + row.y, ..row }, open, palette, material, 1.0);
        let (x, y, w, h) = bar.bounds();
        let bar = Rect { x, y, w, h };
        let lyrics = (face.card.captions.is_some() && (self.line.get() > 0 || self.rows.get() > 0)).then(|| {
            if open == 0.0 {
                return karaoke::compact_area(pill_lyric_rect(left + row.x, pose.top_y, right_edge - row.x));
            }
            let mut reel = lyrics_reel_rect(pose.width, nav_row_y(pose.height));
            reel.x += left;
            reel.y += pose.top_y;
            let following = self.rows.get() == 0 && motion.reel_lyrics(0).2 == 0.0;
            if following { karaoke::reel_band(reel) } else { reel }
        });
        Some([Some(bar), lyrics])
    }
}

impl Island {
    pub fn new(
        screen: &gdk::Screen,
        cli_animation: bool,
        appearance: &AppearanceConfig,
        palette: Palette,
        input: Handler,
    ) -> Result<Rc<Self>> {
        let base_provider = gtk::CssProvider::new();
        base_provider.load_from_data(include_bytes!("style.css"))?;
        gtk::StyleContext::add_provider_for_screen(
            screen,
            &base_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("JAMeWi");
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_app_paintable(true);
        window.set_visual(screen.rgba_visual().as_ref());
        window.style_context().add_class("jamewi");
        window.init_layer_shell();
        window.set_namespace("jamewi");
        window.set_layer(Layer::Top);
        window.set_anchor(Edge::Top, true);
        window.set_layer_shell_margin(Edge::Top, 0);
        window.set_exclusive_zone(0);
        window.set_keyboard_mode(KeyboardMode::None);

        let canvas = gtk::DrawingArea::new();
        if let Some(accessible) = canvas.accessible() {
            accessible.set_name("JAMeWi Media Island");
        }
        canvas.add_events(
            gdk::EventMask::ENTER_NOTIFY_MASK
                | gdk::EventMask::LEAVE_NOTIFY_MASK
                | gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::SCROLL_MASK
                | gdk::EventMask::SMOOTH_SCROLL_MASK,
        );
        window.add(&canvas);
        canvas.show();

        window.connect_realize(|widget| {
            if let Some(window) = widget.window() {
                window.input_shape_combine_region(&cairo::Region::create(), 0, 0);
            }
        });

        let flags = compute_appearance_flags(appearance, cli_animation);
        let font_name = normalized_font_family(&appearance.font);
        let island = Rc::new(Self {
            window,
            canvas,
            cli_animation,
            flags: Cell::new(flags),
            palette: Cell::new(palette),
            font_family: RefCell::new(font_name),
            panel_width: Cell::new(BASE_PANEL_WIDTH),
            dual_logical_width: Cell::new(BASE_PANEL_WIDTH * 2.0 + ISLAND_GAP + 48.0),
            eff_scale: Cell::new(1.0),
            motion: RefCell::new(Motion::default()),
            last_emitted_slot: Cell::new(IslandSlotState::HIDDEN),
            blur: RefCell::new(None),
            last_input_shape: Cell::new(None),
            ticking: Cell::new(false),
            pointer_inside: Cell::new(false),
            pointer_pos: Cell::new(None),
            pointer_cursor_active: Cell::new(false),
            pending_switch_dir: Cell::new(0),
            progress_drag: RefCell::new(None),
            live: LiveParts::default(),
            input,
        });

        island.update_surface_metrics();
        island.connect_events(screen);
        Ok(island)
    }

    pub fn animations_enabled(&self) -> bool {
        self.flags.get().animate
    }

    pub fn set_pending_switch_dir(&self, dir: i8) {
        self.pending_switch_dir.set(dir.signum());
    }

    pub fn slot_state(&self) -> IslandSlotState {
        self.motion.borrow().slot_state()
    }

    pub fn set_peers(self: &Rc<Self>, peers: &[PeerSlot]) {
        let animate = self.flags.get().animate;
        let opened = dock_opened(self.motion.borrow().peers(), peers);
        let moving = self.motion.borrow_mut().set_peers(peers, animate);
        self.sync_surface_and_redraw(moving);
        if opened {
            (self.input)(Input::Unroll);
        }
    }

    fn notify_slot_if_changed(&self) {
        let next = self.motion.borrow().slot_state();
        let prev = self.last_emitted_slot.get();
        if !prev.approx_eq(next) {
            self.last_emitted_slot.set(next);
            (self.input)(Input::SlotChanged(next));
        }
    }

    pub fn apply_config(
        self: &Rc<Self>,
        appearance: &AppearanceConfig,
        palette: Palette,
        desk: &MediaDesk,
    ) {
        let flags = compute_appearance_flags(appearance, self.cli_animation);
        self.flags.set(flags);
        self.palette.set(palette);
        *self.font_family.borrow_mut() = normalized_font_family(&appearance.font);
        clear_text_cache();
        self.last_input_shape.set(None);
        self.update_surface_metrics();
        {
            let mut motion = self.motion.borrow_mut();
            if let Some(active) = motion.faces.last_mut() {
                let font = self.font_family.borrow();
                active.card.metrics = measure_media_card(
                    &active.card,
                    self.panel_width.get(),
                    self.dual_logical_width.get(),
                    &font,
                );
            }
        }
        self.render(desk);
        self.clear_drawn_rect();
        self.canvas.queue_draw();
    }

    fn update_surface_metrics(&self) {
        self.clear_drawn_rect();
        let display = self.window.display();
        let monitor = display
            .primary_monitor()
            // Wayland may leave the primary monitor unset. Use the layout origin.
            .or_else(|| display.monitor_at_point(0, 0));
        let (mon_w, mon_h) = monitor.map_or((1920, 1080), |monitor| {
            if self.window.monitor().as_ref() != Some(&monitor) {
                self.window.set_monitor(&monitor);
            }
            let geom = monitor.geometry();
            (geom.width().max(320), geom.height().max(320))
        });
        let user_scale = self.flags.get().ui_scale;
        let fit_w = f64::from(mon_w - 16) / (BASE_PANEL_WIDTH + SHADOW_GUTTER * 2.0);
        let fit_h =
            f64::from(mon_h - 24) / (MAX_SURFACE_CARD_HEIGHT + SHADOW_GUTTER * 2.0 + UNDER_MINIMIZED_TOP);
        let eff_scale = user_scale.min(fit_w).min(fit_h).max(0.5);
        let max_logical_w =
            ((f64::from(mon_w - 16) / eff_scale) - SHADOW_GUTTER * 2.0).max(MIN_PANEL_WIDTH);
        let panel_w = max_logical_w.clamp(MIN_PANEL_WIDTH, BASE_PANEL_WIDTH);
        let dual_logical_w = (panel_w * 3.0 + ISLAND_GAP * 2.0 + 48.0)
            .max(MAX_VERSE_WIDTH)
            .min(max_logical_w);

        self.panel_width.set(panel_w);
        self.dual_logical_width.set(dual_logical_w);
        self.eff_scale.set(eff_scale);
        let _ = self
            .motion
            .borrow_mut()
            .set_max_half_span(dual_logical_w * 0.5, false);

        let surface_w = ((dual_logical_w + SHADOW_GUTTER * 2.0) * eff_scale).ceil() as i32;
        let surface_h = ((MAX_SURFACE_CARD_HEIGHT + SHADOW_GUTTER * 2.0 + UNDER_MINIMIZED_TOP) * eff_scale)
            .ceil() as i32;
        self.canvas.set_size_request(surface_w, surface_h);
    }

    pub fn render(self: &Rc<Self>, desk: &MediaDesk) {
        let animate = self.flags.get().animate;
        if self.progress_drag.borrow().as_ref().is_some_and(|drag| {
            desk.stage() == Stage::Minimized
                || !desk.active().is_some_and(|track| {
                    track.track_key == drag.track_key
                        && track.can_seek
                        && track.media.length_us.is_some_and(|length| length > 0)
                })
        }) {
            self.progress_drag.borrow_mut().take();
        }

        let switch_dir = self.pending_switch_dir.replace(0);
        let active = if let Some(np) = desk.active() {
            let now = Instant::now();
            let stack_pos = desk.stack_position().unwrap_or((0, 1));
            let mut motion = self.motion.borrow_mut();
            let previous = motion.faces.last().map(|face| &face.card);
            let card = self.build_card_view(np, stack_pos, previous);
            let previous_lyrics = previous.and_then(|before| before.captions.clone());
            let prog = card.live_progress(now);
            let live_row = card.lyric_row(card.position_us(now));
            let is_playing = card.playing;
            let counter_label = card.counter_label();
            let layout = card.target_layout();
            let now_us = glib::monotonic_time().max(0) as u64;
            if previous_lyrics.is_some_and(|before| !continues(&before, card.captions.as_deref())) {
                motion.end_browse(animate);
            }
            let mut moving = motion.show_with_dir(
                card,
                desk.stage(),
                layout,
                now_us,
                animate,
                switch_dir,
                MediaCardView::same_track,
            );
            moving |= motion.set_playing(is_playing, animate);
            motion.update_progress_target(prog, animate, self.flags.get().high_contrast);
            moving |=
                motion.update_lyric_target(live_row, animate && desk.stage() != Stage::Minimized);
            moving |= motion.update_counter_label(counter_label, switch_dir, animate);
            moving
        } else {
            self.set_pointer_inside(false);
            self.pointer_pos.set(None);
            self.sync_cursor(false);
            self.motion.borrow_mut().close(animate)
        };
        self.notify_slot_if_changed();

        let (hover_moving, hit_ctrl) = if self.progress_drag.borrow().is_some() {
            (false, Some(ControlId::Progress))
        } else if let Some(pos) = self.pointer_pos.get() {
            let inside = self.pos_inside_pose(pos);
            self.set_pointer_inside(inside);
            let hit = self.hit_control(pos);
            self.sync_cursor(self.is_clickable(hit));
            let moving = self.motion.borrow_mut().set_hovered(inside, hit, animate);
            (moving, hit)
        } else {
            (false, None)
        };
        self.sync_accessible_description(hit_ctrl);

        self.sync_surface_and_redraw(active || hover_moving);
    }

    pub fn tick_reduced_motion_clock(&self) {
        let now = Instant::now();
        let panel_w = self.panel_width.get();
        let max_verse_w = self.dual_logical_width.get();
        let font = self.font_family.borrow();
        let mut motion = self.motion.borrow_mut();
        let ctrl = motion.hovered_control();
        if let Some(active) = motion.faces.last_mut() {
            let changed = active
                .card
                .sync_live_clock(now, panel_w, max_verse_w, &font);
            let live_prog = active.card.live_progress(now);
            let live_row = active.card.lyric_row(active.card.position_us(now));
            let redraw = changed || active.card.captions.is_some();
            let updated_layout = changed.then(|| active.card.target_layout());
            if let Some(layout) = updated_layout {
                let _ = motion.update_layout(layout, false);
            }
            motion.update_progress_target(live_prog, false, false);
            motion.snap_lyric_scroll(live_row, 0.25);
            let (open_goal, bridge_top, pose) = (
                motion.is_open_goal(),
                motion.bridges_top(),
                motion.pose(),
            );
            drop(motion);
            if changed {
                self.notify_slot_if_changed();
                self.update_input_shape(open_goal, bridge_top, pose);
                self.sync_accessible_description(ctrl);
            }
            if redraw {
                self.queue_island_draw();
            }
        }
    }

    fn sync_cursor(&self, clickable: bool) {
        if self.pointer_cursor_active.replace(clickable) == clickable {
            return;
        }
        let Some(gdk_win) = self.canvas.window() else {
            return;
        };
        if clickable {
            let cursor = gdk::Cursor::from_name(&gdk_win.display(), "pointer");
            gdk_win.set_cursor(cursor.as_ref());
        } else {
            gdk_win.set_cursor(None);
        }
    }

    fn is_clickable(&self, ctrl: Option<ControlId>) -> bool {
        match ctrl {
            Some(
                ControlId::Minimize
                | ControlId::Prev
                | ControlId::PlayPause
                | ControlId::Next
                | ControlId::Captions
                | ControlId::Progress
                | ControlId::LyricPrev
                | ControlId::LyricNext
                | ControlId::LyricHere
                | ControlId::TrackPrev
                | ControlId::TrackNext,
            ) => true,
            Some(ControlId::Shell) => self.motion.borrow().stage_goal() == Some(Stage::Minimized),
            None => false,
        }
    }

    fn sync_accessible_description(&self, ctrl: Option<ControlId>) {
        let Some(accessible) = self.canvas.accessible() else {
            return;
        };
        let motion = self.motion.borrow();
        if let Some(face) = motion.faces.last() {
            let name = match ctrl {
                Some(ControlId::Minimize) => "Minimize media island to top",
                Some(ControlId::Prev) => "Previous track",
                Some(ControlId::PlayPause) => {
                    if face.card.playing {
                        "Pause"
                    } else {
                        "Play"
                    }
                }
                Some(ControlId::Next) => "Next track",
                Some(ControlId::Captions) => face
                    .card
                    .caption_track_label
                    .as_deref()
                    .unwrap_or("Switch captions"),
                Some(ControlId::Progress) => "Seek in track",
                Some(ControlId::LyricPrev) => "Jump to previous lyric",
                Some(ControlId::LyricNext) => "Jump to next lyric",
                Some(ControlId::LyricHere) => "Jump to this lyric",
                Some(ControlId::TrackPrev) => "Newer soundtrack",
                Some(ControlId::TrackNext) => "Older soundtrack",
                Some(ControlId::Shell) if motion.stage_goal() == Some(Stage::Minimized) => {
                    "Expand minimized media island"
                }
                _ => "JAMeWi Media Island",
            };
            if accessible.name().as_deref() != Some(name) {
                accessible.set_name(name);
            }
            let mut description = if let Some(counter) = face.card.counter_label() {
                format!(
                    "({counter}) {} — {} ({})",
                    face.card.player_name, face.card.title, face.card.timer_text
                )
            } else {
                format!(
                    "{} — {} ({})",
                    face.card.player_name, face.card.title, face.card.timer_text
                )
            };
            if let Some(cue) = face
                .card
                .focus_caption(face.card.position_us(Instant::now()))
            {
                description.push_str(" · ");
                description.push_str(&cue.text);
            }
            if accessible.description().as_deref() != Some(&description) {
                accessible.set_description(&description);
            }
        } else {
            accessible.set_name("JAMeWi Media Island");
            accessible.set_description("");
        }
    }

    fn build_card_view(
        &self,
        np: &NowPlaying,
        stack_pos: (usize, usize),
        previous: Option<&MediaCardView>,
    ) -> MediaCardView {
        let now = Instant::now();
        let pos_us = np.position_us(now);
        let displayed_pos_secs = pos_us / 1_000_000;
        let timer_text = format_song_timer(pos_us, np.media.length_us);
        let (caption_track_badge, caption_track_label) = if np.caption_options.len() > 1 {
            let count = np.caption_options.len();
            if let Some((idx, opt)) = np
                .active_caption_index
                .and_then(|i| np.caption_options.get(i).map(|o| (i, o)))
            {
                (
                    Some(opt.badge.clone()),
                    Some(format!("Switch captions ({} · {}/{count})", opt.label, idx + 1)),
                )
            } else {
                (
                    Some(String::from("CC")),
                    Some(format!("Switch captions ({count} available)")),
                )
            }
        } else {
            (None, None)
        };
        let plain_lyrics = np
            .plain_lyrics
            .as_ref()
            .filter(|_| np.captions.is_none())
            .map(|text| {
                previous
                    .filter(|card| card.track_key == np.track_key)
                    .and_then(|card| card.plain_lyrics.as_ref())
                    .filter(|lyrics| lyrics.text() == text.as_ref())
                    .cloned()
                    .unwrap_or_else(|| Rc::new(PlainLyrics::new(text.clone())))
            });
        let mut view = MediaCardView {
            track_key: np.track_key.clone(),
            stack_pos,
            player_name: np.player_name.clone(),
            title: np.title.clone(),
            captions: np.captions.clone(),
            plain_lyrics,
            caption_track_badge,
            caption_track_label,
            icon: np.icon.clone(),
            playing: np.playing,
            can_go_previous: np.can_go_previous,
            can_go_next: np.can_go_next,
            can_toggle_play: np.can_toggle_play,
            can_seek: np.can_seek,
            length_us: np.media.length_us,
            base_position_us: np.base_position_us,
            position_anchor: np.position_anchor,
            rate: np.rate,
            displayed_pos_secs,
            displayed_cue_index: np
                .captions
                .as_ref()
                .map(|t| t.display_focus_index(pos_us, LINE_LEAD_US)),
            timer_text,
            metrics: default_media_metrics(),
        };
        let font = self.font_family.borrow();
        view.metrics = measure_media_card(
            &view,
            self.panel_width.get(),
            self.dual_logical_width.get(),
            &font,
        );
        view
    }

    fn update_input_shape(
        &self,
        open_goal: bool,
        bridge_top: bool,
        pose: crate::motion::ShellPose,
    ) {
        let Some(gdk_win) = self.window.window() else {
            return;
        };
        let scale = self.eff_scale.get();
        let surface_w = self.surface_width();
        let active = open_goal && pose.open >= 0.20;
        let key = if active {
            InputShapeKey {
                active: true,
                bridge_top,
                surface_w,
                x_q: (pose.x_offset * scale * 2.0).round() as i32,
                w_q: (pose.width * scale * 2.0).round() as i32,
                h_q: (pose.height * scale * 2.0).round() as i32,
                r_q: (pose.radius * scale * 2.0).round() as i32,
                y_q: (pose.top_y * scale * 2.0).round() as i32,
            }
        } else {
            InputShapeKey {
                active: false,
                bridge_top: false,
                surface_w,
                x_q: 0,
                w_q: 0,
                h_q: 0,
                r_q: 0,
                y_q: 0,
            }
        };
        if self.last_input_shape.get() == Some(key) {
            return;
        }
        self.last_input_shape.set(Some(key));
        thread_local! {
            static INPUT_SCRATCH: RefCell<RegionScratch> = RefCell::new(RegionScratch::new());
        }
        INPUT_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            if active {
                pose.append_input_region(&mut scratch, surface_w, scale, bridge_top);
            } else {
                scratch.clear();
            }
            let region = scratch.to_region();
            gdk_win.input_shape_combine_region(&region, 0, 0);
        });
    }

    /// Widget pixels the island can touch.
    fn shell_widget_rect(
        motion: &Motion<MediaCardView>,
        alloc_w: i32,
        alloc_h: i32,
        scale: f64,
    ) -> Option<(i32, i32, i32, i32)> {
        let pose = motion.pose();
        if pose.open <= 0.002 || scale <= 0.0 || alloc_w <= 1 || alloc_h <= 1 {
            return None;
        }
        let center_x = (f64::from(alloc_w) / scale) * 0.5;
        let (x, y, w, h) = if motion.lift() > 0.0 {
            motion.lens_shape(center_x).bounds()
        } else {
            (
                center_x + pose.x_offset - pose.width * 0.5 - 20.0,
                pose.top_y - 20.0,
                pose.width + 40.0,
                pose.height + 44.0,
            )
        };
        widget_rect(Rect { x, y, w, h }, scale, alloc_w, alloc_h)
    }

    fn clear_drawn_rect(&self) {
        let key = self.canvas.as_ptr() as usize;
        LAST_DRAWN_RECTS.with(|cell| {
            cell.borrow_mut().remove(&key);
        });
    }

    fn queue_island_draw(&self) {
        let alloc_w = self.canvas.allocated_width();
        let alloc_h = self.canvas.allocated_height();
        if alloc_w <= 1 || alloc_h <= 1 {
            self.canvas.queue_draw();
            return;
        }
        let motion = self.motion.borrow();
        let cur = Self::shell_widget_rect(&motion, alloc_w, alloc_h, self.eff_scale.get());
        drop(motion);
        let key = self.canvas.as_ptr() as usize;
        let prev_entry = LAST_DRAWN_RECTS.with(|cell| cell.borrow().get(&key).copied());
        let Some(prev) = prev_entry else {
            self.canvas.queue_draw();
            return;
        };
        let dirty = match (prev, cur) {
            (None, None) => return,
            (Some(r), None) | (None, Some(r)) => r,
            (Some(a), Some(b)) => (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        };
        if dirty.2 > dirty.0 && dirty.3 > dirty.1 {
            self.canvas
                .queue_draw_area(dirty.0, dirty.1, dirty.2 - dirty.0, dirty.3 - dirty.1);
        }
    }

    /// Queue the lyrics and the progress bar alone, if nothing else changed.
    fn queue_live_draw(&self) -> bool {
        let (alloc_w, alloc_h) = (self.canvas.allocated_width(), self.canvas.allocated_height());
        let scale = self.eff_scale.get();
        let motion = self.motion.borrow();
        let flags = self.flags.get();
        let material = Material {
            translucency: flags.translucency,
            compositor_blur: flags.blur_enabled,
            high_contrast: flags.high_contrast,
        };
        let center_x = f64::from(alloc_w) / scale * 0.5;
        let Some(areas) = self.live.areas(&motion, center_x, &self.palette.get(), material) else {
            return false;
        };
        for (x0, y0, x1, y1) in areas.into_iter().flatten().filter_map(|r| widget_rect(r, scale, alloc_w, alloc_h)) {
            self.canvas.queue_draw_area(x0, y0, x1 - x0, y1 - y0);
        }
        true
    }

    fn hide_island_at_rest(&self) {
        self.last_input_shape.set(None);
        self.clear_drawn_rect();
        trim_text_cache(32);
        self.window.hide();
    }

    fn sync_surface_and_redraw(self: &Rc<Self>, moving: bool) {
        let (hidden_at_rest, open_goal, bridge_top, pose) = {
            let motion = self.motion.borrow();
            (
                motion.is_hidden_at_rest(),
                motion.is_open_goal(),
                motion.bridges_top(),
                motion.pose(),
            )
        };
        if !moving && hidden_at_rest {
            self.hide_island_at_rest();
            return;
        }
        self.window.show();
        self.update_input_shape(open_goal, bridge_top, pose);
        self.queue_island_draw();

        if moving && !self.ticking.replace(true) {
            let weak = Rc::downgrade(self);
            let previous = Cell::new(None);
            let started = glib::monotonic_time();
            let mapped_at_start = self.window.is_mapped();
            self.canvas.add_tick_callback(move |_, clock| {
                let Some(island) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let now = clock.frame_time();
                let refresh_us = clock
                    .current_timings()
                    .and_then(|timings| timings.refresh_interval())
                    .map_or(0, |interval| interval.get() as i64);
                let dt = tick_dt(&previous, now, started, mapped_at_start, refresh_us);
                let AppearanceFlags {
                    animate: animate_flag,
                    high_contrast,
                    ..
                } = island.flags.get();

                let mut clock_changed = false;
                let not_dragging = island.progress_drag.borrow().is_none();
                let mut still_moving = {
                    let tick_now = Instant::now();
                    let panel_w = island.panel_width.get();
                    let max_verse_w = island.dual_logical_width.get();
                    let font = island.font_family.borrow();
                    let mut motion = island.motion.borrow_mut();
                    let (live_prog, live_row, updated_layout) =
                        if let Some(active) = motion.faces.last_mut() {
                            clock_changed =
                                active
                                    .card
                                    .sync_live_clock(tick_now, panel_w, max_verse_w, &font);
                            let pos_us = active.card.position_us(tick_now);
                            (
                                active.card.live_progress(tick_now),
                                active.card.lyric_row(pos_us),
                                clock_changed.then(|| active.card.target_layout()),
                            )
                        } else {
                            (None, None, None)
                        };
                    if let Some(layout) = updated_layout {
                        let _ = motion.update_layout(layout, animate_flag);
                    }
                    motion.update_progress_target(live_prog, animate_flag, high_contrast);
                    let _ = motion.update_lyric_target(live_row, animate_flag && not_dragging);
                    let moving = motion.advance(dt, animate_flag && not_dragging);
                    island.live.follow(&motion, tick_now);
                    // The clock and the lyrics go on even when nothing is on its way right now.
                    let listening = motion.stage_goal().is_some_and(|s| s != Stage::Minimized)
                        && motion.faces.last().is_some_and(|face| face.card.playing);
                    moving || (animate_flag && listening)
                };
                if clock_changed {
                    let ctrl = island.motion.borrow().hovered_control();
                    island.sync_accessible_description(ctrl);
                }
                island.notify_slot_if_changed();

                if let Some(pos) = island
                    .pointer_pos
                    .get()
                    .filter(|_| island.progress_drag.borrow().is_none())
                {
                    let inside = island.pos_inside_pose(pos);
                    island.set_pointer_inside(inside);
                    let hit = island.hit_control(pos);
                    island.sync_cursor(island.is_clickable(hit));
                    let hover_changed =
                        island
                            .motion
                            .borrow_mut()
                            .set_hovered(inside, hit, animate_flag);
                    still_moving |= hover_changed;
                    clock_changed |= hover_changed;
                }

                let (hidden_at_rest, open_goal, bridge_top, pose) = {
                    let motion = island.motion.borrow();
                    (
                        motion.is_hidden_at_rest(),
                        motion.is_open_goal(),
                        motion.bridges_top(),
                        motion.pose(),
                    )
                };
                if !still_moving && hidden_at_rest {
                    island.ticking.set(false);
                    island.hide_island_at_rest();
                    return glib::ControlFlow::Break;
                }
                island.update_input_shape(open_goal, bridge_top, pose);
                if clock_changed || !not_dragging || !island.queue_live_draw() {
                    island.queue_island_draw();
                }
                if still_moving {
                    glib::ControlFlow::Continue
                } else {
                    island.ticking.set(false);
                    glib::ControlFlow::Break
                }
            });
        }
    }

    fn surface_width(&self) -> i32 {
        let min_w = ((self.dual_logical_width.get() + SHADOW_GUTTER * 2.0) * self.eff_scale.get())
            .ceil() as i32;
        self.canvas.allocated_width().max(min_w)
    }

    fn logical_center_x(&self) -> f64 {
        (f64::from(self.surface_width()) / self.eff_scale.get()) * 0.5
    }

    fn shell_local_coords(
        &self,
        (sx, sy): (f64, f64),
        x_offset: f64,
        shell_w: f64,
        top_y: f64,
    ) -> (f64, f64) {
        let scale = self.eff_scale.get().max(0.1);
        let cx = self.logical_center_x() + x_offset;
        let left = cx - shell_w * 0.5;
        (sx / scale - left, sy / scale - top_y)
    }

    fn pos_inside_pose(&self, pos: (f64, f64)) -> bool {
        let motion = self.motion.borrow();
        if !motion.is_open_goal() {
            return false;
        }
        let pose = motion.pose();
        if pose.open < 0.20 {
            return false;
        }
        let bridge_top = motion.bridges_top();
        let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
        let min_ly = if bridge_top && pose.top_y > 0.0 {
            -pose.top_y - 1.0
        } else {
            -1.0
        };
        lx >= -1.0 && lx <= pose.width + 1.0 && ly >= min_ly && ly <= pose.height + 1.0
    }

    fn hit_control(&self, pos: (f64, f64)) -> Option<ControlId> {
        let motion = self.motion.borrow();
        if !motion.is_open_goal() {
            return None;
        }
        let pose = motion.pose();
        if pose.open < 0.20 {
            return None;
        }
        let active = motion.faces.last()?;
        if self
            .seekable_progress_bar(&motion, active)
            .is_some_and(|bar| bar.contains(pos.0, pos.1, 0.0))
        {
            return Some(ControlId::Progress);
        }
        match motion.stage_goal()? {
            Stage::Minimized | Stage::Compact => {
                let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
                if lx >= -1.0 && lx <= pose.width + 1.0 && ly >= -1.0 && ly <= pose.height + 1.0 {
                    Some(ControlId::Shell)
                } else {
                    None
                }
            }
            Stage::Expanded => {
                if motion.expand_value() < 0.50 {
                    return None;
                }
                let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
                if lx < -1.0 || lx > pose.width + 1.0 || ly < -1.0 || ly > pose.height + 1.0 {
                    return None;
                }
                let live_min = Rect::square(
                    pose.width - MINIMIZE_BTN_PAD_RIGHT - MINIMIZE_BTN_SIZE,
                    MINIMIZE_BTN_Y,
                    MINIMIZE_BTN_SIZE,
                );
                if live_min.contains(lx, ly, 2.5) {
                    return Some(ControlId::Minimize);
                }
                let nav_y = nav_row_y(pose.height);
                if active.card.can_seek
                    && active.card.length_us.is_some_and(|l| l > 0)
                    && motion.expanded_controls_alpha() > 0.50
                    && nav_y - EXPANDED_HEADER_BOTTOM_Y >= karaoke::REEL_HEIGHT
                {
                    let reel = lyrics_reel_rect(pose.width, nav_y);
                    let hit = [ControlId::LyricPrev, ControlId::LyricHere, ControlId::LyricNext]
                        .into_iter()
                        .find(|&ctrl| {
                            let offset = lyric_offset(ctrl).unwrap_or(0) as f64;
                            karaoke::reel_row(reel, offset).contains(lx, ly, 0.0)
                                && lyric_target(&motion, &active.card, ctrl).is_some()
                        });
                    if hit.is_some() {
                        return hit;
                    }
                }
                let stepper_w_eff = active
                    .card
                    .metrics
                    .stepper_w
                    .map_or(0.0, |w| w * motion.stack_chrome_alpha());
                if active.card.is_stacked() && motion.stack_chrome_alpha() > 0.35 {
                    if let Some(stepper_w) = active.card.metrics.stepper_w {
                        let (_, track_prev_r, _, track_next_r) = track_switcher_rects(
                            pose.width,
                            pose.height,
                            stepper_w,
                            active.card.metrics.stepper_count_w,
                        );
                        if active.card.track_prev_enabled() && track_prev_r.contains(lx, ly, 2.0) {
                            return Some(ControlId::TrackPrev);
                        }
                        if active.card.track_next_enabled() && track_next_r.contains(lx, ly, 2.0) {
                            return Some(ControlId::TrackNext);
                        }
                    }
                }
                let (prev_r, play_r, cap_r, next_r) = nav_button_rects(
                    pose.width,
                    pose.height,
                    active.card.caption_track_badge.is_some(),
                    stepper_w_eff,
                );
                if active.card.can_go_previous && prev_r.contains(lx, ly, 2.5) {
                    return Some(ControlId::Prev);
                }
                if active.card.can_toggle_play && play_r.contains(lx, ly, 2.5) {
                    return Some(ControlId::PlayPause);
                }
                if cap_r.is_some_and(|r| r.contains(lx, ly, 2.5)) {
                    return Some(ControlId::Captions);
                }
                if active.card.can_go_next && next_r.contains(lx, ly, 2.5) {
                    return Some(ControlId::Next);
                }
                Some(ControlId::Shell)
            }
        }
    }

    fn seekable_progress_bar(
        &self,
        motion: &Motion<MediaCardView>,
        face: &Face<MediaCardView>,
    ) -> Option<Rect> {
        let card = &face.card;
        let m = &card.metrics;
        if !card.can_seek
            || card.length_us? == 0
            || !motion.is_open_goal()
            || motion.stage_goal() == Some(Stage::Minimized)
            || motion.right_content_alpha(m.pill_width, m.expanded_width)
                * motion.content_envelope_alpha()
                * face.opacity
                <= 0.005
        {
            return None;
        }
        let pose = motion.pose();
        let (w, h) = motion.unscaled_size();
        let (bar, _) = progress_row(motion, m, w);
        let cx = self.logical_center_x() + pose.x_offset;
        let cy = pose.top_y + pose.height * 0.5;
        let scale = self.eff_scale.get();
        Some(Rect {
            x: (cx + (bar.x - w * 0.5) * pose.pop_scale) * scale,
            y: (cy + (bar.y - h * 0.5) * pose.pop_scale) * scale - 9.0,
            w: bar.w * pose.pop_scale * scale,
            h: 18.0,
        })
    }

    fn drag_progress(&self, motion: &Motion<MediaCardView>, drag: &ProgressDrag) -> Option<f64> {
        let face = motion.faces.last()?;
        if face.card.track_key != drag.track_key {
            return None;
        }
        let bar = self.seekable_progress_bar(motion, face)?;
        Some(((drag.x - bar.x) / bar.w).clamp(0.0, 1.0))
    }

    fn activate_control(self: &Rc<Self>, ctrl: ControlId, is_touch: bool) {
        match ctrl {
            ControlId::Progress => {}
            ControlId::Minimize => (self.input)(Input::Minimize),
            ControlId::TrackPrev => (self.input)(Input::SelectPrevTrack),
            ControlId::TrackNext => (self.input)(Input::SelectNextTrack),
            ControlId::Prev => {
                self.motion
                    .borrow_mut()
                    .nudge_icon(3.2, self.flags.get().animate);
                (self.input)(Input::Command(MediaCommand::Previous));
            }
            ControlId::PlayPause => (self.input)(Input::Command(MediaCommand::PlayPause)),
            ControlId::Next => {
                self.motion
                    .borrow_mut()
                    .nudge_icon(-3.2, self.flags.get().animate);
                (self.input)(Input::Command(MediaCommand::Next));
            }
            ControlId::Captions => (self.input)(Input::CycleCaptions),
            ControlId::LyricPrev | ControlId::LyricHere | ControlId::LyricNext => {
                let animate = self.flags.get().animate;
                let (seek, lyric_moving) = {
                    let mut motion = self.motion.borrow_mut();
                    let row = motion
                        .faces
                        .last()
                        .and_then(|face| lyric_target(&motion, &face.card, ctrl));
                    let target = motion.faces.last_mut().and_then(|face| {
                        let card = &mut face.card;
                        if !card.can_seek {
                            return None;
                        }
                        let length = card.length_us.filter(|&l| l > 0)?;
                        let timeline = card.captions.as_ref()?.clone();
                        let now = Instant::now();
                        let row = row?;
                        let Row::Cue(cue) = *timeline.rows().get(row)? else {
                            return None;
                        };
                        let position_us = timeline.get(cue)?.start_us.min(length);
                        card.base_position_us = position_us;
                        card.position_anchor = now;
                        card.sync_live_clock(
                            now,
                            self.panel_width.get(),
                            self.dual_logical_width.get(),
                            &self.font_family.borrow(),
                        );
                        let progress = (position_us as f64 / length as f64).clamp(0.0, 1.0);
                        Some((
                            Input::Seek {
                                track_key: card.track_key.clone(),
                                position_us,
                            },
                            row,
                            progress,
                            card.target_layout(),
                        ))
                    });
                    if let Some((seek, row, progress, layout)) = target {
                        motion.end_browse(animate);
                        let layout_moving = motion.update_layout(layout, animate);
                        motion.update_progress_target(
                            Some(progress),
                            animate,
                            self.flags.get().high_contrast,
                        );
                        let moving =
                            motion.update_lyric_target(Some(row), animate) || layout_moving;
                        (Some(seek), moving || animate)
                    } else {
                        (None, false)
                    }
                };
                if let Some(seek) = seek {
                    (self.input)(seek);
                    self.notify_slot_if_changed();
                    let (hover_moving, hit) = if let Some(pos) = self.pointer_pos.get() {
                        let inside = self.pos_inside_pose(pos);
                        let hit = self.hit_control(pos);
                        self.sync_cursor(self.is_clickable(hit));
                        let moving = self.motion.borrow_mut().set_hovered(inside, hit, animate);
                        (moving, hit)
                    } else {
                        (false, None)
                    };
                    self.sync_accessible_description(hit);
                    self.sync_surface_and_redraw(lyric_moving || hover_moving);
                }
            }
            ControlId::Shell => {
                if is_touch || !self.pointer_inside.get() {
                    (self.input)(Input::ToggleExpand);
                }
            }
        }
    }

    fn set_pointer_inside(&self, inside: bool) {
        if self.pointer_inside.replace(inside) != inside {
            (self.input)(Input::Hover(inside));
        }
    }

    fn scroll_track_switcher(
        &self,
        position: (f64, f64),
        dx: f64,
        dy: f64,
        touchpad: bool,
    ) -> bool {
        if touchpad {
            return false;
        }
        let over_switcher = {
            let motion = self.motion.borrow();
            if motion.stage_goal() != Some(Stage::Expanded)
                || motion.expanded_controls_alpha() < 0.5
                || motion.stack_chrome_alpha() < 0.35
            {
                return false;
            }
            let Some(face) = motion.faces.last() else {
                return false;
            };
            let Some(stepper_w) = face.card.metrics.stepper_w else {
                return false;
            };
            let pose = motion.pose();
            let (lx, ly) = self.shell_local_coords(position, pose.x_offset, pose.width, pose.top_y);
            let (stepper_r, _, _, _) = track_switcher_rects(
                pose.width,
                pose.height,
                stepper_w,
                face.card.metrics.stepper_count_w,
            );
            stepper_r.contains(lx, ly, 3.0)
        };
        if !over_switcher {
            return false;
        }
        let delta = if dx.abs() >= dy.abs() { dx } else { dy };
        if delta > 0.25 {
            (self.input)(Input::SelectNextTrack);
            true
        } else if delta < -0.25 {
            (self.input)(Input::SelectPrevTrack);
            true
        } else {
            false
        }
    }

    /// The lyrics area of the open player in the island's own coordinates, when a position from
    /// an event is inside it.
    fn lyrics_under(&self, motion: &Motion<MediaCardView>, position: (f64, f64)) -> Option<Rect> {
        if motion.stage_goal() != Some(Stage::Expanded) || motion.expanded_controls_alpha() < 0.5 {
            return None;
        }
        let pose = motion.pose();
        let (width, height) = motion.unscaled_size();
        let (x, y) = self.shell_local_coords(position, pose.x_offset, pose.width, pose.top_y);
        let x = (x - pose.width * 0.5) / pose.pop_scale + width * 0.5;
        let y = (y - pose.height * 0.5) / pose.pop_scale + height * 0.5;
        let mut reel = lyrics_reel_rect(width, nav_row_y(height));
        reel.y += (1.0 - motion.expanded_controls_alpha()) * 5.0;
        reel.contains(x, y, 0.0).then_some(reel)
    }

    /// Scroll through timed lyrics by hand. They follow playback again once the sung line is back
    /// in the middle, or when the player closes.
    fn scroll_timed_lyrics(self: &Rc<Self>, position: (f64, f64), dy: f64, touchpad: bool) -> bool {
        let animate = self.flags.get().animate;
        let moved = {
            let mut motion = self.motion.borrow_mut();
            if self.lyrics_under(&motion, position).is_none() {
                return false;
            }
            let Some(rows) = motion.faces.last().and_then(|f| Some(f.card.captions.as_ref()?.rows().len())) else {
                return false;
            };
            let delta = if touchpad {
                // The text stays under the fingers. GTK counts touchpads in steps of ten pixels.
                dy * 10.0 / (karaoke::REEL_ROW_PITCH * self.eff_scale.get())
            } else if dy.abs() < 0.5 {
                // Part of a notch, from a wheel that turns freely.
                dy
            } else {
                // Compositors send between 1 and 1.5 for a notch.
                dy.signum() * (dy.abs() / 1.5).round().max(1.0)
            };
            motion.browse_lyrics(delta, rows, animate)
        };
        if let Some(pos) = self.pointer_pos.get() {
            // Another line may be under the pointer now.
            let (inside, hit) = (self.pos_inside_pose(pos), self.hit_control(pos));
            self.sync_cursor(self.is_clickable(hit));
            self.motion.borrow_mut().set_hovered(inside, hit, animate);
            self.sync_accessible_description(hit);
        }
        if animate {
            self.sync_surface_and_redraw(true);
        } else if moved {
            self.queue_island_draw();
        }
        true
    }

    fn scroll_plain_lyrics(&self, position: (f64, f64), delta: f64) -> bool {
        let motion = self.motion.borrow();
        let Some(reel) = self.lyrics_under(&motion, position) else {
            return false;
        };
        let Some(lyrics) = motion
            .faces
            .last()
            .and_then(|face| face.card.plain_lyrics.as_ref())
        else {
            return false;
        };
        if lyrics.scroll(&self.font_family.borrow(), reel, delta) {
            self.queue_island_draw();
        }
        true
    }

    fn connect_events(self: &Rc<Self>, screen: &gdk::Screen) {
        let weak = Rc::downgrade(self);
        screen.connect_monitors_changed(move |_| {
            if let Some(island) = weak.upgrade() {
                island.last_input_shape.set(None);
                island.update_surface_metrics();
                island.canvas.queue_draw();
            }
        });

        let weak = Rc::downgrade(self);
        screen.connect_size_changed(move |_| {
            if let Some(island) = weak.upgrade() {
                island.last_input_shape.set(None);
                island.update_surface_metrics();
                island.canvas.queue_draw();
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_map(move |win| {
            let Some(island) = weak.upgrade() else {
                return;
            };
            island.last_input_shape.set(None);
            if island.flags.get().blur_enabled {
                let mut slot = island.blur.borrow_mut();
                if slot.is_none() {
                    *slot = Some(Blur::attach(win));
                }
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_unmap(move |_| {
            let Some(island) = weak.upgrade() else {
                return;
            };
            island.blur.borrow_mut().take();
            island.last_input_shape.set(None);
            island.pointer_pos.set(None);
            island.progress_drag.borrow_mut().take();
            island.set_pointer_inside(false);
            island.sync_cursor(false);
            let mut motion = island.motion.borrow_mut();
            let _ = motion.set_pressed(None, false);
            let _ = motion.set_hovered(false, None, false);
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_enter_notify_event(move |_, event| {
            // Gate hover motion to non-touch pointers (`pointer: fine` equivalent).
            if event
                .source_device()
                .is_some_and(|d| d.source() == gdk::InputSource::Touchscreen)
            {
                return glib::Propagation::Proceed;
            }
            if let Some(island) = weak.upgrade() {
                if island.progress_drag.borrow().is_some() {
                    return glib::Propagation::Proceed;
                }
                let pos = event.position();
                island.pointer_pos.set(Some(pos));
                let inside = island.pos_inside_pose(pos);
                island.set_pointer_inside(inside);
                let hit = island.hit_control(pos);
                island.sync_cursor(island.is_clickable(hit));
                island.sync_accessible_description(hit);
                let animate = island.flags.get().animate;
                let moving = island.motion.borrow_mut().set_hovered(inside, hit, animate);
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_motion_notify_event(move |_, event| {
            let Some(island) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if let Some(drag) = island.progress_drag.borrow_mut().as_mut() {
                if drag.device == event.source_device().or_else(|| event.device()) {
                    drag.x = event.position().0;
                    island.queue_island_draw();
                }
                return glib::Propagation::Stop;
            }
            if event
                .source_device()
                .is_some_and(|d| d.source() == gdk::InputSource::Touchscreen)
            {
                return glib::Propagation::Proceed;
            }
            let pos = event.position();
            island.pointer_pos.set(Some(pos));
            let inside = island.pos_inside_pose(pos);
            island.set_pointer_inside(inside);
            let hit = island.hit_control(pos);
            island.sync_cursor(island.is_clickable(hit));
            let animate = island.flags.get().animate;
            let (moving, hovered_changed) = {
                let mut motion = island.motion.borrow_mut();
                let prev = motion.hovered_control();
                let moving = motion.set_hovered(inside, hit, animate);
                (moving, prev != hit)
            };
            if hovered_changed {
                island.sync_accessible_description(hit);
            }
            if moving {
                island.sync_surface_and_redraw(true);
            } else if hovered_changed {
                island.queue_island_draw();
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_scroll_event(move |_, event| {
            let (dx, dy, touchpad) = match event.direction() {
                gdk::ScrollDirection::Up => (0.0, -1.0, false),
                gdk::ScrollDirection::Down => (0.0, 1.0, false),
                gdk::ScrollDirection::Left => (-1.0, 0.0, false),
                gdk::ScrollDirection::Right => (1.0, 0.0, false),
                gdk::ScrollDirection::Smooth => {
                    let (dx, dy) = event.delta();
                    let tp = event
                        .source_device()
                        .is_some_and(|d| d.source() == gdk::InputSource::Touchpad);
                    (dx, dy, tp)
                }
                _ => (0.0, 0.0, false),
            };
            if let Some(island) = weak.upgrade() {
                if (dx != 0.0 || dy != 0.0)
                    && island.scroll_track_switcher(event.position(), dx, dy, touchpad)
                {
                    return glib::Propagation::Stop;
                }
                if dy != 0.0
                    && (island.scroll_timed_lyrics(event.position(), dy, touchpad)
                        || island.scroll_plain_lyrics(event.position(), dy))
                {
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_leave_notify_event(move |_, event| {
            if event.detail() == gdk::NotifyType::Inferior {
                return glib::Propagation::Proceed;
            }
            if let Some(island) = weak.upgrade() {
                if island.progress_drag.borrow().is_some() {
                    return glib::Propagation::Proceed;
                }
                island.pointer_pos.set(None);
                island.set_pointer_inside(false);
                island.sync_cursor(false);
                island.sync_accessible_description(None);
                let animate = island.flags.get().animate;
                let mut motion = island.motion.borrow_mut();
                let released = motion.set_pressed(None, animate);
                let moving = motion.set_hovered(false, None, animate) || released;
                drop(motion);
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_button_press_event(move |_, event| {
            if event.event_type() != gdk::EventType::ButtonPress || event.button() != 1 {
                return glib::Propagation::Stop;
            }
            if let Some(island) = weak.upgrade() {
                if island.progress_drag.borrow().is_some() {
                    return glib::Propagation::Stop;
                }
                let pos = event.position();
                island.pointer_pos.set(Some(pos));
                let inside = island.pos_inside_pose(pos);
                let hit = island.hit_control(pos);
                if hit == Some(ControlId::Progress) {
                    let mut motion = island.motion.borrow_mut();
                    if let Some(face) = motion.faces.last() {
                        // GDK's implicit button grab keeps delivering motion and release
                        // to the canvas when the pointer leaves the island.
                        island.progress_drag.replace(Some(ProgressDrag {
                            track_key: face.card.track_key.clone(),
                            device: event.source_device().or_else(|| event.device()),
                            x: pos.0,
                        }));
                        motion.set_pressed(None, island.flags.get().animate);
                    }
                    drop(motion);
                    island.sync_cursor(true);
                    island.sync_accessible_description(Some(ControlId::Progress));
                    island.queue_island_draw();
                    return glib::Propagation::Stop;
                }
                let animate = island.flags.get().animate;
                let moving = {
                    let mut motion = island.motion.borrow_mut();
                    let hovered = motion.set_hovered(inside, hit, animate);
                    motion.set_pressed(hit, animate) || hovered
                };
                island.queue_island_draw();
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_button_release_event(move |_, event| {
            if event.button() != 1 {
                return glib::Propagation::Stop;
            }
            if let Some(island) = weak.upgrade() {
                let pos = event.position();
                let is_touch = event
                    .source_device()
                    .is_some_and(|d| d.source() == gdk::InputSource::Touchscreen);
                if island.progress_drag.borrow().as_ref().is_some_and(|drag| {
                    drag.device != event.source_device().or_else(|| event.device())
                }) {
                    return glib::Propagation::Stop;
                }
                let drag = island.progress_drag.borrow_mut().take();
                if let Some(mut drag) = drag {
                    drag.x = pos.0;
                    let seek = {
                        let mut motion = island.motion.borrow_mut();
                        island.drag_progress(&motion, &drag).and_then(|progress| {
                            let card = &mut motion.faces.last_mut()?.card;
                            let position_us = progress_position(progress, card.length_us?);
                            let now = Instant::now();
                            card.base_position_us = position_us;
                            card.position_anchor = now;
                            card.sync_live_clock(
                                now,
                                island.panel_width.get(),
                                island.dual_logical_width.get(),
                                &island.font_family.borrow(),
                            );
                            let live_row = card.lyric_row(position_us);
                            let layout = card.target_layout();
                            let _ = motion.update_layout(layout, island.flags.get().animate);
                            motion.drop_progress(progress);
                            motion.end_browse(false);
                            motion.snap_lyric_scroll(live_row, 0.0);
                            Some(Input::Seek {
                                track_key: drag.track_key,
                                position_us,
                            })
                        })
                    };
                    if let Some(seek) = seek {
                        (island.input)(seek);
                        island.notify_slot_if_changed();
                    }
                    island.finish_progress_drag((!is_touch).then_some(pos));
                    return glib::Propagation::Stop;
                }
                island.pointer_pos.set(Some(pos));
                let hit = island.hit_control(pos);
                let animate = island.flags.get().animate;
                let was_pressed = island.motion.borrow_mut().take_pressed(animate);
                if animate {
                    island.sync_surface_and_redraw(true);
                } else {
                    island.queue_island_draw();
                }
                if let Some(ctrl) = was_pressed {
                    if Some(ctrl) == hit {
                        island.activate_control(ctrl, is_touch);
                    }
                }
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_grab_broken_event(move |_, _| {
            if let Some(island) = weak.upgrade() {
                let drag = island.progress_drag.borrow_mut().take();
                if drag.is_some() {
                    island.finish_progress_drag(None);
                }
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_draw(move |canvas, cr| {
            if let Some(island) = weak.upgrade() {
                island.draw(canvas, cr);
            }
            glib::Propagation::Stop
        });

        self.window.connect_delete_event(|_, _| {
            gtk::main_quit();
            glib::Propagation::Stop
        });
    }

    fn finish_progress_drag(self: &Rc<Self>, pointer: Option<(f64, f64)>) {
        self.pointer_pos.set(pointer);
        let inside = pointer.is_some_and(|pos| self.pos_inside_pose(pos));
        self.set_pointer_inside(inside);
        let hit = pointer.and_then(|pos| self.hit_control(pos));
        self.sync_cursor(self.is_clickable(hit));
        let animate = self.flags.get().animate;
        self.motion.borrow_mut().set_hovered(inside, hit, animate);
        self.sync_accessible_description(hit);
        self.sync_surface_and_redraw(animate);
    }

    fn draw(&self, canvas: &gtk::DrawingArea, cr: &Context) {
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        let _ = cr.paint();
        cr.set_operator(cairo::Operator::Over);

        let flags = self.flags.get();
        let blur_wanted = flags.blur_enabled;
        let mut blur_slot = self.blur.borrow_mut();
        match (blur_wanted, blur_slot.as_ref()) {
            (false, Some(Some(_))) | (true, Some(None)) => {
                *blur_slot = None;
            }
            _ => {}
        }
        let effect = blur_slot
            .get_or_insert_with(|| {
                if blur_wanted {
                    Blur::attach(&self.window)
                } else {
                    None
                }
            })
            .as_mut();
        let blur_available = effect.as_deref().is_some_and(Blur::available);

        let motion = self.motion.borrow();
        let drag = self.progress_drag.borrow();
        let scrub = drag
            .as_ref()
            .and_then(|drag| self.drag_progress(&motion, drag));
        let pose = motion.pose();
        let surface_w = canvas.allocated_width().max(1);
        let scale = self.eff_scale.get();

        if let Some(effect) = effect {
            if flags.blur_enabled && pose.open > 0.02 && motion.lift() > 0.0 {
                let shape = motion.lens_shape(f64::from(surface_w) / scale * 0.5);
                effect.update_with_scratch(|scratch| {
                    shape.region_rows(scale, surface_w, |rect| scratch.push_rect(rect));
                });
            } else if let Some((cx, cy, w, h, r)) = flags
                .blur_enabled
                .then(|| pose.blur_rect_params(surface_w, scale))
                .flatten()
            {
                effect.update_clamped_rounded_rect(cx, cy, w, h, r, surface_w);
            } else {
                effect.clear();
            }
        }
        let alloc_h = canvas.allocated_height().max(1);
        let drawn_rect = Self::shell_widget_rect(&motion, surface_w, alloc_h, scale);
        LAST_DRAWN_RECTS.with(|cell| {
            cell.borrow_mut().insert(canvas.as_ptr() as usize, drawn_rect);
        });

        if pose.open <= 0.002 {
            return;
        }

        let _raster_guard = RasterScaleGuard::new(scale);
        let palette = self.palette.get();
        let material = Material {
            translucency: flags.translucency,
            compositor_blur: blur_available,
            high_contrast: flags.high_contrast,
        };
        let font = self.font_family.borrow();
        let frame = Frame {
            motion: &motion,
            now: Instant::now(),
            animate: flags.animate,
            scrub,
            palette: &palette,
            material,
            font: &font,
        };
        let _ = (|| -> Result<(), cairo::Error> {
            cr.save()?;
            configure_crisp_context(cr);
            cr.scale(scale, scale);
            frame.paint(cr, (f64::from(surface_w) / scale) * 0.5)?;
            cr.restore()
        })();
    }
}

/// What one frame of the island shows, and how it looks.
struct Frame<'a> {
    motion: &'a Motion<MediaCardView>,
    now: Instant,
    animate: bool,
    /// Progress while the pointer holds the progress bar, whose ribbons then stand still.
    scrub: Option<f64>,
    palette: &'a Palette,
    material: Material,
    font: &'a str,
}

impl Frame<'_> {
    /// Paint the shell and everything in it. `cr` works in logical units.
    fn paint(&self, cr: &Context, screen_center_x: f64) -> Result<(), cairo::Error> {
        let motion = self.motion;
        let pose = motion.pose();
        if motion.lift() == 0.0 {
            pose.draw_shell(cr, screen_center_x, self.palette, self.material, motion.hover_blend())?;
            let center_x = screen_center_x + pose.x_offset;
            cr.save()?;
            clip_inside(cr, center_x, pose.top_y, pose.width, pose.height, pose.radius);
            self.paint_content(cr, center_x, pose.top_y, pose.width, pose.height)?;
            return cr.restore();
        }
        let shape = motion.lens_shape(screen_center_x);
        let (rim, rim_alpha, rim_width) =
            shell_rim(self.palette, self.material, motion.hover_blend());
        let glass = Glass {
            fill: self.palette.ring_fill(),
            fill_alpha: self.material.panel_opacity(),
            rim,
            rim_alpha,
            rim_width,
            rim_offset: -0.5,
            shadow: self.palette.shadow,
            shadow_steps: SHADOW_STEPS.map(|(at, weight)| (at, 2.8, 0.13 * weight)),
            lift: motion.lift(),
            opacity: smoothstep(0.0, 0.34, pose.open),
            gloss: 0.0,
            bottom_fade: motion.bottom_fade(),
        };
        lens::shell(cr, &shape, &glass, |cr| {
            configure_crisp_context(cr);
            let top = shape.cy - shape.height * 0.5;
            // The glass trims its own content. Under a rounded clip Cairo places letters by a
            // slightly different rule, so this keeps them where they will rest.
            clip_inside(cr, shape.cx, top, shape.width, shape.height, pose.radius);
            self.paint_content(cr, shape.cx, top, shape.width, shape.height)
        })
    }

    /// Everything inside a shell whose outline is given in logical units.
    fn paint_content(
        &self,
        cr: &Context,
        center_x: f64,
        top: f64,
        width: f64,
        height: f64,
    ) -> Result<(), cairo::Error> {
        let motion = self.motion;
        let env_alpha = motion.content_envelope_alpha();
        let Some(primary) = motion.faces.last().filter(|_| env_alpha > 0.004) else {
            return Ok(());
        };
        let pop = motion.pose().pop_scale.max(0.05);
        let middle = top + height * 0.5;
        if (pop - 1.0).abs() > 1e-4 {
            cr.translate(center_x, middle);
            cr.scale(pop, pop);
            cr.translate(-center_x, -middle);
        }
        let (width, height) = (width / pop, height / pop);
        // Compact content stays centred while the pill's height breathes. An open player lays its
        // content out from the top, and its buttons ride along with the lower edge.
        let compact = 1.0 - smoothstep(0.0, 0.2, motion.expand_blend());
        let top = middle - height * 0.5 + (height - motion.content_height()) * 0.5 * compact;
        let last = motion.faces.len() - 1;
        for (index, face) in motion.faces.iter().enumerate() {
            let alpha = env_alpha * face.opacity;
            if alpha <= 0.005 {
                continue;
            }
            draw_media_face(
                cr,
                face,
                index == last,
                center_x,
                top,
                width,
                height,
                self.now,
                self.animate,
                self.scrub.filter(|_| index == last),
                motion,
                self.palette,
                self.material,
                self.font,
                alpha,
            )?;
        }
        draw_persistent_chrome(
            cr,
            &primary.card,
            center_x,
            top,
            width,
            height,
            self.animate,
            motion,
            self.palette,
            self.material,
            self.font,
            env_alpha,
        )
    }
}

/// Clip to the inside of the shell's hairline.
fn clip_inside(cr: &Context, center_x: f64, top: f64, width: f64, height: f64, radius: f64) {
    rounded_rect(
        cr,
        center_x - width * 0.5 + 1.0,
        top + 1.0,
        (width - 2.0).max(1.0),
        (height - 2.0).max(1.0),
        (radius - 1.0).max(0.0),
    );
    cr.clip();
}

impl Drop for Island {
    fn drop(&mut self) {
        self.clear_drawn_rect();
    }
}

fn normalized_font_family(font: &str) -> String {
    let trimmed = font.trim();
    if trimmed.is_empty() {
        String::from("Sans")
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn configure_crisp_context(cr: &Context) {
    cr.set_antialias(cairo::Antialias::Best);
    thread_local! {
        static FONT_OPTS: Option<cairo::FontOptions> = cairo::FontOptions::new().ok().map(|mut opts| {
            opts.set_antialias(cairo::Antialias::Gray);
            opts.set_hint_style(cairo::HintStyle::Slight);
            opts.set_hint_metrics(cairo::HintMetrics::On);
            opts
        });
    }
    FONT_OPTS.with(|opts| {
        if let Some(opts) = opts {
            cr.set_font_options(opts);
        }
    });
}

pub(super) fn surface_device_scale(cr: &Context) -> (f64, f64) {
    let (sx, sy) = cr.target().device_scale();
    (
        if sx.is_finite() && sx > 0.0 { sx } else { 1.0 },
        if sy.is_finite() && sy > 0.0 { sy } else { 1.0 },
    )
}

thread_local! {
    static RASTER_LOGICAL_SCALE: Cell<Option<f64>> = const { Cell::new(None) };
}

struct RasterScaleGuard(Option<f64>);

impl RasterScaleGuard {
    fn new(logical_scale: f64) -> Self {
        let valid = logical_scale.is_finite() && logical_scale > 0.0;
        let prev = RASTER_LOGICAL_SCALE.with(|cell| {
            let old = cell.get();
            cell.set(valid.then_some(logical_scale));
            old
        });
        Self(prev)
    }
}

impl Drop for RasterScaleGuard {
    fn drop(&mut self) {
        RASTER_LOGICAL_SCALE.with(|cell| cell.set(self.0));
    }
}

pub(super) fn raster_device_scale(cr: &Context) -> (f64, f64) {
    let (dev_sx, dev_sy) = surface_device_scale(cr);
    if let Some(s) = RASTER_LOGICAL_SCALE.with(|cell| cell.get()) {
        return (dev_sx * s, dev_sy * s);
    }
    let mat = cr.matrix();
    let ctm_sx = mat.xx().hypot(mat.yx());
    let ctm_sy = mat.xy().hypot(mat.yy());
    (
        if ctm_sx.is_finite() && ctm_sx > 0.01 {
            dev_sx * ctm_sx
        } else {
            dev_sx
        },
        if ctm_sy.is_finite() && ctm_sy > 0.01 {
            dev_sy * ctm_sy
        } else {
            dev_sy
        },
    )
}

fn paint_surface(
    cr: &Context,
    surface: &ImageSurface,
    x: f64,
    y: f64,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 {
        return Ok(());
    }
    let mat = cr.matrix();
    let (src_sx, src_sy) = surface.device_scale();
    let (dst_sx, dst_sy) = surface_device_scale(cr);
    let axis_aligned =
        mat.xy().abs() < 1e-6 && mat.yx().abs() < 1e-6 && mat.xx() > 0.0 && mat.yy() > 0.0;
    let unit_device_ratio = axis_aligned
        && (mat.xx() * dst_sx - src_sx).abs() < 1e-3
        && (mat.yy() * dst_sy - src_sy).abs() < 1e-3;
    if unit_device_ratio {
        let dev_x = (mat.xx() * x + mat.x0()) * dst_sx;
        let dev_y = (mat.yy() * y + mat.y0()) * dst_sy;
        let snapped_x = (dev_x.round() / dst_sx - mat.x0()) / mat.xx();
        let snapped_y = (dev_y.round() / dst_sy - mat.y0()) / mat.yy();
        cr.set_source_surface(surface, snapped_x, snapped_y)?;
        cr.source().set_filter(cairo::Filter::Nearest);
    } else {
        cr.set_source_surface(surface, x, y)?;
        let eff_x = mat.xx().hypot(mat.yx()) * dst_sx / src_sx.max(1e-6);
        let eff_y = mat.xy().hypot(mat.yy()) * dst_sy / src_sy.max(1e-6);
        let filter = if eff_x < 0.99 || eff_y < 0.99 {
            cairo::Filter::Best
        } else {
            cairo::Filter::Good
        };
        cr.source().set_filter(filter);
    }
    if alpha >= 0.996 {
        cr.paint()
    } else {
        cr.paint_with_alpha(alpha)
    }
}

pub(super) fn rgb_bits((r, g, b): Rgb) -> [u64; 3] {
    [r.to_bits(), g.to_bits(), b.to_bits()]
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum TextAlign {
    Left,
    Center,
    Right,
}

struct TextCacheEntry {
    font_family: String,
    text: String,
    size_bits: u64,
    semibold: bool,
    width_px: i32,
    align: TextAlign,
    ellipsize: bool,
    fg: [u64; 3],
    shadow: [u64; 3],
    sx: u64,
    sy: u64,
    value: Option<CachedText>,
}

#[derive(Clone)]
struct CachedText {
    surface: ImageSurface,
    origin_x: f64,
    origin_y: f64,
    logical_h: i32,
}

struct MeasureCardCacheEntry {
    title: String,
    timer_text: String,
    counter_label: Option<String>,
    full_verse_text: Option<String>,
    length_us: Option<u64>,
    stack_pos: (usize, usize),
    has_captions: bool,
    has_plain_lyrics: bool,
    has_caption_badge: bool,
    panel_width_bits: u64,
    max_verse_width_bits: u64,
    font_family: String,
    metrics: MediaMetrics,
}

thread_local! {
    static LAST_DRAWN_RECTS: RefCell<HashMap<usize, Option<(i32, i32, i32, i32)>>> =
        RefCell::new(HashMap::new());
    static TEXT_CACHE: RefCell<HashMap<u64, Vec<TextCacheEntry>>> =
        RefCell::new(HashMap::with_capacity(64));
    static TEXT_CACHE_LEN: Cell<usize> = const { Cell::new(0) };
    static MEASURE_CARD_CACHE: RefCell<HashMap<u64, Vec<MeasureCardCacheEntry>>> =
        RefCell::new(HashMap::with_capacity(16));
    static MEASURE_CARD_CACHE_LEN: Cell<usize> = const { Cell::new(0) };
}

fn clear_text_cache() {
    TEXT_CACHE.with(|cache| cache.borrow_mut().clear());
    TEXT_CACHE_LEN.with(|len| len.set(0));
    MEASURE_CARD_CACHE.with(|cache| cache.borrow_mut().clear());
    MEASURE_CARD_CACHE_LEN.with(|len| len.set(0));
    karaoke::clear_cache();
}

fn trim_text_cache(max_buckets: usize) {
    TEXT_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() > max_buckets {
            map.clear();
            TEXT_CACHE_LEN.with(|len| len.set(0));
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn text_cache_hash(
    font_family: &str,
    text: &str,
    size_bits: u64,
    semibold: bool,
    width_px: i32,
    align: TextAlign,
    ellipsize: bool,
    fg: [u64; 3],
    shadow: [u64; 3],
    sx: u64,
    sy: u64,
) -> u64 {
    let mut h = DefaultHasher::new();
    font_family.hash(&mut h);
    text.hash(&mut h);
    size_bits.hash(&mut h);
    semibold.hash(&mut h);
    width_px.hash(&mut h);
    align.hash(&mut h);
    ellipsize.hash(&mut h);
    fg.hash(&mut h);
    shadow.hash(&mut h);
    sx.hash(&mut h);
    sy.hash(&mut h);
    h.finish()
}

fn subtle_shadow_weight(fg: Rgb, shadow: Rgb, base: f64) -> f64 {
    let lum = |(r, g, b): Rgb| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if lum(shadow) > lum(fg) {
        base * 0.28
    } else {
        base
    }
}

#[allow(clippy::too_many_arguments)]
fn cached_single_line(
    cr: &Context,
    font_family: &str,
    size: f64,
    semibold: bool,
    text: &str,
    width: f64,
    align: TextAlign,
    ellipsize: bool,
    fg: Rgb,
    shadow: Rgb,
) -> Result<Option<CachedText>, cairo::Error> {
    if text.is_empty() || width <= 1.0 {
        return Ok(None);
    }
    let width_px = width.ceil().max(1.0) as i32;
    let (sx, sy) = raster_device_scale(cr);
    let size_bits = size.to_bits();
    let fg_bits = rgb_bits(fg);
    let shadow_bits = rgb_bits(shadow);
    let sx_bits = sx.to_bits();
    let sy_bits = sy.to_bits();
    let hash = text_cache_hash(
        font_family,
        text,
        size_bits,
        semibold,
        width_px,
        align,
        ellipsize,
        fg_bits,
        shadow_bits,
        sx_bits,
        sy_bits,
    );
    TEXT_CACHE.with(|cache| {
        if let Some(entries) = cache.borrow().get(&hash) {
            for entry in entries {
                if entry.size_bits == size_bits
                    && entry.semibold == semibold
                    && entry.width_px == width_px
                    && entry.align == align
                    && entry.ellipsize == ellipsize
                    && entry.fg == fg_bits
                    && entry.shadow == shadow_bits
                    && entry.sx == sx_bits
                    && entry.sy == sy_bits
                    && entry.font_family == font_family
                    && entry.text == text
                {
                    return Ok(entry.value.clone());
                }
            }
        }
        let built = with_measure_context(|mcr| -> Result<Option<CachedText>, cairo::Error> {
            let weight = if semibold {
                Weight::Semibold
            } else {
                Weight::Medium
            };
            let layout = make_layout(mcr, font_family, size, weight, text);
            layout.set_width(width_px * SCALE);
            layout.set_single_paragraph_mode(true);
            if ellipsize {
                layout.set_ellipsize(EllipsizeMode::End);
            }
            layout.set_alignment(match align {
                TextAlign::Left => Alignment::Left,
                TextAlign::Center => Alignment::Center,
                TextAlign::Right => Alignment::Right,
            });

            let (ink, logical) = layout.pixel_extents();
            let x0 = ink.x().min(logical.x()) - 2;
            let y0 = ink.y().min(logical.y()) - 2;
            let x1 = (ink.x() + ink.width()).max(logical.x() + logical.width()) + 2;
            let y1 = (ink.y() + ink.height() + 1).max(logical.y() + logical.height() + 1) + 2;
            let lw = x1 - x0;
            let lh = y1 - y0;
            if lw <= 0 || lh <= 0 {
                return Ok(None);
            }
            let surf = ImageSurface::create(
                Format::ARgb32,
                (f64::from(lw) * sx).ceil() as i32 + 1,
                (f64::from(lh) * sy).ceil() as i32 + 1,
            )?;
            surf.set_device_scale(sx, sy);
            let draw_x = (f64::from(-x0) * sx).round() / sx;
            let draw_y = (f64::from(-y0) * sy).round() / sy;
            let eff_shadow = subtle_shadow_weight(fg, shadow, 0.72);
            {
                let ctx = Context::new(&surf)?;
                configure_crisp_context(&ctx);
                pangocairo::functions::update_layout(&ctx, &layout);
                if eff_shadow > 0.01 {
                    ctx.move_to(draw_x, draw_y + 1.0);
                    color(&ctx, shadow, eff_shadow);
                    pangocairo::functions::show_layout(&ctx, &layout);
                }
                ctx.move_to(draw_x, draw_y);
                color(&ctx, fg, 1.0);
                pangocairo::functions::show_layout(&ctx, &layout);
            }
            Ok(Some(CachedText {
                surface: surf,
                origin_x: -draw_x,
                origin_y: -draw_y,
                logical_h: logical.height(),
            }))
        })?;
        let mut map = cache.borrow_mut();
        TEXT_CACHE_LEN.with(|len| {
            let cur = len.get();
            if cur >= 192 {
                map.clear();
                len.set(1);
            } else {
                len.set(cur + 1);
            }
        });
        map.entry(hash).or_default().push(TextCacheEntry {
            font_family: font_family.to_owned(),
            text: text.to_owned(),
            size_bits,
            semibold,
            width_px,
            align,
            ellipsize,
            fg: fg_bits,
            shadow: shadow_bits,
            sx: sx_bits,
            sy: sy_bits,
            value: built.clone(),
        });
        Ok(built)
    })
}

fn with_default_text_attrs(f: impl FnOnce(&AttrList)) {
    thread_local! {
        static ATTRS: AttrList = {
            let attrs = AttrList::new();
            // Enforce tabular-nums (`tnum=1`) so ticking timestamps (`0:50/1:30`) never jitter width.
            attrs.insert(AttrFontFeatures::new("tnum=1"));
            attrs
        };
    }
    ATTRS.with(|attrs| f(attrs));
}

fn make_layout(
    cr: &Context,
    font_family: &str,
    size: f64,
    weight: Weight,
    text: &str,
) -> PangoLayout {
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = FontDescription::new();
    desc.set_family(font_family);
    desc.set_weight(weight);
    desc.set_absolute_size(size * f64::from(SCALE));
    layout.set_font_description(Some(&desc));
    with_default_text_attrs(|attrs| layout.set_attributes(Some(attrs)));
    layout.set_text(text);
    layout
}

fn with_measure_context<R>(f: impl FnOnce(&Context) -> R) -> R {
    thread_local! {
        static CTX: RefCell<Option<Context>> = const { RefCell::new(None) };
    }
    CTX.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let cr = borrow.get_or_insert_with(|| {
            let surf = ImageSurface::create(Format::ARgb32, 1, 1).expect("1x1 measure surface");
            let c = Context::new(&surf).expect("1x1 measure context");
            configure_crisp_context(&c);
            c
        });
        f(cr)
    })
}

fn timer_width_template(timer: &str) -> String {
    timer
        .chars()
        .map(|c| if c.is_ascii_digit() { '8' } else { c })
        .collect()
}

fn nav_row_y(shell_h: f64) -> f64 {
    (shell_h - NAV_BOTTOM_PAD - NAV_BTN_H).max(NAV_ROW_Y)
}

fn track_switcher_rects(
    shell_w: f64,
    shell_h: f64,
    stepper_w: f64,
    count_w: f64,
) -> (Rect, Rect, Rect, Rect) {
    let y = nav_row_y(shell_h);
    let stepper_x = (shell_w - STEPPER_PAD_RIGHT - stepper_w).max(14.0);
    let stepper = Rect {
        x: stepper_x,
        y,
        w: stepper_w,
        h: NAV_BTN_H,
    };
    let prev = Rect::square(stepper_x + 2.0, y + 2.0, STEPPER_ARROW_SIZE);
    let counter = Rect {
        x: prev.x + STEPPER_ARROW_SIZE,
        y,
        w: count_w,
        h: NAV_BTN_H,
    };
    let next = Rect::square(counter.x + count_w, y + 2.0, STEPPER_ARROW_SIZE);
    (stepper, prev, counter, next)
}

fn nav_button_rects(
    shell_w: f64,
    shell_h: f64,
    has_captions_btn: bool,
    stepper_w: f64,
) -> (Rect, Rect, Option<Rect>, Rect) {
    let group_w = if has_captions_btn {
        NAV_GROUP_W + NAV_CAPTION_W + NAV_GAP
    } else {
        NAV_GROUP_W
    };
    let centered_gx = (shell_w - group_w) * 0.5;
    let gx = if stepper_w > 0.5 {
        let max_gx = (shell_w - STEPPER_PAD_RIGHT - stepper_w - 10.0 - group_w).max(14.0);
        centered_gx.min(max_gx)
    } else {
        centered_gx
    };
    let y = nav_row_y(shell_h);
    let prev = Rect {
        x: gx,
        y,
        w: NAV_SIDE_W,
        h: NAV_BTN_H,
    };
    let play_pause = Rect {
        x: prev.x + prev.w + NAV_GAP,
        y,
        w: NAV_CENTER_W,
        h: NAV_BTN_H,
    };
    let (captions, next_x) = if has_captions_btn {
        let cap = Rect {
            x: play_pause.x + play_pause.w + NAV_GAP,
            y,
            w: NAV_CAPTION_W,
            h: NAV_BTN_H,
        };
        (Some(cap), cap.x + cap.w + NAV_GAP)
    } else {
        (None, play_pause.x + play_pause.w + NAV_GAP)
    };
    let next = Rect {
        x: next_x,
        y,
        w: NAV_SIDE_W,
        h: NAV_BTN_H,
    };
    (prev, play_pause, captions, next)
}

fn lyrics_reel_rect(shell_w: f64, nav_y: f64) -> Rect {
    let gap_h = (nav_y - EXPANDED_HEADER_BOTTOM_Y).max(0.0);
    let h = karaoke::REEL_HEIGHT.min((gap_h - 6.0).max(0.0));
    let y = EXPANDED_HEADER_BOTTOM_Y + (gap_h - h) * 0.5;
    Rect {
        x: LYRICS_REEL_SIDE_PAD,
        y,
        w: (shell_w - LYRICS_REEL_SIDE_PAD * 2.0).max(48.0),
        h,
    }
}

/// Rows from the middle at which a lyric control sits.
fn lyric_offset(ctrl: ControlId) -> Option<isize> {
    match ctrl {
        ControlId::LyricPrev => Some(-1),
        ControlId::LyricHere => Some(0),
        ControlId::LyricNext => Some(1),
        _ => None,
    }
}

/// The row a lyric control jumps to. A pause has nothing to jump to, and the line in the middle
/// only does while the reader has scrolled to it.
fn lyric_target(motion: &Motion<MediaCardView>, card: &MediaCardView, ctrl: ControlId) -> Option<usize> {
    let offset = lyric_offset(ctrl)?;
    let timeline = card.captions.as_ref()?;
    let browsed = motion.browsed_row();
    if offset == 0 && browsed.is_none() {
        return None;
    }
    let middle = match browsed {
        Some(row) => row,
        None => card.lyric_row(card.position_us(Instant::now()))?,
    };
    let row = middle.checked_add_signed(offset)?;
    matches!(timeline.rows().get(row), Some(Row::Cue(_))).then_some(row)
}

/// Whether new lyrics are the old ones, perhaps with more lines, as in a live stream.
fn continues(before: &Rc<Timeline>, after: Option<&Timeline>) -> bool {
    after.is_some_and(|after| {
        std::ptr::eq(Rc::as_ptr(before), after)
            || (after.len() >= before.len()
                && before.get(0).map(|c| (c.start_us, &c.text)) == after.get(0).map(|c| (c.start_us, &c.text)))
    })
}

fn default_media_metrics() -> MediaMetrics {
    MediaMetrics {
        pill_width: MIN_PILL_WIDTH,
        expanded_width: MIN_EXPANDED_WIDTH,
        expanded_height: EXPANDED_HEIGHT,
        compact_right_w: 150.0,
        expanded_title_w: 174.0,
        compact_timer_w: 54.0,
        expanded_timer_w: 64.0,
        compact_badge_w: None,
        stepper_w: None,
        stepper_count_w: 28.0,
    }
}

fn measure_media_card(
    card: &MediaCardView,
    panel_width: f64,
    max_verse_width: f64,
    font_family: &str,
) -> MediaMetrics {
    let counter_label = card.counter_label();
    let full_verse_text = card
        .displayed_cue_index
        .and_then(|idx| card.captions.as_ref()?.get(idx))
        .filter(|cue| cue.spans.is_empty())
        .map(|cue| cue.text.as_str());
    let has_captions = card.captions.is_some();
    let has_plain_lyrics = card.plain_lyrics.is_some();
    let has_caption_badge = card.caption_track_badge.is_some();
    let panel_width_bits = panel_width.to_bits();
    let max_verse_width_bits = max_verse_width.to_bits();
    let hash = {
        let mut h = DefaultHasher::new();
        card.title.hash(&mut h);
        card.timer_text.hash(&mut h);
        counter_label.hash(&mut h);
        full_verse_text.hash(&mut h);
        card.length_us.hash(&mut h);
        card.stack_pos.hash(&mut h);
        has_captions.hash(&mut h);
        has_plain_lyrics.hash(&mut h);
        has_caption_badge.hash(&mut h);
        panel_width_bits.hash(&mut h);
        max_verse_width_bits.hash(&mut h);
        font_family.hash(&mut h);
        h.finish()
    };
    if let Some(hit) = MEASURE_CARD_CACHE.with(|cache| {
        cache.borrow().get(&hash).and_then(|entries| {
            entries.iter().find_map(|e| {
                (e.length_us == card.length_us
                    && e.stack_pos == card.stack_pos
                    && e.has_captions == has_captions
                    && e.has_plain_lyrics == has_plain_lyrics
                    && e.has_caption_badge == has_caption_badge
                    && e.panel_width_bits == panel_width_bits
                    && e.max_verse_width_bits == max_verse_width_bits
                    && e.title == card.title
                    && e.timer_text == card.timer_text
                    && e.counter_label == counter_label
                    && e.full_verse_text.as_deref() == full_verse_text
                    && e.font_family == font_family)
                    .then_some(e.metrics)
            })
        })
    }) {
        return hit;
    }

    let computed = with_measure_context(|cr| {
        let compact_title_layout = make_layout(
            cr,
            font_family,
            COMPACT_TITLE_SIZE,
            Weight::Semibold,
            &card.title,
        );
        compact_title_layout.set_single_paragraph_mode(true);
        let (compact_title_tw, _) = compact_title_layout.pixel_size();

        // Measure against both the live timer and its `'8'`-masked template so fonts without
        // OpenType `tnum` tables never truncate wider digits (`0:48/1:30`) or jitter the width of the progress bar.
        let masked_timer = if let Some(length) = card.length_us.filter(|&l| l > 0) {
            timer_width_template(&format_song_timer(length, Some(length)))
        } else {
            timer_width_template(&card.timer_text)
        };
        let measure_timer = |size: f64| -> i32 {
            let l_live = make_layout(cr, font_family, size, Weight::Semibold, &card.timer_text);
            l_live.set_single_paragraph_mode(true);
            let l_mask = make_layout(cr, font_family, size, Weight::Semibold, &masked_timer);
            l_mask.set_single_paragraph_mode(true);
            l_live.pixel_size().0.max(l_mask.pixel_size().0)
        };
        let compact_timer_w = f64::from(measure_timer(COMPACT_TIMER_SIZE) + 4).max(36.0);
        let expanded_timer_w = f64::from(measure_timer(EXPANDED_TIMER_SIZE) + 4).max(42.0);

        // Measure stacked soundtrack switcher (`1/2`, `2/4`, ...) against its `'8'`-masked
        // template so flipping tracks never shifts chevron or badge geometry.
        let (compact_badge_w, stepper_w, stepper_count_w) =
            if let Some(counter) = counter_label.as_deref() {
                let total = card.stack_pos.1;
                let mask = timer_width_template(&format!("{total}/{total}"));
                let measure_counter = |size: f64| -> i32 {
                    let l_live = make_layout(cr, font_family, size, Weight::Semibold, counter);
                    l_live.set_single_paragraph_mode(true);
                    let l_mask = make_layout(cr, font_family, size, Weight::Semibold, &mask);
                    l_mask.set_single_paragraph_mode(true);
                    l_live.pixel_size().0.max(l_mask.pixel_size().0)
                };
                let cbw = (f64::from(measure_counter(COMPACT_BADGE_FONT)) + 11.0).max(26.0);
                let count_w = (f64::from(measure_counter(STEPPER_FONT_SIZE)) + 10.0).max(28.0);
                let sw = 2.0 + STEPPER_ARROW_SIZE + count_w + STEPPER_ARROW_SIZE + 2.0;
                (Some(cbw), Some(sw), count_w)
            } else {
                (None, None, 28.0)
            };
        let compact_badge_reserve = compact_badge_w.map_or(0.0, |bw| COMPACT_BADGE_GAP + bw);

        let max_pill_w = MAX_PILL_WIDTH.min(panel_width);
        let min_pill_w = MIN_PILL_WIDTH.min(max_pill_w);
        let max_verse_w = max_verse_width.max(panel_width);
        let natural_title_pill = COMPACT_RIGHT_X
            + f64::from(compact_title_tw + 4)
            + compact_badge_reserve
            + COMPACT_RIGHT_PAD;
        let min_timer_pill = COMPACT_RIGHT_X + 94.0 + 8.0 + compact_timer_w + COMPACT_RIGHT_PAD;
        let pill_width = if let Some(verse) = full_verse_text {
            let lyric_layout =
                make_layout(cr, font_family, karaoke::COMPACT_SIZE, Weight::Semibold, verse);
            lyric_layout.set_single_paragraph_mode(true);
            let (lyric_tw, _) = lyric_layout.pixel_size();
            let natural_lyric_pill = COMPACT_RIGHT_X
                + f64::from(lyric_tw + 4)
                + compact_badge_reserve
                + COMPACT_RIGHT_PAD;
            natural_lyric_pill
                .max(min_timer_pill)
                .ceil()
                .clamp(min_pill_w, max_verse_w)
        } else if has_captions {
            max_pill_w
        } else {
            natural_title_pill
                .max(min_timer_pill)
                .ceil()
                .clamp(min_pill_w, max_pill_w)
        };

        let expanded_title_layout = make_layout(
            cr,
            font_family,
            EXPANDED_TITLE_SIZE,
            Weight::Semibold,
            &card.title,
        );
        expanded_title_layout.set_single_paragraph_mode(true);
        let (expanded_title_tw, _) = expanded_title_layout.pixel_size();
        let header_right_reserve = MINIMIZE_BTN_PAD_RIGHT + MINIMIZE_BTN_SIZE + 8.0;
        let natural_exp_title =
            EXPANDED_RIGHT_X + f64::from(expanded_title_tw + 6) + header_right_reserve;
        let min_exp_timer = EXPANDED_RIGHT_X + 132.0 + 10.0 + expanded_timer_w + EXPANDED_RIGHT_PAD;
        let nav_group_w = if has_caption_badge {
            NAV_GROUP_W + NAV_CAPTION_W + NAV_GAP
        } else {
            NAV_GROUP_W
        };
        let min_exp_nav = stepper_w.map_or(0.0, |sw| 14.0 + nav_group_w + 10.0 + sw + STEPPER_PAD_RIGHT);
        let min_exp = MIN_EXPANDED_WIDTH
            .max(min_exp_nav)
            .min(panel_width)
            .max(pill_width + 44.0)
            .min(panel_width);
        let expanded_width = if let Some(verse) = full_verse_text {
            let reel_layout = make_layout(
                cr,
                font_family,
                karaoke::REEL_MIN_SIZE,
                Weight::Semibold,
                verse,
            );
            reel_layout.set_single_paragraph_mode(true);
            let (reel_tw, _) = reel_layout.pixel_size();
            let reel_chrome = (LYRICS_REEL_SIDE_PAD + karaoke::REEL_PAD_X) * 2.0;
            let natural_reel_exp = reel_chrome + f64::from(reel_tw + 4);
            natural_reel_exp
                .max(panel_width)
                .max(pill_width)
                .ceil()
                .clamp(min_exp, max_verse_w)
        } else if has_captions {
            panel_width
        } else {
            (pill_width * 1.26)
                .max(natural_exp_title.min(panel_width))
                .max(min_exp_timer)
                .max(min_exp_nav)
                .ceil()
                .clamp(min_exp, panel_width)
        };

        let minimize_x = expanded_width - MINIMIZE_BTN_PAD_RIGHT - MINIMIZE_BTN_SIZE;
        let compact_right_w =
            (pill_width - COMPACT_RIGHT_X - COMPACT_RIGHT_PAD - compact_badge_reserve).max(48.0);
        let expanded_title_w = (minimize_x - 8.0 - EXPANDED_RIGHT_X).max(64.0);

        let expanded_height = if has_captions || has_plain_lyrics {
            EXPANDED_LYRICS_HEIGHT
        } else {
            EXPANDED_HEIGHT
        };

        MediaMetrics {
            pill_width,
            expanded_width,
            expanded_height,
            compact_right_w,
            expanded_title_w,
            compact_timer_w,
            expanded_timer_w,
            compact_badge_w,
            stepper_w,
            stepper_count_w,
        }
    });

    MEASURE_CARD_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        MEASURE_CARD_CACHE_LEN.with(|len| {
            let cur = len.get();
            if cur >= 24 {
                map.clear();
                len.set(1);
            } else {
                len.set(cur + 1);
            }
        });
        map.entry(hash).or_default().push(MeasureCardCacheEntry {
            title: card.title.clone(),
            timer_text: card.timer_text.clone(),
            counter_label,
            full_verse_text: full_verse_text.map(str::to_owned),
            length_us: card.length_us,
            stack_pos: card.stack_pos,
            has_captions,
            has_plain_lyrics,
            has_caption_badge,
            panel_width_bits,
            max_verse_width_bits,
            font_family: font_family.to_owned(),
            metrics: computed,
        });
    });

    computed
}

fn progress_row(motion: &Motion<MediaCardView>, m: &MediaMetrics, shell_w: f64) -> (Rect, f64) {
    let t = motion.expand_blend();
    let icon = motion.icon_pose();
    let right_x = icon.x + icon.size + lerp(10.0, 14.0, t);
    let slide_in = (1.0 - motion.right_content_alpha(m.pill_width, m.expanded_width)) * -6.0;
    let right_w = (shell_w - right_x - lerp(COMPACT_RIGHT_PAD, EXPANDED_RIGHT_PAD, t)).max(48.0);
    let timer_w = lerp(m.compact_timer_w, m.expanded_timer_w, t);
    let bar = Rect {
        x: right_x + slide_in,
        y: lerp(34.5, 52.0, t),
        w: (right_w - timer_w - lerp(8.0, 10.0, t)).max(24.0),
        h: 0.0,
    };
    (bar, bar.x + right_w)
}

/// Width for text in the lyrics of the open player, once it rests.
fn reel_text_w(m: &MediaMetrics) -> f64 {
    (m.expanded_width - (LYRICS_REEL_SIDE_PAD + karaoke::REEL_PAD_X) * 2.0).max(24.0)
}

/// Text area of the lyric in the pill.
fn pill_lyric_rect(x: f64, top: f64, w: f64) -> Rect {
    Rect { x, y: top + 7.5, w, h: 18.5 }
}

/// Widget pixels that cover an area given in logical units.
fn widget_rect(area: Rect, scale: f64, alloc_w: i32, alloc_h: i32) -> Option<(i32, i32, i32, i32)> {
    let low = |v: f64| (v * scale).floor().max(1.0) as i32 - 1;
    let high = |v: f64, end: i32| ((v * scale).ceil() as i32 + 1).min(end);
    let (x0, y0) = (low(area.x), low(area.y));
    let (x1, y1) = (high(area.x + area.w, alloc_w), high(area.y + area.h, alloc_h));
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
}

/// The silk bar of a row from [`progress_row`], at an expansion from 0 to 1.
fn progress_bar(
    row: Rect,
    expansion: f64,
    palette: &Palette,
    material: Material,
    opacity: f64,
) -> SilkBar {
    SilkBar {
        x: row.x,
        center_y: row.y,
        width: row.w,
        height: lerp(5.0, 6.0, expansion),
        accent: palette.accent_action,
        accent_opacity: 0.94,
        track: palette.divider,
        track_opacity: if material.high_contrast { 0.34 } else { 0.16 },
        opacity,
    }
}

fn progress_position(progress: f64, length_us: u64) -> u64 {
    (progress * length_us as f64).round() as u64
}

#[allow(clippy::too_many_arguments)]
fn draw_media_face(
    cr: &Context,
    face: &Face<MediaCardView>,
    is_primary_face: bool,
    center_x: f64,
    base_top: f64,
    unscaled_shell_w: f64,
    unscaled_shell_h: f64,
    now: Instant,
    animate_wave: bool,
    scrub: Option<f64>,
    motion: &Motion<MediaCardView>,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let card = &face.card;
    let m = &card.metrics;
    let accent = palette.accent_action;
    let shell_left = center_x - unscaled_shell_w * 0.5;
    let slide_x = face.slide_offset(animate_wave);

    cr.save()?;
    if slide_x.abs() > 0.01 {
        cr.translate(slide_x, 0.0);
    }

    // 1. Left music / cover art icon plate (scales continuously from 38×38 circle to 54×54 rounded square).
    let icon_pose: IconPose = motion.icon_pose();
    let tilt = if is_primary_face {
        motion.icon_tilt()
    } else {
        0.0
    };
    draw_media_icon_plate(
        cr,
        Rect::square(
            shell_left + icon_pose.x,
            base_top + icon_pose.y,
            icon_pose.size,
        ),
        icon_pose.radius,
        &card.icon,
        accent,
        palette,
        tilt,
        material.high_contrast,
        alpha,
    )?;

    // 2. Right side: Lyrics-only in Compact pill (when available) transitioning smoothly to
    //    Song Title on top in Expanded Full View, plus the progress bar and timer.
    let right_alpha = alpha * motion.right_content_alpha(m.pill_width, m.expanded_width);
    if right_alpha <= 0.005 {
        cr.restore()?;
        return Ok(());
    }

    let t = motion.expand_blend();
    let (bar, right_edge) = progress_row(motion, m, unscaled_shell_w);
    let right_x = shell_left + bar.x;
    let right_edge_x = shell_left + right_edge;
    let live_badge_reserve =
        m.compact_badge_w.map_or(0.0, |bw| COMPACT_BADGE_GAP + bw) * motion.stack_chrome_alpha();

    let compact_title_rect = Rect {
        x: right_x,
        y: base_top + 7.5,
        w: m.compact_right_w,
        h: 18.5,
    };
    let expanded_title_rect = Rect {
        x: right_x,
        y: base_top + 13.5,
        w: m.expanded_title_w,
        h: 23.0,
    };
    let scrub_position = scrub
        .zip(card.length_us)
        .map(|(progress, length)| progress_position(progress, length));
    let position = scrub_position.unwrap_or_else(|| card.position_us(now));
    let lyric_frame = card.captions.as_ref().map(|timeline| {
        let playing = timeline.row_at(position, LINE_LEAD_US);
        let view = |(scroll, trail, browse): (f64, f64, f64)| karaoke::View {
            timeline,
            font: font_family,
            pos_us: position,
            playing,
            scroll,
            trail,
            browse,
            palette,
            animate: animate_wave,
            high_contrast: material.high_contrast,
        };
        let still = if is_primary_face {
            scrub_position.map(|_| playing as f64)
        } else {
            Some(face.frozen_lyric_scroll.unwrap_or(playing as f64))
        };
        match still {
            Some(row) => (view((row, row, 0.0)), view((row, row, 0.0))),
            None => {
                let (scroll, trail) = motion.pill_lyrics(playing);
                (view((scroll, trail, 0.0)), view(motion.reel_lyrics(playing)))
            }
        }
    });

    if let Some((pill_view, _)) = &lyric_frame {
        if is_primary_face && motion.is_quiet() && !motion.lyrics_moving() {
            let scale = raster_device_scale(cr).0;
            karaoke::prepare_next(pill_view.timeline, pill_view.playing, font_family, scale, reel_text_w(m));
        }
        // Compact Dynamic Island view: strictly lyrics only (stopping cleanly before any
        // top-right `1/2` state badge), fading smoothly out as Full View opens.
        let compact_exit = smoothstep(0.0, 0.45, t);
        let compact_lyric_alpha = right_alpha * (1.0 - compact_exit);
        if compact_lyric_alpha > 0.004 {
            let live_compact_right_w = (right_edge - bar.x - live_badge_reserve).max(1.0);
            let lyric_rect =
                pill_lyric_rect(right_x, base_top + compact_exit * 6.0, live_compact_right_w);
            karaoke::draw_compact(cr, pill_view, lyric_rect, compact_lyric_alpha)?;
        }

        // Expanded Full View header: always show the song title on top.
        let title_reveal = smoothstep(0.32, 0.92, t);
        let expanded_title_alpha = right_alpha * title_reveal;
        if expanded_title_alpha > 0.004 {
            let mut title_rect = expanded_title_rect;
            title_rect.y += (1.0 - title_reveal) * -4.0;
            let live_title_clip_w =
                (unscaled_shell_w - MINIMIZE_BTN_PAD_RIGHT - MINIMIZE_BTN_SIZE - 8.0 - bar.x)
                    .max(1.0);
            cr.save()?;
            cr.rectangle(
                title_rect.x - 2.0,
                title_rect.y - 4.0,
                live_title_clip_w + 4.0,
                title_rect.h + 8.0,
            );
            cr.clip();
            draw_morphing_single_line(
                cr,
                font_family,
                &card.title,
                COMPACT_TITLE_SIZE,
                title_rect,
                EXPANDED_TITLE_SIZE,
                title_rect,
                1.0,
                TextAlign::Left,
                true,
                palette.text_primary,
                palette.text_shadow,
                expanded_title_alpha,
            )?;
            cr.restore()?;
        }
    } else {
        draw_morphing_single_line(
            cr,
            font_family,
            &card.title,
            COMPACT_TITLE_SIZE,
            compact_title_rect,
            EXPANDED_TITLE_SIZE,
            expanded_title_rect,
            t,
            TextAlign::Left,
            true,
            palette.text_primary,
            palette.text_shadow,
            right_alpha,
        )?;
    }

    // Second row: silk progress bar + tabular-nums timestamp.
    let scrub_timer = scrub_position.map(|pos| format_song_timer(pos, card.length_us));

    let timer_color = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.38);
    let compact_timer_rect = Rect {
        x: right_edge_x - m.compact_timer_w,
        y: base_top + 34.5 - 8.5,
        w: m.compact_timer_w,
        h: 17.0,
    };
    let expanded_timer_rect = Rect {
        x: right_edge_x - m.expanded_timer_w,
        y: base_top + 52.0 - 10.0,
        w: m.expanded_timer_w,
        h: 20.0,
    };
    draw_morphing_single_line(
        cr,
        font_family,
        scrub_timer.as_deref().unwrap_or(&card.timer_text),
        COMPACT_TIMER_SIZE,
        compact_timer_rect,
        EXPANDED_TIMER_SIZE,
        expanded_timer_rect,
        t,
        TextAlign::Right,
        false,
        timer_color,
        palette.text_shadow,
        right_alpha,
    )?;

    let play_blend = if is_primary_face {
        motion.play_blend()
    } else if card.playing {
        1.0
    } else {
        0.0
    };
    let silk = motion.progress_silk(card.live_progress(now));
    let held = if is_primary_face {
        scrub
    } else {
        face.frozen_progress
    };
    let silk = held.map_or(silk, |progress| silk.showing(progress));
    progress_bar(
        Rect {
            x: shell_left + bar.x,
            y: base_top + bar.y,
            ..bar
        },
        t,
        palette,
        material,
        right_alpha,
    )
    .draw(cr, &silk)?;

    // 3. Expanded Full View per-track content: 3-verse scrolling lyrics reel (between progress bar
    //    and transport controls when lyrics are available) and bottom media transport bar
    //    (`[ Previous, Play/Pause, (CC), Next ]`). Persistent controls (Minimize + track switcher)
    //    are rendered once in `draw_persistent_chrome`.
    let ctrl_alpha = right_alpha * motion.expanded_controls_alpha();
    if ctrl_alpha > 0.005 {
        let nav_y = nav_row_y(unscaled_shell_h);
        let gap_h = nav_y - EXPANDED_HEADER_BOTTOM_Y;
        let reel_alpha = ctrl_alpha * smoothstep(32.0, 74.0, gap_h);
        if reel_alpha > 0.004 && (lyric_frame.is_some() || card.plain_lyrics.is_some()) {
            let reel_dy = (1.0 - motion.expanded_controls_alpha()) * 5.0;
            let mut reel = lyrics_reel_rect(unscaled_shell_w, nav_y);
            reel.x += shell_left;
            reel.y += base_top + reel_dy;
            if let Some((_, reel_view)) = &lyric_frame {
                let mut touch = karaoke::ReelTouch::default();
                if is_primary_face {
                    let rows = [ControlId::LyricPrev, ControlId::LyricHere, ControlId::LyricNext];
                    touch.hover = rows.map(|id| motion.control_focus(id));
                    touch.press = rows.map(|id| motion.press_depth(id));
                }
                karaoke::draw_reel(cr, reel_view, reel, reel_text_w(m), touch, reel_alpha)?;
            } else if let Some(lyrics) = &card.plain_lyrics {
                lyrics.draw(cr, font_family, reel, palette, reel_alpha)?;
            }
        }

        let nav_dy = (1.0 - motion.expanded_controls_alpha()) * 4.0;
        let stepper_w_eff = m.stepper_w.map_or(0.0, |w| w * motion.stack_chrome_alpha());
        let (local_prev, local_play, local_cap, local_next) = nav_button_rects(
            unscaled_shell_w,
            unscaled_shell_h,
            card.caption_track_badge.is_some(),
            stepper_w_eff,
        );
        let shift_nav = |r: Rect| Rect {
            x: shell_left + r.x,
            y: base_top + r.y + nav_dy,
            w: r.w,
            h: r.h,
        };

        draw_transport_button(
            cr,
            shift_nav(local_prev),
            ControlGlyph::SkipPrev,
            card.can_go_previous,
            if is_primary_face {
                motion.control_focus(ControlId::Prev)
            } else {
                0.0
            },
            if is_primary_face { motion.press_depth(ControlId::Prev) } else { 0.0 },
            palette,
            material.high_contrast,
            ctrl_alpha,
        )?;

        draw_play_pause_button(
            cr,
            shift_nav(local_play),
            card.can_toggle_play,
            play_blend,
            if is_primary_face {
                motion.control_focus(ControlId::PlayPause)
            } else {
                0.0
            },
            if is_primary_face { motion.press_depth(ControlId::PlayPause) } else { 0.0 },
            accent,
            palette,
            material.high_contrast,
            ctrl_alpha,
        )?;

        if let (Some(badge), Some(local_cap)) = (card.caption_track_badge.as_deref(), local_cap) {
            draw_caption_switch_button(
                cr,
                shift_nav(local_cap),
                badge,
                font_family,
                if is_primary_face {
                    motion.control_focus(ControlId::Captions)
                } else {
                    0.0
                },
                if is_primary_face { motion.press_depth(ControlId::Captions) } else { 0.0 },
                palette,
                material.high_contrast,
                ctrl_alpha,
            )?;
        }

        draw_transport_button(
            cr,
            shift_nav(local_next),
            ControlGlyph::SkipNext,
            card.can_go_next,
            if is_primary_face {
                motion.control_focus(ControlId::Next)
            } else {
                0.0
            },
            if is_primary_face { motion.press_depth(ControlId::Next) } else { 0.0 },
            palette,
            material.high_contrast,
            ctrl_alpha,
        )?;
    }

    cr.restore()
}

/// Draws persistent chrome that stays anchored in place across soundtrack transitions
/// (`Continuity over teleportation`):
/// 1. Compact Dynamic Island top-right state pill (`1/2`) right after the lyrics/title,
/// 2. Expanded Full View top-right Minimize button,
/// 3. Expanded Full View bottom-right JANODI-style `[ ‹ 1/2 › ]` soundtrack switcher.
#[allow(clippy::too_many_arguments)]
fn draw_persistent_chrome(
    cr: &Context,
    card: &MediaCardView,
    center_x: f64,
    base_top: f64,
    unscaled_shell_w: f64,
    unscaled_shell_h: f64,
    animate: bool,
    motion: &Motion<MediaCardView>,
    palette: &Palette,
    material: Material,
    font_family: &str,
    env_alpha: f64,
) -> Result<(), cairo::Error> {
    let m = &card.metrics;
    let right_alpha = env_alpha * motion.right_content_alpha(m.pill_width, m.expanded_width);
    if right_alpha <= 0.005 {
        return Ok(());
    }

    let shell_left = center_x - unscaled_shell_w * 0.5;
    let shell_right = center_x + unscaled_shell_w * 0.5;
    let t = motion.expand_blend();
    let stack_t = motion.stack_chrome_alpha();
    let owned_counter = card.counter_label();
    let active_counter = owned_counter.as_deref().or_else(|| {
        (stack_t > 0.004)
            .then(|| motion.last_counter_label())
            .flatten()
    });
    let (eff_badge_w, eff_stepper_w, eff_count_w) = match (m.compact_badge_w, m.stepper_w) {
        (Some(bw), Some(sw)) => (Some(bw), Some(sw), m.stepper_count_w),
        _ if stack_t > 0.004 => {
            if let Some(lbl) = active_counter {
                with_measure_context(|cr| {
                    let mask = timer_width_template(lbl);
                    let l_c = make_layout(cr, font_family, COMPACT_BADGE_FONT, Weight::Semibold, &mask);
                    l_c.set_single_paragraph_mode(true);
                    let cbw = (f64::from(l_c.pixel_size().0) + 11.0).max(26.0);
                    let l_s = make_layout(cr, font_family, STEPPER_FONT_SIZE, Weight::Semibold, &mask);
                    l_s.set_single_paragraph_mode(true);
                    let cw = (f64::from(l_s.pixel_size().0) + 10.0).max(28.0);
                    let sw = 2.0 + STEPPER_ARROW_SIZE + cw + STEPPER_ARROW_SIZE + 2.0;
                    (Some(cbw), Some(sw), cw)
                })
            } else {
                (None, None, m.stepper_count_w)
            }
        }
        _ => (None, None, m.stepper_count_w),
    };

    // 1. Compact top-right state badge (`1/2`), right after the lyrics on the top row.
    let compact_exit = smoothstep(0.0, 0.45, t);
    let compact_badge_alpha = right_alpha * stack_t * (1.0 - compact_exit);
    if compact_badge_alpha > 0.004 {
        if let (Some(bw), Some(counter)) = (eff_badge_w, active_counter) {
            let (_, right_edge) = progress_row(motion, m, unscaled_shell_w);
            let right_edge_x = shell_left + right_edge;
            let bx = right_edge_x - bw;
            let by = base_top + 7.5 + (18.5 - COMPACT_BADGE_H) * 0.5 + compact_exit * 6.0;
            let badge_rect = Rect {
                x: bx,
                y: by,
                w: bw,
                h: COMPACT_BADGE_H,
            };
            let (bcx, bcy) = badge_rect.center();
            let scale = if animate { lerp(0.90, 1.0, stack_t) } else { 1.0 };

            cr.save()?;
            if (scale - 1.0).abs() >= 1e-4 {
                cr.translate(bcx, bcy);
                cr.scale(scale, scale);
                cr.translate(-bcx, -bcy);
            }
            rounded_rect(cr, bx, by, bw, COMPACT_BADGE_H, COMPACT_BADGE_H * 0.5);
            color(cr, palette.recessed_fill(), 0.72 * compact_badge_alpha);
            cr.fill_preserve()?;
            color(cr, palette.accent_action, 0.12 * compact_badge_alpha);
            cr.fill_preserve()?;
            cr.set_line_width(if material.high_contrast { 1.3 } else { 0.9 });
            color(
                cr,
                palette.capsule_border,
                (if material.high_contrast { 0.90 } else { 0.36 }) * compact_badge_alpha,
            );
            cr.stroke()?;

            let fg = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.78);
            draw_rolling_counter(
                cr,
                font_family,
                COMPACT_BADGE_FONT,
                counter,
                motion.counter_roll(),
                Rect {
                    x: bx + 3.0,
                    y: by,
                    w: (bw - 6.0).max(12.0),
                    h: COMPACT_BADGE_H,
                },
                fg,
                palette.text_shadow,
                compact_badge_alpha,
                animate,
            )?;
            cr.restore()?;
        }
    }

    // 2. Expanded Full View persistent controls: top-right Minimize + bottom-right `[ ‹ 1/2 › ]`.
    let ctrl_alpha = right_alpha * motion.expanded_controls_alpha();
    if ctrl_alpha <= 0.005 {
        return Ok(());
    }

    let min_dy = (1.0 - motion.expanded_controls_alpha()) * -2.0;
    let min_rect = Rect::square(
        shell_right - MINIMIZE_BTN_PAD_RIGHT - MINIMIZE_BTN_SIZE,
        base_top + MINIMIZE_BTN_Y + min_dy,
        MINIMIZE_BTN_SIZE,
    );
    draw_minimize_button(
        cr,
        min_rect,
        motion.control_focus(ControlId::Minimize),
        motion.press_depth(ControlId::Minimize),
        palette,
        material.high_contrast,
        ctrl_alpha,
    )?;

    let stepper_alpha = ctrl_alpha * stack_t;
    if stepper_alpha > 0.004 {
        if let (Some(stepper_w), Some(counter)) = (eff_stepper_w, active_counter) {
            let nav_dy = (1.0 - motion.expanded_controls_alpha()) * 4.0;
            let (local_sr, local_prev, local_cnt, local_next) = track_switcher_rects(
                unscaled_shell_w,
                unscaled_shell_h,
                stepper_w,
                eff_count_w,
            );
            let shift = |r: Rect| Rect {
                x: shell_left + r.x,
                y: base_top + r.y + nav_dy,
                w: r.w,
                h: r.h,
            };
            let sr = shift(local_sr);
            let prev_r = shift(local_prev);
            let cnt_r = shift(local_cnt);
            let next_r = shift(local_next);
            let (scx, scy) = sr.center();
            let scale = if animate { lerp(0.94, 1.0, stack_t) } else { 1.0 };

            cr.save()?;
            if (scale - 1.0).abs() >= 1e-4 {
                cr.translate(scx, scy);
                cr.scale(scale, scale);
                cr.translate(-scx, -scy);
            }

            rounded_rect(cr, sr.x, sr.y, sr.w, sr.h, 9.0);
            color(cr, palette.recessed_fill(), 0.52 * stepper_alpha);
            cr.fill_preserve()?;
            cr.set_line_width(if material.high_contrast { 1.4 } else { 0.9 });
            color(
                cr,
                palette.capsule_border,
                (if material.high_contrast { 0.85 } else { 0.28 }) * stepper_alpha,
            );
            cr.stroke()?;

            draw_switcher_chevron(
                cr,
                prev_r,
                ControlGlyph::ChevronLeft,
                card.track_prev_enabled(),
                motion.control_focus(ControlId::TrackPrev),
                motion.press_depth(ControlId::TrackPrev),
                palette,
                material.high_contrast,
                stepper_alpha,
            )?;

            let cnt_fg = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.74);
            draw_rolling_counter(
                cr,
                font_family,
                STEPPER_FONT_SIZE,
                counter,
                motion.counter_roll(),
                cnt_r,
                cnt_fg,
                palette.text_shadow,
                stepper_alpha,
                animate,
            )?;

            draw_switcher_chevron(
                cr,
                next_r,
                ControlGlyph::ChevronRight,
                card.track_next_enabled(),
                motion.control_focus(ControlId::TrackNext),
                motion.press_depth(ControlId::TrackNext),
                palette,
                material.high_contrast,
                stepper_alpha,
            )?;

            cr.restore()?;
        }
    }

    Ok(())
}

/// Renders a centered tabular-nums counter (`1/2`) with a crisp directional roll when switching.
#[allow(clippy::too_many_arguments)]
fn draw_rolling_counter(
    cr: &Context,
    font_family: &str,
    size: f64,
    label: &str,
    roll: Option<&CounterRoll>,
    rect: Rect,
    fg: Rgb,
    shadow: Rgb,
    alpha: f64,
    animate: bool,
) -> Result<(), cairo::Error> {
    if label.is_empty() || alpha <= 0.004 || rect.w <= 1.0 {
        return Ok(());
    }
    let paint_centered = |cr: &Context, text: &str, dy: f64, a: f64| -> Result<(), cairo::Error> {
        if a <= 0.004 {
            return Ok(());
        }
        if let Some(cached) = cached_single_line(
            cr,
            font_family,
            size,
            true,
            text,
            rect.w,
            TextAlign::Center,
            false,
            fg,
            shadow,
        )? {
            let y = rect.y + (rect.h - f64::from(cached.logical_h)) * 0.5 + dy;
            paint_surface(
                cr,
                &cached.surface,
                rect.x + cached.origin_x,
                y + cached.origin_y,
                a,
            )?;
        }
        Ok(())
    };

    let Some(roll) = roll.filter(|_| animate) else {
        return paint_centered(cr, label, 0.0, alpha);
    };

    let t = roll.progress.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    let eased = 1.0 - inv * inv * inv;
    let travel = (rect.h * 0.42).min(9.0);
    let dir = if roll.direction >= 0.0 { 1.0 } else { -1.0 };

    cr.save()?;
    cr.rectangle(rect.x, rect.y + 1.0, rect.w, (rect.h - 2.0).max(1.0));
    cr.clip();
    paint_centered(cr, &roll.from, -dir * travel * eased, alpha * (1.0 - eased))?;
    paint_centered(cr, &roll.to, dir * travel * (1.0 - eased), alpha * eased)?;
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_morphing_single_line(
    cr: &Context,
    font_family: &str,
    text: &str,
    compact_size: f64,
    compact_rect: Rect,
    expanded_size: f64,
    expanded_rect: Rect,
    t: f64,
    align: TextAlign,
    ellipsize: bool,
    fg: Rgb,
    shadow: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if text.is_empty() || alpha <= 0.004 {
        return Ok(());
    }

    if t <= 0.003 {
        if let Some(cached) = cached_single_line(
            cr,
            font_family,
            compact_size,
            true,
            text,
            compact_rect.w,
            align,
            ellipsize,
            fg,
            shadow,
        )? {
            let y = compact_rect.y + (compact_rect.h - f64::from(cached.logical_h)) * 0.5;
            paint_surface(
                cr,
                &cached.surface,
                compact_rect.x + cached.origin_x,
                y + cached.origin_y,
                alpha,
            )?;
        }
        return Ok(());
    }

    if t >= 0.997 {
        if let Some(cached) = cached_single_line(
            cr,
            font_family,
            expanded_size,
            true,
            text,
            expanded_rect.w,
            align,
            ellipsize,
            fg,
            shadow,
        )? {
            let y = expanded_rect.y + (expanded_rect.h - f64::from(cached.logical_h)) * 0.5;
            paint_surface(
                cr,
                &cached.surface,
                expanded_rect.x + cached.origin_x,
                y + cached.origin_y,
                alpha,
            )?;
        }
        return Ok(());
    }

    // Smooth composited scale-morph between the two cached Pango surfaces, anchored on the
    // alignment edge (`Left` for title, `Right` for timer) so neither edge drifts mid-flight.
    let anchor_x = match align {
        TextAlign::Left => lerp(compact_rect.x, expanded_rect.x, t),
        TextAlign::Center => lerp(
            compact_rect.x + compact_rect.w * 0.5,
            expanded_rect.x + expanded_rect.w * 0.5,
            t,
        ),
        TextAlign::Right => lerp(
            compact_rect.x + compact_rect.w,
            expanded_rect.x + expanded_rect.w,
            t,
        ),
    };
    let cy = lerp(
        compact_rect.y + compact_rect.h * 0.5,
        expanded_rect.y + expanded_rect.h * 0.5,
        t,
    );
    let cur_size = lerp(compact_size, expanded_size, t);

    if let Some(c_tex) = cached_single_line(
        cr,
        font_family,
        compact_size,
        true,
        text,
        compact_rect.w,
        align,
        ellipsize,
        fg,
        shadow,
    )? {
        let s = cur_size / compact_size;
        let dx = match align {
            TextAlign::Left => c_tex.origin_x,
            TextAlign::Center => -compact_rect.w.ceil() * 0.5 + c_tex.origin_x,
            TextAlign::Right => -compact_rect.w.ceil() + c_tex.origin_x,
        };
        cr.save()?;
        cr.translate(anchor_x, cy);
        cr.scale(s, s);
        let dy = -f64::from(c_tex.logical_h) * 0.5;
        paint_surface(
            cr,
            &c_tex.surface,
            dx,
            dy + c_tex.origin_y,
            alpha * (1.0 - t),
        )?;
        cr.restore()?;
    }

    if let Some(e_tex) = cached_single_line(
        cr,
        font_family,
        expanded_size,
        true,
        text,
        expanded_rect.w,
        align,
        ellipsize,
        fg,
        shadow,
    )? {
        let s = cur_size / expanded_size;
        let dx = match align {
            TextAlign::Left => e_tex.origin_x,
            TextAlign::Center => -expanded_rect.w.ceil() * 0.5 + e_tex.origin_x,
            TextAlign::Right => -expanded_rect.w.ceil() + e_tex.origin_x,
        };
        cr.save()?;
        cr.translate(anchor_x, cy);
        cr.scale(s, s);
        let dy = -f64::from(e_tex.logical_h) * 0.5;
        paint_surface(cr, &e_tex.surface, dx, dy + e_tex.origin_y, alpha * t)?;
        cr.restore()?;
    }

    Ok(())
}

fn pixbuf_surface(pixbuf: &Pixbuf) -> Result<ImageSurface, cairo::Error> {
    thread_local! {
        static CACHE: RefCell<HashMap<usize, (glib::WeakRef<Pixbuf>, ImageSurface)>> =
            RefCell::new(HashMap::new());
    }
    let key = pixbuf.as_ptr() as usize;
    CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some((weak, surface)) = map.get(&key) {
            if weak.upgrade().is_some_and(|alive| alive == *pixbuf) {
                return Ok(surface.clone());
            }
        }
        let surface = ImageSurface::create(Format::ARgb32, pixbuf.width(), pixbuf.height())?;
        {
            let ctx = Context::new(&surface)?;
            ctx.set_operator(cairo::Operator::Source);
            ctx.set_source_pixbuf(pixbuf, 0.0, 0.0);
            ctx.paint()?;
        }
        if map.len() >= 64 {
            map.retain(|_, (weak, _)| weak.upgrade().is_some());
            if map.len() >= 64 {
                map.clear();
            }
        }
        map.insert(key, (pixbuf.downgrade(), surface.clone()));
        Ok(surface)
    })
}

#[allow(clippy::too_many_arguments)]
fn draw_media_icon_plate(
    cr: &Context,
    rect: Rect,
    radius: f64,
    icon: &TrackIcon,
    tint: Rgb,
    palette: &Palette,
    tilt: f64,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let plate = rect.w;

    cr.save()?;
    cr.translate(cx, cy);
    if tilt.abs() >= 0.003 {
        cr.rotate(tilt);
    }

    match icon {
        TrackIcon::Cover(image) => {
            let iw = f64::from(image.width().max(1));
            let ih = f64::from(image.height().max(1));
            let s = plate / iw.min(ih);

            cr.save()?;
            rounded_rect(cr, -plate * 0.5, -plate * 0.5, plate, plate, radius);
            cr.clip();
            cr.scale(s, s);
            if let Ok(surf) = pixbuf_surface(image) {
                cr.set_source_surface(&surf, -iw * 0.5, -ih * 0.5)?;
            } else {
                cr.set_source_pixbuf(image, -iw * 0.5, -ih * 0.5);
            }
            // The best filter alone takes longer than the rest of a frame.
            cr.source().set_filter(cairo::Filter::Good);
            if alpha >= 0.996 {
                cr.paint()?;
            } else {
                cr.paint_with_alpha(alpha)?;
            }
            cr.restore()?;

            rounded_rect(
                cr,
                -plate * 0.5 + 0.5,
                -plate * 0.5 + 0.5,
                (plate - 1.0).max(1.0),
                (plate - 1.0).max(1.0),
                (radius - 0.5).max(0.0),
            );
            color(
                cr,
                palette.rim_stroke(),
                (if high_contrast { 0.90 } else { 0.34 }) * alpha,
            );
            cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
            cr.stroke()?;
        }
        TrackIcon::App(image) => {
            rounded_rect(cr, -plate * 0.5, -plate * 0.5, plate, plate, radius);
            color(cr, tint, 0.16 * alpha);
            cr.fill_preserve()?;
            color(cr, tint, (if high_contrast { 0.90 } else { 0.38 }) * alpha);
            cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
            cr.stroke()?;

            let iw = f64::from(image.width().max(1));
            let ih = f64::from(image.height().max(1));
            let max_inner = (plate - 8.0).max(8.0);
            let s = max_inner / iw.max(ih);
            let dw = iw * s;
            let dh = ih * s;
            let img_radius = (radius - 4.0).clamp(5.0, dw.min(dh) * 0.5);

            cr.save()?;
            rounded_rect(cr, -dw * 0.5, -dh * 0.5, dw, dh, img_radius);
            cr.clip();
            cr.scale(s, s);
            if let Ok(surf) = pixbuf_surface(image) {
                cr.set_source_surface(&surf, -iw * 0.5, -ih * 0.5)?;
            } else {
                cr.set_source_pixbuf(image, -iw * 0.5, -ih * 0.5);
            }
            cr.source().set_filter(cairo::Filter::Best);
            if alpha >= 0.996 {
                cr.paint()?;
            } else {
                cr.paint_with_alpha(alpha)?;
            }
            cr.restore()?;
        }
        TrackIcon::Fallback => {
            rounded_rect(cr, -plate * 0.5, -plate * 0.5, plate, plate, radius);
            color(cr, tint, 0.16 * alpha);
            cr.fill_preserve()?;
            color(cr, tint, (if high_contrast { 0.90 } else { 0.38 }) * alpha);
            cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
            cr.stroke()?;

            let icon_size = plate * 0.51;
            cr.save()?;
            cr.translate(-icon_size * 0.5, -icon_size * 0.5);
            cr.scale(icon_size / 24.0, icon_size / 24.0);
            color(cr, tint, alpha);
            draw_music_glyph(cr)?;
            cr.restore()?;
        }
    }

    cr.restore()
}

/// Crisp beamed eighth-notes vector fallback glyph on a 24 × 24 grid matching ReCircles stroke weight.
fn draw_music_glyph(cr: &Context) -> Result<(), cairo::Error> {
    cr.new_path();
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.85);

    // Stems + slanted top double beam:
    cr.move_to(9.0, 17.2);
    cr.line_to(9.0, 6.4);
    cr.line_to(19.0, 4.4);
    cr.line_to(19.0, 15.2);
    cr.move_to(9.0, 9.7);
    cr.line_to(19.0, 7.7);
    cr.stroke()?;

    // Filled rounded note heads:
    cr.new_path();
    cr.arc(6.7, 17.4, 2.35, 0.0, TAU);
    cr.fill()?;

    cr.new_path();
    cr.arc(16.7, 15.4, 2.35, 0.0, TAU);
    cr.fill()
}

#[derive(Clone, Copy)]
enum ControlGlyph {
    MinimizeTop,
    SkipPrev,
    SkipNext,
    Play,
    Pause,
    ChevronLeft,
    ChevronRight,
}

/// Switcher chevron button matching JANODI's `draw_icon_control` inside `[ ‹ 1/2 › ]`.
#[allow(clippy::too_many_arguments)]
fn draw_switcher_chevron(
    cr: &Context,
    rect: Rect,
    glyph: ControlGlyph,
    sensitive: bool,
    focus: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let pressed = press > PRESSED;
    let zoom = if sensitive { button_zoom(0.94, press, focus) } else { 1.0 };

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    if sensitive && (pressed || focus > 0.005) {
        let bg_alpha = if pressed { 0.84 } else { 0.68 * focus } * alpha;
        rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 7.0);
        color(cr, palette.recessed_fill(), bg_alpha);
        cr.fill_preserve()?;
        cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
        let border_tint = lerp_rgb(palette.capsule_border, palette.text_primary, 0.25 * focus);
        let border_alpha = if high_contrast {
            0.95 * focus.max(f64::from(pressed))
        } else if pressed {
            0.64
        } else {
            0.38 * focus
        } * alpha;
        color(cr, border_tint, border_alpha);
        cr.stroke()?;
    }

    let glyph_size = 15.5;
    cr.translate(-glyph_size * 0.5, -glyph_size * 0.5);
    cr.scale(glyph_size / 24.0, glyph_size / 24.0);
    if sensitive {
        let t = if pressed {
            1.0
        } else {
            (0.45 + 0.55 * focus).clamp(0.0, 1.0)
        };
        let fg = lerp_rgb(palette.text_suggestion, palette.text_primary, t);
        color(cr, fg, alpha);
    } else {
        color(cr, palette.text_suggestion, 0.36 * alpha);
    }
    draw_control_glyph(cr, glyph)?;
    cr.restore()
}

/// Depth from which a button shows its pressed colours.
const PRESSED: f64 = 0.05;

fn button_zoom(full: f64, press: f64, focus: f64) -> f64 {
    press_scale(full, press) * (1.0 + 0.02 * focus * (1.0 - press.clamp(0.0, 1.0)))
}

/// Top-right ghost/recessed icon button matching JANODI's `draw_icon_control`.
#[allow(clippy::too_many_arguments)]
fn draw_minimize_button(
    cr: &Context,
    rect: Rect,
    focus: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let pressed = press > PRESSED;
    let zoom = button_zoom(0.94, press, focus);

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    if pressed || focus > 0.005 {
        let bg_alpha = if pressed { 0.84 } else { 0.68 * focus } * alpha;
        rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 8.5);
        color(cr, palette.recessed_fill(), bg_alpha);
        cr.fill_preserve()?;
        cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
        let border_tint = lerp_rgb(palette.capsule_border, palette.text_primary, 0.25 * focus);
        let border_alpha = if high_contrast {
            0.95 * focus.max(f64::from(pressed))
        } else if pressed {
            0.64
        } else {
            0.38 * focus
        } * alpha;
        color(cr, border_tint, border_alpha);
        cr.stroke()?;
    }

    let glyph_size = 16.0;
    cr.translate(-glyph_size * 0.5, -glyph_size * 0.5);
    cr.scale(glyph_size / 24.0, glyph_size / 24.0);
    let t = if pressed {
        1.0
    } else {
        (0.48 + 0.52 * focus).clamp(0.0, 1.0)
    };
    let fg = lerp_rgb(palette.text_suggestion, palette.text_primary, t);
    color(cr, fg, alpha);
    draw_control_glyph(cr, ControlGlyph::MinimizeTop)?;
    cr.restore()
}

/// Recessed frosted capsule button for `Previous` and `Next`, matching JANODI's secondary action pill.
#[allow(clippy::too_many_arguments)]
fn draw_caption_switch_button(
    cr: &Context,
    rect: Rect,
    badge: &str,
    font_family: &str,
    focus: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let pressed = press > PRESSED;
    let zoom = button_zoom(0.95, press, focus);

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 9.5);
    let boost = if pressed { 0.15 } else { 0.10 * focus };
    color(
        cr,
        palette.recessed_fill(),
        (0.66 + boost).clamp(0.2, 1.0) * alpha,
    );
    cr.fill_preserve()?;
    cr.set_line_width(if high_contrast { 1.5 } else { 0.95 });
    let border_tint = lerp_rgb(palette.capsule_border, palette.text_primary, 0.28 * focus);
    let stroke_a = if high_contrast {
        0.95
    } else if pressed {
        0.64
    } else {
        0.32 + 0.26 * focus
    } * alpha;
    color(cr, border_tint, stroke_a);
    cr.stroke()?;

    let fg = lerp_rgb(
        palette.text_capsule,
        palette.text_primary,
        if pressed { 1.0 } else { 0.30 + 0.70 * focus },
    );
    let fg_a = (0.86 + 0.14 * focus) * alpha;

    // Compact subtitle frame icon on the left side of the capsule.
    let icon_w = 12.5;
    let icon_h = 9.5;
    let icon_x = -rect.w * 0.5 + 7.5;
    let icon_y = -icon_h * 0.5;
    cr.set_line_width(1.25);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    rounded_rect(cr, icon_x, icon_y, icon_w, icon_h, 2.2);
    color(cr, fg, fg_a * 0.92);
    cr.stroke()?;
    cr.move_to(icon_x + 2.6, icon_y + 4.0);
    cr.line_to(icon_x + icon_w - 2.6, icon_y + 4.0);
    cr.move_to(icon_x + 2.6, icon_y + 6.5);
    cr.line_to(icon_x + icon_w - 4.4, icon_y + 6.5);
    cr.stroke()?;

    // Short uppercase language / track badge (e.g. "EN", "SK", "#2") on the right.
    let layout = pangocairo::functions::create_layout(cr);
    let mut font = FontDescription::from_string(font_family);
    font.set_weight(Weight::Semibold);
    font.set_absolute_size(10.0 * f64::from(SCALE));
    layout.set_font_description(Some(&font));
    layout.set_text(badge);
    let (tw, th) = layout.pixel_size();
    let text_area_x = icon_x + icon_w + 3.0;
    let text_area_w = (rect.w * 0.5 - 5.0 - text_area_x).max(8.0);
    let tx = text_area_x + ((text_area_w - f64::from(tw)) * 0.5).max(0.0);
    let ty = -f64::from(th) * 0.5;
    cr.move_to(tx, ty);
    color(cr, fg, fg_a);
    pangocairo::functions::show_layout(cr, &layout);

    cr.restore()
}

/// Recessed frosted capsule button for `Previous` and `Next`, matching JANODI's secondary action pill.
#[allow(clippy::too_many_arguments)]
fn draw_transport_button(
    cr: &Context,
    rect: Rect,
    glyph: ControlGlyph,
    sensitive: bool,
    focus: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let pressed = press > PRESSED;
    let zoom = if sensitive { button_zoom(0.95, press, focus) } else { 1.0 };

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 9.5);
    let boost = if !sensitive {
        -0.22
    } else if pressed {
        0.15
    } else {
        0.10 * focus
    };
    color(
        cr,
        palette.recessed_fill(),
        (0.66 + boost).clamp(0.2, 1.0) * alpha,
    );
    cr.fill_preserve()?;
    cr.set_line_width(if high_contrast { 1.5 } else { 0.95 });
    let border_tint = lerp_rgb(
        palette.capsule_border,
        palette.text_primary,
        if sensitive { 0.28 * focus } else { 0.0 },
    );
    let stroke_a = if !sensitive {
        0.18
    } else if high_contrast {
        0.95
    } else if pressed {
        0.64
    } else {
        0.32 + 0.26 * focus
    } * alpha;
    color(cr, border_tint, stroke_a);
    cr.stroke()?;

    let glyph_size = 16.5;
    cr.translate(-glyph_size * 0.5, -glyph_size * 0.5);
    cr.scale(glyph_size / 24.0, glyph_size / 24.0);
    if sensitive {
        let t = if pressed {
            1.0
        } else {
            (0.68 + 0.32 * focus).clamp(0.0, 1.0)
        };
        let fg = lerp_rgb(palette.text_suggestion, palette.text_primary, t);
        color(cr, fg, alpha);
    } else {
        color(cr, palette.text_suggestion, 0.35 * alpha);
    }
    draw_control_glyph(cr, glyph)?;
    cr.restore()
}

/// Primary accent-tinted `Play / Pause` capsule button with in-place scale/alpha icon swap
/// (`play_blend`: `1.0` = Pause bars, `0.0` = Play triangle; never scales from `0.0`).
#[allow(clippy::too_many_arguments)]
fn draw_play_pause_button(
    cr: &Context,
    rect: Rect,
    sensitive: bool,
    play_blend: f64,
    focus: f64,
    press: f64,
    accent: Rgb,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let pressed = press > PRESSED;
    let zoom = if sensitive { button_zoom(0.95, press, focus) } else { 1.0 };

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 9.5);
    let fill_a = if !sensitive {
        0.08
    } else if pressed {
        0.32
    } else {
        0.16 + 0.12 * focus
    } * alpha;
    color(cr, accent, fill_a);
    cr.fill_preserve()?;
    cr.set_line_width(if high_contrast { 1.6 } else { 1.0 });
    let stroke_a = if !sensitive {
        0.22
    } else if high_contrast {
        1.0
    } else if pressed {
        0.84
    } else {
        0.50 + 0.30 * focus
    } * alpha;
    color(cr, accent, stroke_a);
    cr.stroke()?;

    let fg = if sensitive {
        palette.text_primary
    } else {
        palette.text_suggestion
    };
    let fg_base_a = if sensitive { alpha } else { 0.40 * alpha };
    let glyph_size = 17.0;

    let pause_a = play_blend.clamp(0.0, 1.0);
    if pause_a > 0.004 {
        let s = lerp(0.76, 1.0, pause_a);
        cr.save()?;
        cr.scale(s, s);
        cr.translate(-glyph_size * 0.5, -glyph_size * 0.5);
        cr.scale(glyph_size / 24.0, glyph_size / 24.0);
        color(cr, fg, fg_base_a * pause_a);
        draw_control_glyph(cr, ControlGlyph::Pause)?;
        cr.restore()?;
    }

    let play_a = (1.0 - pause_a).clamp(0.0, 1.0);
    if play_a > 0.004 {
        let s = lerp(0.76, 1.0, play_a);
        cr.save()?;
        cr.scale(s, s);
        cr.translate(-glyph_size * 0.5, -glyph_size * 0.5);
        cr.scale(glyph_size / 24.0, glyph_size / 24.0);
        color(cr, fg, fg_base_a * play_a);
        draw_control_glyph(cr, ControlGlyph::Play)?;
        cr.restore()?;
    }

    cr.restore()
}

/// Drawn on a `24 × 24` grid with ReCircles's rounded caps/joins and optical centering.
fn draw_control_glyph(cr: &Context, glyph: ControlGlyph) -> Result<(), cairo::Error> {
    cr.new_path();
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    match glyph {
        ControlGlyph::MinimizeTop => {
            cr.set_line_width(1.8);
            cr.move_to(7.0, 7.0);
            cr.line_to(17.0, 7.0);
            cr.move_to(7.8, 16.2);
            cr.line_to(12.0, 11.8);
            cr.line_to(16.2, 16.2);
            cr.stroke()
        }
        ControlGlyph::SkipPrev => {
            cr.set_line_width(1.9);
            cr.move_to(6.8, 7.0);
            cr.line_to(6.8, 17.0);
            cr.stroke()?;

            cr.new_path();
            cr.set_line_width(1.5);
            cr.move_to(17.2, 6.9);
            cr.line_to(10.0, 12.0);
            cr.line_to(17.2, 17.1);
            cr.close_path();
            cr.fill_preserve()?;
            cr.stroke()
        }
        ControlGlyph::SkipNext => {
            cr.set_line_width(1.9);
            cr.move_to(17.2, 7.0);
            cr.line_to(17.2, 17.0);
            cr.stroke()?;

            cr.new_path();
            cr.set_line_width(1.5);
            cr.move_to(6.8, 6.9);
            cr.line_to(14.0, 12.0);
            cr.line_to(6.8, 17.1);
            cr.close_path();
            cr.fill_preserve()?;
            cr.stroke()
        }
        ControlGlyph::Play => {
            // Optically shifted +0.8px right so the visual centroid sits dead center.
            cr.set_line_width(1.6);
            cr.move_to(8.6, 6.4);
            cr.line_to(17.6, 12.0);
            cr.line_to(8.6, 17.6);
            cr.close_path();
            cr.fill_preserve()?;
            cr.stroke()
        }
        ControlGlyph::Pause => {
            rounded_rect(cr, 7.6, 6.3, 3.0, 11.4, 1.3);
            rounded_rect(cr, 13.4, 6.3, 3.0, 11.4, 1.3);
            cr.fill()
        }
        ControlGlyph::ChevronLeft => {
            cr.set_line_width(1.75);
            cr.move_to(14.2, 6.8);
            cr.line_to(9.0, 12.0);
            cr.line_to(14.2, 17.2);
            cr.stroke()
        }
        ControlGlyph::ChevronRight => {
            cr.set_line_width(1.75);
            cr.move_to(9.8, 6.8);
            cr.line_to(15.0, 12.0);
            cr.line_to(9.8, 17.2);
            cr.stroke()
        }
    }
}

fn tick_dt(
    previous: &Cell<Option<i64>>,
    now: i64,
    started: i64,
    mapped_at_start: bool,
    refresh_interval_us: i64,
) -> f64 {
    match previous.get() {
        Some(prev) => {
            if now <= prev {
                return 0.0;
            }
            previous.set(Some(now));
            ((now - prev) as f64 / 1_000_000.0).min(MAX_TICK_DT)
        }
        None => {
            previous.set(Some(now));
            if !mapped_at_start {
                return 0.0;
            }
            let frame_dt = if refresh_interval_us > 0 {
                (refresh_interval_us as f64 / 1_000_000.0).min(MAX_TICK_DT)
            } else {
                1.0 / 60.0
            };
            ((now - started).max(0) as f64 / 1_000_000.0).min(frame_dt)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpris::Stage;

    fn sample_media(title: &str, pos_s: u64, len_s: Option<u64>) -> MediaCardView {
        let pos_us = pos_s * 1_000_000;
        let len_us = len_s.map(|s| s * 1_000_000);
        let mut card = MediaCardView {
            track_key: "player::1".into(),
            stack_pos: (0, 1),
            player_name: "Spotify".into(),
            title: title.into(),
            captions: None,
            plain_lyrics: None,
            caption_track_badge: None,
            caption_track_label: None,
            displayed_cue_index: None,
            icon: TrackIcon::Fallback,
            playing: true,
            can_go_previous: true,
            can_go_next: true,
            can_toggle_play: true,
            can_seek: true,
            length_us: len_us,
            base_position_us: pos_us,
            position_anchor: Instant::now(),
            rate: 1.0,
            displayed_pos_secs: pos_s,
            timer_text: format_song_timer(pos_us, len_us),
            metrics: default_media_metrics(),
        };
        card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans");
        card
    }

    #[test]
    fn renders_compact_minimized_morph_and_expanded_states_with_controls() {
        let short = sample_media("Run", 50, Some(90));
        assert!(short.metrics.pill_width >= MIN_PILL_WIDTH);
        assert!(short.metrics.expanded_width > short.metrics.pill_width);
        let min_x = short.metrics.expanded_width - MINIMIZE_BTN_PAD_RIGHT - MINIMIZE_BTN_SIZE;
        assert!(min_x > EXPANDED_RIGHT_X + short.metrics.expanded_title_w);
        let (prev_r, play_r, cap_none, next_r) = nav_button_rects(
            short.metrics.expanded_width,
            short.metrics.expanded_height,
            false,
            0.0,
        );
        assert!(cap_none.is_none());
        assert!(prev_r.x < play_r.x && play_r.x < next_r.x);
        let (prev_c, play_c, cap_r, next_c) = nav_button_rects(
            short.metrics.expanded_width,
            short.metrics.expanded_height,
            true,
            0.0,
        );
        let cap_r = cap_r.expect("caption button rect when multiple captions exist");
        assert!(prev_c.x < play_c.x);
        assert!(play_c.x + play_c.w < cap_r.x);
        assert!(cap_r.x + cap_r.w < next_c.x);
        assert!(next_c.x + next_c.w <= short.metrics.expanded_width);

        let long = sample_media(
            "An Extremely Long Song Title Featuring Three Different Artists (Live Session Remaster)",
            195,
            Some(284),
        );
        assert!(long.metrics.pill_width <= MAX_PILL_WIDTH);
        assert!(long.metrics.expanded_width <= BASE_PANEL_WIDTH);

        let surf = ImageSurface::create(Format::ARgb32, 420, 160).unwrap();
        let cr = Context::new(&surf).unwrap();
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        let layout = TargetLayout {
            pill_width: long.metrics.pill_width,
            expanded_size: (long.metrics.expanded_width, EXPANDED_HEIGHT),
            stacked: false,
        };

        let mut motion = Motion::<MediaCardView>::default();
        motion.show(
            long.clone(),
            Stage::Compact,
            layout,
            100,
            false,
            MediaCardView::same_track,
        );
        motion
            .pose()
            .draw_shell(&cr, 210.0, &palette, material, 0.0)
            .unwrap();
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            None,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        // Mid-morph (`0 < t < 1`), Full Expanded (`t = 1`), Paused icon swap, and Minimized lip:
        motion.show(
            long.clone(),
            Stage::Expanded,
            layout,
            200,
            true,
            MediaCardView::same_track,
        );
        motion.advance(0.05, true);
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            Some(0.72),
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        motion.show(
            long.clone(),
            Stage::Expanded,
            layout,
            300,
            false,
            MediaCardView::same_track,
        );
        let _ = motion.set_hovered(true, Some(ControlId::PlayPause), false);
        let _ = motion.set_playing(false, false);
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            None,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        let mut min_surf = ImageSurface::create(Format::ARgb32, 420, 100).unwrap();
        {
            let min_cr = Context::new(&min_surf).unwrap();
            motion.show(
                long,
                Stage::Minimized,
                layout,
                400,
                false,
                MediaCardView::same_track,
            );
            motion
                .pose()
                .draw_shell(&min_cr, 210.0, &palette, material, 0.0)
                .unwrap();
        }
        min_surf.flush();
        let stride = min_surf.stride() as usize;
        let data = min_surf.data().unwrap();
        let alpha_at = |x: usize, y: usize| data[y * stride + x * 4 + 3];
        // Top-edge lip (`y = 4`) is visible at center, while normal pill area (`y = 45`) is clear.
        assert!(alpha_at(210, 4) > 100);
        assert_eq!(alpha_at(210, 45), 0);
    }

    #[test]
    fn lyrics_stay_only_in_compact_pill_and_expanded_places_reel_between_progress_and_nav() {
        let cues = vec![
            Cue {
                start_us: 2_000_000,
                end_us: 4_000_000,
                text: "First lyric line".into(),
                spans: vec![],
            },
            Cue {
                start_us: 6_000_000,
                end_us: 8_000_000,
                text: "Second lyric line".into(),
                spans: vec![],
            },
            Cue {
                start_us: 10_000_000,
                end_us: 12_000_000,
                text: "Third lyric line".into(),
                spans: vec![],
            },
        ];
        let timeline = Rc::new(Timeline::new(cues).unwrap());
        let mut card = sample_media("Distinctive Song Title", 5, Some(30));
        card.captions = Some(timeline);
        card.playing = false;
        card.displayed_cue_index = card.focus_caption_index(card.base_position_us);
        card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans");
        assert_eq!(card.metrics.expanded_height, EXPANDED_LYRICS_HEIGHT);

        // At 5.0s (strictly inside the gap between cue 0 and cue 1), compact still focuses lyrics.
        assert_eq!(card.focus_caption_index(5_000_000), Some(0));
        assert_eq!(
            card.focus_caption(5_000_000).unwrap().text,
            "First lyric line"
        );

        // Expanded geometry places the 3-verse lyrics reel cleanly between progress row and nav row.
        let nav_y = nav_row_y(card.metrics.expanded_height);
        let reel = lyrics_reel_rect(card.metrics.expanded_width, nav_y);
        let (prev_r, next_r) = (karaoke::reel_row(reel, -1.0), karaoke::reel_row(reel, 1.0));
        assert!(reel.y > EXPANDED_HEADER_BOTTOM_Y);
        assert!(reel.y + reel.h < nav_y);
        assert!(prev_r.y + prev_r.h < next_r.y);

        // Rendering both compact (in gap) and expanded (with title + reel + hovered next verse) succeeds.
        let layout = TargetLayout {
            pill_width: card.metrics.pill_width,
            expanded_size: (card.metrics.expanded_width, card.metrics.expanded_height),
            stacked: false,
        };
        let mut motion = Motion::<MediaCardView>::default();
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        let surf = ImageSurface::create(Format::ARgb32, 420, 240).unwrap();
        let cr = Context::new(&surf).unwrap();

        motion.show(
            card.clone(),
            Stage::Compact,
            layout,
            100,
            false,
            MediaCardView::same_track,
        );
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            None,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        card.base_position_us = 7_000_000;
        motion.show(
            card,
            Stage::Expanded,
            layout,
            200,
            false,
            MediaCardView::same_track,
        );
        let _ = motion.update_lyric_target(Some(1), false);
        let _ = motion.set_hovered(true, Some(ControlId::LyricNext), false);
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            None,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();
    }

    #[test]
    fn full_verse_lyrics_resize_compact_and_expanded_island_without_ellipsis() {
        let short_verse = "Hold on";
        let long_verse =
            "Walking down the midnight avenue while the neon reflections shimmer across the rain";
        let cues = vec![
            Cue {
                start_us: 0,
                end_us: 4_000_000,
                text: short_verse.into(),
                spans: vec![],
            },
            Cue {
                start_us: 4_000_000,
                end_us: 10_000_000,
                text: long_verse.into(),
                spans: vec![],
            },
        ];
        let timeline = Rc::new(Timeline::new(cues).unwrap());
        let mut card = sample_media("Track", 1, Some(30));
        card.captions = Some(timeline);
        card.playing = false;
        card.displayed_cue_index = card.focus_caption_index(1_000_000);
        card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans");

        let short_pill = card.metrics.pill_width;
        let short_exp = card.metrics.expanded_width;
        assert!(short_pill >= MIN_PILL_WIDTH && short_pill < MAX_PILL_WIDTH);
        assert_eq!(short_exp, BASE_PANEL_WIDTH);

        // Advance to the long full verse via `sync_live_clock`: both compact and expanded widen.
        card.base_position_us = 6_000_000;
        assert!(card.sync_live_clock(Instant::now(), BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans"));
        assert!(card.metrics.pill_width > MAX_PILL_WIDTH);
        assert!(card.metrics.pill_width <= MAX_VERSE_WIDTH);
        assert!(card.metrics.expanded_width > BASE_PANEL_WIDTH);
        assert!(card.metrics.expanded_width <= MAX_VERSE_WIDTH);

        // Measured text width fits completely inside both compact and expanded lyric slots.
        let (compact_tw, reel_tw) = with_measure_context(|cr| {
            let c = make_layout(cr, "Sans", karaoke::COMPACT_SIZE, Weight::Semibold, long_verse);
            c.set_single_paragraph_mode(true);
            let r = make_layout(
                cr,
                "Sans",
                karaoke::REEL_MIN_SIZE,
                Weight::Semibold,
                long_verse,
            );
            r.set_single_paragraph_mode(true);
            (f64::from(c.pixel_size().0), f64::from(r.pixel_size().0))
        });
        assert!(
            card.metrics.compact_right_w >= compact_tw,
            "compact lyric width {} must fit full verse {}",
            card.metrics.compact_right_w,
            compact_tw
        );
        let expanded_reel_text_w =
            card.metrics.expanded_width - (LYRICS_REEL_SIDE_PAD + karaoke::REEL_PAD_X) * 2.0;
        assert!(
            expanded_reel_text_w >= reel_tw,
            "expanded reel width {} must fit full verse {}",
            expanded_reel_text_w,
            reel_tw
        );

        // Returning to the short verse shrinks both widths back cleanly.
        card.base_position_us = 2_000_000;
        assert!(card.sync_live_clock(Instant::now(), BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans"));
        assert_eq!(card.metrics.pill_width, short_pill);
        assert_eq!(card.metrics.expanded_width, short_exp);
    }

    #[test]
    fn stacked_soundtracks_layout_compact_top_right_badge_and_expanded_bottom_right_switcher() {
        let cues = vec![Cue {
            start_us: 0,
            end_us: 10_000_000,
            text: "Walking down the neon boulevard tonight".into(),
            spans: vec![],
        }];
        let timeline = Rc::new(Timeline::new(cues).unwrap());
        let mut single = sample_media("Midnight Drive", 15, Some(180));
        single.captions = Some(timeline.clone());
        single.displayed_cue_index = Some(0);
        single.metrics = measure_media_card(&single, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans");
        assert!(single.metrics.compact_badge_w.is_none());
        assert!(single.metrics.stepper_w.is_none());

        let mut stacked_1 = single.clone();
        stacked_1.stack_pos = (0, 4);
        stacked_1.caption_track_badge = Some("EN".into());
        stacked_1.metrics = measure_media_card(&stacked_1, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans");

        let mut stacked_2 = stacked_1.clone();
        stacked_2.stack_pos = (1, 4);
        stacked_2.metrics = measure_media_card(&stacked_2, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, "Sans");

        assert_eq!(stacked_1.counter_label().as_deref(), Some("1/4"));
        assert_eq!(stacked_2.counter_label().as_deref(), Some("2/4"));
        assert!(!stacked_1.track_prev_enabled() && stacked_1.track_next_enabled());
        assert!(stacked_2.track_prev_enabled() && stacked_2.track_next_enabled());

        // Compact pill widens to fit the full verse PLUS the top-right `1/4` badge without overlap.
        let badge_w = stacked_1.metrics.compact_badge_w.expect("compact badge width");
        assert!(stacked_1.metrics.pill_width > single.metrics.pill_width);
        assert_eq!(stacked_1.metrics.compact_badge_w, stacked_2.metrics.compact_badge_w);
        assert_eq!(stacked_1.metrics.stepper_w, stacked_2.metrics.stepper_w);

        // Expanded bottom-right switcher sits cleanly to the right of transport controls (even with CC).
        let stepper_w = stacked_1.metrics.stepper_w.expect("expanded stepper width");
        let (stepper_r, prev_t, cnt_t, next_t) = track_switcher_rects(
            stacked_1.metrics.expanded_width,
            stacked_1.metrics.expanded_height,
            stepper_w,
            stacked_1.metrics.stepper_count_w,
        );
        let (prev_n, play_n, cap_n, next_n) = nav_button_rects(
            stacked_1.metrics.expanded_width,
            stacked_1.metrics.expanded_height,
            true,
            stepper_w,
        );
        assert!(prev_n.x >= 14.0);
        assert!(play_n.x > prev_n.x + prev_n.w);
        assert!(cap_n.unwrap().x > play_n.x + play_n.w);
        assert!(
            next_n.x + next_n.w + 9.5 <= stepper_r.x,
            "transport buttons (right={}) must not overlap bottom-right switcher (left={})",
            next_n.x + next_n.w,
            stepper_r.x
        );
        assert!(prev_t.x < cnt_t.x && cnt_t.x + cnt_t.w <= next_t.x);
        assert!(stepper_r.x + stepper_r.w <= stacked_1.metrics.expanded_width - STEPPER_PAD_RIGHT + 0.5);
        assert!(badge_w >= 26.0);

        // Smoke-render compact pill (top-right `1/4` badge) and expanded view (bottom-right `[ ‹ 2/4 › ]`).
        let surf = ImageSurface::create(Format::ARgb32, 560, 240).unwrap();
        let cr = Context::new(&surf).unwrap();
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        let mut motion = Motion::<MediaCardView>::default();
        motion.show_with_dir(
            stacked_1.clone(),
            Stage::Compact,
            stacked_1.target_layout(),
            100,
            false,
            0,
            MediaCardView::same_track,
        );
        let _ = motion.update_counter_label(stacked_1.counter_label(), 0, false);
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            280.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            None,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();
        draw_persistent_chrome(
            &cr,
            &motion.faces[0].card,
            280.0,
            SURFACE_TOP,
            uw,
            uh,
            true,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        motion.show_with_dir(
            stacked_2.clone(),
            Stage::Expanded,
            stacked_2.target_layout(),
            200,
            false,
            1,
            MediaCardView::same_track,
        );
        let _ = motion.update_counter_label(stacked_2.counter_label(), 1, true);
        motion.advance(0.05, false);
        let (uw, uh) = motion.unscaled_size();
        draw_media_face(
            &cr,
            &motion.faces[0],
            true,
            280.0,
            SURFACE_TOP,
            uw,
            uh,
            Instant::now(),
            true,
            None,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();
        draw_persistent_chrome(
            &cr,
            &motion.faces[0].card,
            280.0,
            SURFACE_TOP,
            uw,
            uh,
            true,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();
    }
}

#[cfg(test)]
mod perf_bench {
    use super::*;
    use crate::captions::{Cue, TimedSpan, Timeline};
    use gtk::gdk_pixbuf::Colorspace;
    use std::fs;
    use std::hint::black_box;
    use std::path::Path;

    struct BenchResult {
        name: String,
        iters: usize,
        mean_us: f64,
        median_us: f64,
        p95_us: f64,
        p99_us: f64,
        min_us: f64,
    }

    struct DiffResult {
        name: String,
        width: i32,
        height: i32,
        max_channel_diff: u8,
        mean_abs_diff: f64,
        rmse: f64,
        pct_changed: f64,
    }

    fn summarize(name: String, mut samples: Vec<u128>) -> BenchResult {
        samples.sort_unstable();
        let n = samples.len().max(1);
        let sum: u128 = samples.iter().sum();
        BenchResult {
            name,
            iters: n,
            mean_us: (sum as f64 / n as f64) / 1000.0,
            median_us: samples[n / 2] as f64 / 1000.0,
            p95_us: samples[((n * 95) / 100).min(n - 1)] as f64 / 1000.0,
            p99_us: samples[((n * 99) / 100).min(n - 1)] as f64 / 1000.0,
            min_us: samples[0] as f64 / 1000.0,
        }
    }

    fn run_bench(name: &str, warmup: usize, iters: usize, mut f: impl FnMut(usize)) -> BenchResult {
        for i in 0..warmup {
            f(i);
        }
        let mut samples = Vec::with_capacity(iters);
        for i in 0..iters {
            let t0 = Instant::now();
            f(i);
            samples.push(t0.elapsed().as_nanos());
        }
        summarize(name.to_owned(), samples)
    }

    fn golden(name: &str, surf: &mut ImageSurface, diffs: &mut Vec<DiffResult>) {
        let Ok(dir) = std::env::var("PERF_GOLDEN_DIR") else {
            return;
        };
        let mode = std::env::var("PERF_GOLDEN_MODE").unwrap_or_default();
        surf.flush();
        let (w, h) = (surf.width(), surf.height());
        let stride = surf.stride() as usize;
        let data = surf.data().unwrap();
        let mut packed = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h as usize {
            packed.extend_from_slice(&data[y * stride..y * stride + (w as usize) * 4]);
        }
        let path = Path::new(&dir).join(format!("{name}.raw"));
        if mode == "save" {
            fs::create_dir_all(&dir).unwrap();
            let mut blob = Vec::with_capacity(8 + packed.len());
            blob.extend_from_slice(&w.to_le_bytes());
            blob.extend_from_slice(&h.to_le_bytes());
            blob.extend_from_slice(&packed);
            fs::write(&path, blob).unwrap();
        } else if mode == "compare" {
            let expected =
                fs::read(&path).unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display()));
            let ew = i32::from_le_bytes(expected[0..4].try_into().unwrap());
            let eh = i32::from_le_bytes(expected[4..8].try_into().unwrap());
            assert_eq!((w, h), (ew, eh), "golden size mismatch for {name}");
            let exp = &expected[8..];
            let mut max_diff = 0u8;
            let mut sum_abs = 0u64;
            let mut sum_sq = 0u64;
            let mut changed = 0usize;
            let px_count = (w * h) as usize;
            for p in 0..px_count {
                let b = p * 4;
                let mut any = false;
                for c in 0..4 {
                    let d = packed[b + c].abs_diff(exp[b + c]);
                    if d > 0 {
                        any = true;
                        max_diff = max_diff.max(d);
                        sum_abs += u64::from(d);
                        sum_sq += u64::from(d) * u64::from(d);
                    }
                }
                if any {
                    changed += 1;
                }
            }
            let ch = (px_count * 4) as f64;
            diffs.push(DiffResult {
                name: name.to_owned(),
                width: w,
                height: h,
                max_channel_diff: max_diff,
                mean_abs_diff: sum_abs as f64 / ch,
                rmse: (sum_sq as f64 / ch).sqrt(),
                pct_changed: (changed as f64 / px_count as f64) * 100.0,
            });
        }
    }

    fn synth_cover(size: i32) -> Pixbuf {
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        for y in 0..size {
            for x in 0..size {
                rgba.push(((x * 255) / size) as u8);
                rgba.push(((y * 255) / size) as u8);
                rgba.push(140);
                rgba.push(255);
            }
        }
        Pixbuf::from_bytes(
            &glib::Bytes::from_owned(rgba),
            Colorspace::Rgb,
            true,
            8,
            size,
            size,
            size * 4,
        )
    }

    fn timed_karaoke_timeline() -> Rc<Timeline> {
        let cues = vec![
            Cue {
                start_us: 0,
                end_us: 4_000_000,
                text: "Walking down the quiet neon boulevard tonight".into(),
                spans: vec![
                    TimedSpan { start_us: 0, end_us: 800_000, bytes: 0..7 },
                    TimedSpan { start_us: 800_000, end_us: 1_500_000, bytes: 8..12 },
                    TimedSpan { start_us: 1_500_000, end_us: 2_300_000, bytes: 13..16 },
                    TimedSpan { start_us: 2_300_000, end_us: 3_100_000, bytes: 17..27 },
                    TimedSpan { start_us: 3_100_000, end_us: 4_000_000, bytes: 28..45 },
                ],
            },
            Cue {
                start_us: 4_200_000,
                end_us: 9_000_000,
                text: "Shadows trace the silver water under midnight skies".into(),
                spans: vec![
                    TimedSpan { start_us: 4_200_000, end_us: 5_200_000, bytes: 0..7 },
                    TimedSpan { start_us: 5_200_000, end_us: 6_200_000, bytes: 8..13 },
                    TimedSpan { start_us: 6_200_000, end_us: 7_400_000, bytes: 14..24 },
                    TimedSpan { start_us: 7_400_000, end_us: 9_000_000, bytes: 25..50 },
                ],
            },
            Cue {
                start_us: 9_200_000,
                end_us: 14_000_000,
                text: "Hold on".into(),
                spans: vec![],
            },
        ];
        Rc::new(Timeline::new(cues).unwrap())
    }

    fn render_jamewi_frame(
        surf: &ImageSurface,
        scale: f64,
        logical_w: f64,
        now: Instant,
        motion: &Motion<MediaCardView>,
        palette: &Palette,
        material: Material,
        font: &str,
    ) {
        let cr = Context::new(surf).unwrap();
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.set_operator(cairo::Operator::Over);

        let _guard = RasterScaleGuard::new(scale);
        if motion.pose().open <= 0.002 {
            return;
        }
        configure_crisp_context(&cr);
        cr.scale(scale, scale);
        let frame = Frame { motion, now, animate: true, scrub: None, palette, material, font };
        frame.paint(&cr, logical_w * 0.5).unwrap();
    }

    /// Every frame of the island through all its stages, with its drawing time.
    fn lens_frames(scale: f64, mut each: impl FnMut(&str, &Motion<MediaCardView>, &mut ImageSurface, f64)) {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material { translucency: 60, compositor_blur: true, high_contrast: false };
        let now = Instant::now();
        let card = |key: &str, title: &str, lyrics: bool| {
            let mut card = MediaCardView {
                track_key: key.into(),
                stack_pos: (0, 2),
                player_name: "Player".into(),
                title: title.into(),
                captions: lyrics.then(timed_karaoke_timeline),
                plain_lyrics: None,
                caption_track_badge: None,
                caption_track_label: None,
                icon: TrackIcon::Cover(synth_cover(112)),
                playing: true,
                can_go_previous: true,
                can_go_next: true,
                can_toggle_play: true,
                can_seek: true,
                length_us: Some(180_000_000),
                base_position_us: 6_500_000,
                position_anchor: now,
                rate: 0.0,
                displayed_pos_secs: 6,
                displayed_cue_index: lyrics.then_some(1),
                timer_text: String::from("0:06/3:00"),
                metrics: default_media_metrics(),
            };
            card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
            card
        };
        let (first, second) = (card("a", "Midnight Boulevard", false), card("b", "Silver Water", true));
        let (w, h) = ((700.0 * scale) as i32, (260.0 * scale) as i32);
        let mut surface = ImageSurface::create(Format::ARgb32, w, h).unwrap();
        let mut motion = Motion::<MediaCardView>::default();
        for (what, stage, card) in [
            ("appear", Some(Stage::Compact), &first),
            ("open", Some(Stage::Expanded), &first),
            ("switch", Some(Stage::Expanded), &second),
            ("collapse", Some(Stage::Compact), &second),
            ("reopen", Some(Stage::Expanded), &second),
            ("minimize", Some(Stage::Minimized), &second),
            ("return", Some(Stage::Expanded), &second),
            ("close", None, &second),
        ] {
            match stage {
                Some(stage) => {
                    let layout = card.target_layout();
                    motion.show(card.clone(), stage, layout, 1, true, MediaCardView::same_track);
                    motion.update_lyric_target(card.captions.is_some().then_some(1), false);
                }
                None => {
                    motion.close(true);
                }
            }
            for frame in 0..400 {
                let moving = motion.advance(1.0 / 144.0, false);
                let started = Instant::now();
                render_jamewi_frame(
                    &surface, scale, f64::from(w) / scale, now, &motion, &palette, material, font,
                );
                each(what, &motion, &mut surface, started.elapsed().as_secs_f64() * 1000.0);
                if !moving {
                    break;
                }
                assert!(frame < 399, "{what} never came to rest");
            }
        }
        assert!(motion.is_hidden_at_rest());
    }

    #[test]
    fn moving_glass_hands_over_to_the_resting_shell_without_a_visible_step() {
        for scale in [1.0, 1.2] {
            let mut previous: Option<(bool, Vec<u8>)> = None;
            let mut handovers = 0;
            lens_frames(scale, |what, motion, surface, _| {
                let rests = motion.lift() == 0.0;
                let pixels = surface.data().unwrap().to_vec();
                if let Some((rested, before)) = &previous
                    && !*rested
                    && rests
                {
                    let step = before.iter().zip(&pixels).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                    assert!(step <= 36, "{what} at {scale}x jumps by {step} when it comes to rest");
                    handovers += 1;
                }
                previous = Some((rests, pixels));
            });
            assert!(handovers >= 7, "{handovers}");
        }
    }

    #[test]
    fn repainting_only_what_moved_covers_every_changed_pixel() {
        let scale = 1.2;
        let mut previous: Option<(Vec<u8>, Option<(i32, i32, i32, i32)>)> = None;
        lens_frames(scale, |what, motion, surface, _| {
            let area = Island::shell_widget_rect(motion, surface.width(), surface.height(), scale);
            let stride = surface.stride() as usize;
            let pixels = surface.data().unwrap().to_vec();
            if let Some((before, earlier)) = &previous {
                for (i, (a, b)) in before.iter().zip(&pixels).enumerate() {
                    let (x, y) = ((i % stride / 4) as i32, (i / stride) as i32);
                    let inside = [area, *earlier]
                        .iter()
                        .flatten()
                        .any(|r| x >= r.0 && y >= r.1 && x < r.2 && y < r.3);
                    assert!(a == b || inside, "{what}: pixel {x},{y} changed outside the repaint");
                }
            }
            previous = Some((pixels, area));
        });
    }

    /// Plays a song at 144 frames per second: in the pill, in the open player, while the reader
    /// scrolls away and back, and in the pill again.
    fn lyric_frames(scale: f64, mut each: impl FnMut(&Motion<MediaCardView>, &LiveParts, Instant, bool, (i32, i32))) {
        const FONT: &str = "Sans";
        let words = |start: u64, text: &str, ms: &[u64]| {
            let (mut at, mut byte) = (start * 1000, 0);
            let spans: Vec<_> = text
                .split(' ')
                .zip(ms)
                .map(|(word, ms)| {
                    let from = at;
                    at += ms * 1000;
                    byte += word.len() + 1;
                    TimedSpan { start_us: from, end_us: at, bytes: byte - word.len() - 1..byte - 1 }
                })
                .collect();
            Cue { start_us: start * 1000, end_us: at, text: text.into(), spans }
        };
        let song = Timeline::new(vec![
            words(300, "Follow the light", &[500, 300, 1500]),
            words(2600, "Over the water that carries every voice", &[300, 200, 700, 200, 400, 300, 700]),
            words(5600, "Drift with the tide tonight", &[500, 200, 200, 800, 1700]),
            words(9000, "Stars on the glow", &[300, 300, 200, 1200]),
            words(13500, "Hold on until the dawn", &[500, 500, 400, 200, 1800]),
        ]);
        let start = Instant::now();
        let mut card = MediaCardView {
            track_key: "song".into(),
            stack_pos: (0, 1),
            player_name: "Player".into(),
            title: "Light on the Water".into(),
            captions: Some(Rc::new(song.unwrap().with_pauses())),
            plain_lyrics: None,
            caption_track_badge: None,
            caption_track_label: None,
            icon: TrackIcon::Cover(synth_cover(112)),
            playing: true,
            can_go_previous: true,
            can_go_next: true,
            can_toggle_play: true,
            can_seek: true,
            length_us: Some(180_000_000),
            base_position_us: 0,
            position_anchor: start,
            rate: 1.0,
            displayed_pos_secs: 0,
            displayed_cue_index: Some(0),
            timer_text: String::from("0:00/3:00"),
            metrics: default_media_metrics(),
        };
        card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, FONT);
        let layout = card.target_layout();
        let rows = card.captions.as_ref().unwrap().rows().len();
        let size = ((700.0 * scale) as i32, (280.0 * scale) as i32);
        let mut motion = Motion::<MediaCardView>::default();
        let live = LiveParts::default();
        let open = |motion: &mut Motion<MediaCardView>, stage| {
            let card = motion.faces.last().map_or_else(|| card.clone(), |f| f.card.clone());
            motion.show(card, stage, layout, 1, true, MediaCardView::same_track);
        };
        open(&mut motion, Stage::Compact);
        for frame in 0..18 * 144 {
            let now = start + std::time::Duration::from_micros(frame * 1_000_000 / 144);
            let mut events = true;
            match frame as f64 / 144.0 {
                t if t == 5.0 => open(&mut motion, Stage::Expanded),
                t if [9.5, 9.75, 10.0].contains(&t) => { motion.browse_lyrics(-1.0, rows, true); }
                t if t == 11.0 => { motion.browse_lyrics(0.4, rows, true); }
                t if [11.5, 11.75, 12.0, 12.25].contains(&t) => { motion.browse_lyrics(1.0, rows, true); }
                t if t == 14.5 => { motion.browse_lyrics(-2.0, rows, true); }
                t if t == 15.5 => open(&mut motion, Stage::Compact),
                _ => events = false,
            }
            let face = motion.faces.last_mut().unwrap();
            let changed = face.card.sync_live_clock(now, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, FONT);
            let (progress, row) = (face.card.live_progress(now), face.card.lyric_row(face.card.position_us(now)));
            motion.update_progress_target(progress, true, false);
            motion.update_lyric_target(row, true);
            motion.advance(1.0 / 144.0, true);
            live.follow(&motion, now);
            each(&motion, &live, now, changed || events, size);
        }
        assert_eq!(motion.browsed_row(), None);
    }

    fn paint_lyric_frame(surface: &ImageSurface, scale: f64, motion: &Motion<MediaCardView>, now: Instant, areas: Option<[Option<Rect>; 2]>) {
        let cr = Context::new(surface).unwrap();
        if let Some(areas) = areas {
            for r in areas.into_iter().flatten() {
                let (x0, y0, x1, y1) = widget_rect(r, scale, surface.width(), surface.height()).unwrap();
                cr.rectangle(f64::from(x0), f64::from(y0), f64::from(x1 - x0), f64::from(y1 - y0));
            }
            cr.clip();
        }
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.set_operator(cairo::Operator::Over);
        let _guard = RasterScaleGuard::new(scale);
        if motion.pose().open <= 0.002 {
            return;
        }
        configure_crisp_context(&cr);
        cr.scale(scale, scale);
        let frame = Frame { motion, now, animate: true, scrub: None, palette: &Palette::default(), material: GLASS, font: "Sans" };
        frame.paint(&cr, f64::from(surface.width()) / scale * 0.5).unwrap();
    }

    const GLASS: Material = Material { translucency: 60, compositor_blur: true, high_contrast: false };

    #[test]
    fn painting_only_the_lyrics_and_the_bar_gives_the_same_frames() {
        let scale = 1.2;
        let mut kept: Option<ImageSurface> = None;
        let (mut frame, mut alone) = (0, 0);
        lyric_frames(scale, |motion, live, now, changed, (w, h)| {
            frame += 1;
            let center = f64::from(w) / scale * 0.5;
            let areas = live.areas(motion, center, &Palette::default(), GLASS).filter(|_| !changed);
            let kept = kept.get_or_insert_with(|| ImageSurface::create(Format::ARgb32, w, h).unwrap());
            paint_lyric_frame(kept, scale, motion, now, areas);
            if areas.is_none() {
                return;
            }
            alone += 1;
            // A whole frame takes long, so look at some of them, and at every one near a change.
            if frame % 5 != 0 && frame % 144 > 12 {
                return;
            }
            let mut whole = ImageSurface::create(Format::ARgb32, w, h).unwrap();
            karaoke::clear_cache();
            paint_lyric_frame(&whole, scale, motion, now, None);
            let (kept, whole) = (kept.data().unwrap(), whole.data().unwrap());
            if let Some(i) = kept.iter().zip(whole.iter()).position(|(a, b)| a.abs_diff(*b) > 1) {
                let i = i as i32 / 4;
                panic!("frame {frame}: pixel {},{} is out of date", i % w, i / w);
            }
        });
        assert!(alone * 100 > frame * 70, "{alone} of {frame} frames painted only their moving parts");
    }

    #[test]
    #[ignore]
    fn lyric_frame_times() {
        for scale in [1.0, 1.2, 2.0] {
            // Pill, player, scrolling by hand, opening and closing.
            let mut times: [Vec<f64>; 4] = Default::default();
            for _ in 0..3 {
                karaoke::clear_cache();
                let mut surface = None;
                lyric_frames(scale, |motion, live, now, changed, (w, h)| {
                    let surface = surface.get_or_insert_with(|| ImageSurface::create(Format::ARgb32, w, h).unwrap());
                    let started = Instant::now();
                    let center = f64::from(w) / scale * 0.5;
                    let areas = live.areas(motion, center, &Palette::default(), GLASS).filter(|_| !changed);
                    paint_lyric_frame(surface, scale, motion, now, areas);
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    let open = motion.expand_blend();
                    times[if motion.browsed_row().is_some() { 2 } else if open > 0.0 && open < 1.0 { 3 } else { open as usize }].push(ms);
                });
            }
            for (name, times) in ["pill", "player", "scrolling", "opening"].iter().zip(&mut times) {
                times.sort_by(f64::total_cmp);
                let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
                println!(
                    "scale {scale} {name:9} median {:.3} ms, 99% under {:.3} ms, worst {:.3} ms over {} frames",
                    at(0.5), at(0.99), at(1.0), times.len()
                );
            }
        }
    }

    #[test]
    #[ignore]
    fn lens_frame_times() {
        for scale in [1.0, 1.2, 2.0] {
            let mut times = Vec::new();
            for _ in 0..3 {
                lens_frames(scale, |_, _, _, ms| times.push(ms));
            }
            times.sort_by(f64::total_cmp);
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
            println!(
                "scale {scale}: mean {mean:.2} ms, 99% under {:.2} ms, worst {:.2} ms over {} frames",
                at(0.99),
                at(1.0),
                times.len()
            );
        }
    }

    #[test]
    #[ignore]
    fn perf_bench_suite() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        let logical_w = 1240.0;
        let logical_h = 243.0;
        let cover = synth_cover(112);
        let timeline = timed_karaoke_timeline();
        let mut results = Vec::new();
        let mut diffs = Vec::new();

        for (scale_tag, scale) in [("1x", 1.0_f64), ("1.2x", 1.2_f64), ("2x", 2.0_f64)] {
            let px_w = (logical_w * scale) as i32;
            let px_h = (logical_h * scale) as i32;
            let surf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();
            let mut gsurf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();
            let anchor = Instant::now();

            // 1. compact_karaoke_cover_silk
            {
                let mut card = MediaCardView {
                    track_key: "bench::1".into(),
                    stack_pos: (0, 1),
                    player_name: "Spotify".into(),
                    title: "Midnight Boulevard".into(),
                    captions: Some(timeline.clone()),
                    plain_lyrics: None,
                    caption_track_badge: None,
                    caption_track_label: None,
                    icon: TrackIcon::Cover(cover.clone()),
                    playing: true,
                    can_go_previous: true,
                    can_go_next: true,
                    can_toggle_play: true,
                    can_seek: true,
                    length_us: Some(180_000_000),
                    base_position_us: 6_500_000,
                    position_anchor: anchor,
                    rate: 0.0,
                    displayed_pos_secs: 6,
                    displayed_cue_index: Some(1),
                    timer_text: String::from("0:06/3:00"),
                    metrics: default_media_metrics(),
                };
                card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let l = card.target_layout();
                let mut motion = Motion::<MediaCardView>::default();
                motion.show(card, Stage::Compact, l, 10, false, MediaCardView::same_track);
                let _ = motion.update_lyric_target(Some(1), false);
                let name = format!("compact_karaoke_cover_silk_{scale_tag}");
                results.push(run_bench(&name, 20, 300, |_| {
                    motion.advance(1.0 / 144.0, true);
                    render_jamewi_frame(&surf, scale, logical_w, anchor, &motion, &palette, material, font);
                }));
                let mut gm = Motion::<MediaCardView>::default();
                let mut gc = motion.faces[0].card.clone();
                gc.metrics = measure_media_card(&gc, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let gl = gc.target_layout();
                gm.show(gc, Stage::Compact, gl, 10, false, MediaCardView::same_track);
                let _ = gm.update_lyric_target(Some(1), false);
                gm.advance(0.15, true);
                render_jamewi_frame(&gsurf, scale, logical_w, anchor, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 2. expanded_karaoke_reel_cover_cc_stack
            {
                let mut card = MediaCardView {
                    track_key: "bench::2".into(),
                    stack_pos: (1, 4),
                    player_name: "Spotify".into(),
                    title: "Midnight Boulevard (Extended)".into(),
                    captions: Some(timeline.clone()),
                    plain_lyrics: None,
                    caption_track_badge: Some("EN".into()),
                    caption_track_label: Some("English".into()),
                    icon: TrackIcon::Cover(cover.clone()),
                    playing: true,
                    can_go_previous: true,
                    can_go_next: true,
                    can_toggle_play: true,
                    can_seek: true,
                    length_us: Some(180_000_000),
                    base_position_us: 6_500_000,
                    position_anchor: anchor,
                    rate: 0.0,
                    displayed_pos_secs: 6,
                    displayed_cue_index: Some(1),
                    timer_text: String::from("0:06/3:00"),
                    metrics: default_media_metrics(),
                };
                card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let l = card.target_layout();
                let mut motion = Motion::<MediaCardView>::default();
                motion.show(card, Stage::Expanded, l, 20, false, MediaCardView::same_track);
                let _ = motion.update_lyric_target(Some(1), false);
                let name = format!("expanded_karaoke_reel_cover_cc_stack_{scale_tag}");
                results.push(run_bench(&name, 20, 250, |_| {
                    motion.advance(1.0 / 144.0, true);
                    render_jamewi_frame(&surf, scale, logical_w, anchor, &motion, &palette, material, font);
                }));
                let mut gm = Motion::<MediaCardView>::default();
                let gc = motion.faces[0].card.clone();
                let gl = gc.target_layout();
                gm.show(gc, Stage::Expanded, gl, 20, false, MediaCardView::same_track);
                let _ = gm.update_lyric_target(Some(1), false);
                gm.advance(0.15, true);
                render_jamewi_frame(&gsurf, scale, logical_w, anchor, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 3. expanded_plain_lyrics_20lines
            {
                let lyrics_text: String = (0..20)
                    .map(|i| format!("Verse line {i}: drifting softly under streetlamp glow in midnight rain.\n"))
                    .collect();
                let plain = Rc::new(PlainLyrics::new(lyrics_text.into()));
                let mut card = MediaCardView {
                    track_key: "bench::3".into(),
                    stack_pos: (0, 1),
                    player_name: "Firefox".into(),
                    title: "Rainy Streetlight".into(),
                    captions: None,
                    plain_lyrics: Some(plain),
                    caption_track_badge: None,
                    caption_track_label: None,
                    icon: TrackIcon::Cover(cover.clone()),
                    playing: true,
                    can_go_previous: true,
                    can_go_next: true,
                    can_toggle_play: true,
                    can_seek: true,
                    length_us: Some(210_000_000),
                    base_position_us: 40_000_000,
                    position_anchor: anchor,
                    rate: 0.0,
                    displayed_pos_secs: 40,
                    displayed_cue_index: None,
                    timer_text: String::from("0:40/3:30"),
                    metrics: default_media_metrics(),
                };
                card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let l = card.target_layout();
                let mut motion = Motion::<MediaCardView>::default();
                motion.show(card, Stage::Expanded, l, 30, false, MediaCardView::same_track);
                let name = format!("expanded_plain_lyrics_20lines_{scale_tag}");
                results.push(run_bench(&name, 20, 250, |_| {
                    motion.advance(1.0 / 144.0, true);
                    render_jamewi_frame(&surf, scale, logical_w, anchor, &motion, &palette, material, font);
                }));
                let mut gm = Motion::<MediaCardView>::default();
                let gc = motion.faces[0].card.clone();
                let gl = gc.target_layout();
                gm.show(gc, Stage::Expanded, gl, 30, false, MediaCardView::same_track);
                gm.advance(0.15, true);
                render_jamewi_frame(&gsurf, scale, logical_w, anchor, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 4. compact_expanded_morph
            {
                let mut card = MediaCardView {
                    track_key: "bench::4".into(),
                    stack_pos: (0, 2),
                    player_name: "Spotify".into(),
                    title: "Midnight Boulevard".into(),
                    captions: Some(timeline.clone()),
                    plain_lyrics: None,
                    caption_track_badge: Some("EN".into()),
                    caption_track_label: Some("English".into()),
                    icon: TrackIcon::Cover(cover.clone()),
                    playing: true,
                    can_go_previous: true,
                    can_go_next: true,
                    can_toggle_play: true,
                    can_seek: true,
                    length_us: Some(180_000_000),
                    base_position_us: 6_500_000,
                    position_anchor: anchor,
                    rate: 0.0,
                    displayed_pos_secs: 6,
                    displayed_cue_index: Some(1),
                    timer_text: String::from("0:06/3:00"),
                    metrics: default_media_metrics(),
                };
                card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let l = card.target_layout();
                let name = format!("compact_expanded_morph_{scale_tag}");
                results.push(run_bench(&name, 15, 220, |i| {
                    let mut m = Motion::<MediaCardView>::default();
                    m.show(card.clone(), Stage::Compact, l, 10, false, MediaCardView::same_track);
                    m.show(card.clone(), Stage::Expanded, l, 20, true, MediaCardView::same_track);
                    m.advance(0.02 + (i % 15) as f64 * 0.01, true);
                    render_jamewi_frame(&surf, scale, logical_w, anchor, &m, &palette, material, font);
                }));
                let mut gm = Motion::<MediaCardView>::default();
                gm.show(card.clone(), Stage::Compact, l, 10, false, MediaCardView::same_track);
                gm.show(card, Stage::Expanded, l, 20, true, MediaCardView::same_track);
                gm.advance(0.08, true);
                render_jamewi_frame(&gsurf, scale, logical_w, anchor, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 5. verse_shrink_transition
            {
                let cues = vec![
                    Cue {
                        start_us: 0,
                        end_us: 3_000_000,
                        text: "Walking down the midnight avenue while neon reflections shimmer across the rain".into(),
                        spans: vec![],
                    },
                    Cue {
                        start_us: 3_000_000,
                        end_us: 6_000_000,
                        text: "Hold on".into(),
                        spans: vec![],
                    },
                ];
                let tl = Rc::new(Timeline::new(cues).unwrap());
                let mut card = MediaCardView {
                    track_key: "bench::5".into(),
                    stack_pos: (0, 1),
                    player_name: "Spotify".into(),
                    title: "Track".into(),
                    captions: Some(tl),
                    plain_lyrics: None,
                    caption_track_badge: None,
                    caption_track_label: None,
                    icon: TrackIcon::Cover(cover.clone()),
                    playing: false,
                    can_go_previous: false,
                    can_go_next: false,
                    can_toggle_play: true,
                    can_seek: true,
                    length_us: Some(60_000_000),
                    base_position_us: 1_000_000,
                    position_anchor: anchor,
                    rate: 0.0,
                    displayed_pos_secs: 1,
                    displayed_cue_index: Some(0),
                    timer_text: String::from("0:01/1:00"),
                    metrics: default_media_metrics(),
                };
                card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let l_wide = card.target_layout();
                card.base_position_us = 4_000_000;
                card.displayed_cue_index = Some(1);
                card.metrics = measure_media_card(&card, BASE_PANEL_WIDTH, MAX_VERSE_WIDTH, font);
                let l_short = card.target_layout();
                let name = format!("verse_shrink_transition_{scale_tag}");
                results.push(run_bench(&name, 15, 220, |i| {
                    let mut m = Motion::<MediaCardView>::default();
                    m.show(card.clone(), Stage::Compact, l_wide, 10, false, MediaCardView::same_track);
                    let _ = m.update_lyric_target(Some(0), false);
                    m.show(card.clone(), Stage::Compact, l_short, 20, true, MediaCardView::same_track);
                    let _ = m.update_lyric_target(Some(1), true);
                    m.advance(0.01 + (i % 15) as f64 * 0.01, true);
                    render_jamewi_frame(&surf, scale, logical_w, anchor, &m, &palette, material, font);
                }));
            }
        }

        // Micro-bench: timeline_shifted_2000_cues
        {
            let cues: Vec<Cue> = (0..2000)
                .map(|i| Cue {
                    start_us: (i as u64) * 1_000_000 + 500_000,
                    end_us: (i as u64) * 1_000_000 + 950_000,
                    text: format!("Subtitle line {i}"),
                    spans: vec![],
                })
                .collect();
            let tl = Rc::new(Timeline::new(cues).unwrap());
            results.push(run_bench("timeline_shifted_2000_cues", 10, 200, |i| {
                let shifted = tl.shifted(if i % 2 == 0 { 250_000 } else { -250_000 });
                black_box(shifted.map(|t| t.len()));
            }));
        }

        let mut json = String::from("{\n  \"project\": \"JAMeWi\",\n  \"benchmarks\": [\n");
        for (i, r) in results.iter().enumerate() {
            let fps_med = if r.median_us > 0.0 { 1_000_000.0 / r.median_us } else { 0.0 };
            println!(
                "BENCH JAMeWi {} iters={} mean={:.2}us median={:.2}us p95={:.2}us p99={:.2}us fps_med={:.1}",
                r.name, r.iters, r.mean_us, r.median_us, r.p95_us, r.p99_us, fps_med
            );
            if i > 0 {
                json.push_str(",\n");
            }
            json.push_str(&format!(
                "    {{\"name\":\"{}\",\"iters\":{},\"mean_us\":{:.3},\"median_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3},\"min_us\":{:.3}}}",
                r.name, r.iters, r.mean_us, r.median_us, r.p95_us, r.p99_us, r.min_us
            ));
        }
        json.push_str("\n  ],\n  \"golden_diffs\": [\n");
        for (i, d) in diffs.iter().enumerate() {
            println!(
                "GOLDEN JAMeWi {} {}x{} max_diff={} mean_abs={:.4} rmse={:.4} pct_changed={:.3}%",
                d.name, d.width, d.height, d.max_channel_diff, d.mean_abs_diff, d.rmse, d.pct_changed
            );
            if i > 0 {
                json.push_str(",\n");
            }
            json.push_str(&format!(
                "    {{\"name\":\"{}\",\"width\":{},\"height\":{},\"max_channel_diff\":{},\"mean_abs_diff\":{:.6},\"rmse\":{:.6},\"pct_changed\":{:.4}}}",
                d.name, d.width, d.height, d.max_channel_diff, d.mean_abs_diff, d.rmse, d.pct_changed
            ));
        }
        json.push_str("\n  ]\n}\n");
        if let Ok(out) = std::env::var("PERF_BENCH_OUT") {
            if let Some(p) = Path::new(&out).parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(&out, json).unwrap();
        }
    }
}
