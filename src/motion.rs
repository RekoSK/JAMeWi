//! Dynamic Island spring choreography, dual-island horizontal slot sync, and ReCircles glass
//! material model for JAMeWi:
//! 1. Circle music/cover icon pop-in (`50 × 50`, `r = 25`),
//! 2. Horizontal X-axis scale-up into the compact media pill (`W × 50`, `r = 25`),
//! 3. Hover-triggered continuous in-place morph into the enlarged media widget (`W_big × 114`, `r = 24`)
//!    with transport controls (`Previous`, `Play/Pause`, `Next`) and top-right `Minimize`,
//! 4. Top-edge minimized pill (`108 × 14` visible lip flush with `y = 0`) that expands back to
//!    Full View on hover and returns to the normal Dynamic Island pill on unhover,
//! 5. Critically damped lateral shift when JANODI and JAMeWi are visible simultaneously.
use std::f64::consts::{FRAC_PI_2, PI};

use gtk::cairo::{self, Context, FillRule, LineJoin, RectangleInt};
#[cfg(test)]
use gtk::cairo::Region;
use reko_lib::appearance::{lerp_rgb, Palette, Rgb};
use reko_lib::island_peer::{
    Dock,
    compute_multi_exit_circle_x_offset, compute_multi_placement, slide_tuning, IslandRole,
    IslandSlotState, PeerSlot, PlacementConfig,
};
use reko_lib::lens::{Lift, Shape, SpringTuning, GATHER, SPREAD};
use reko_lib::silk_progress::{SilkFlow, SilkMotion};
use reko_lib::wayland_blur::RegionScratch;
#[cfg(test)]
use reko_lib::wayland_blur::clamped_rounded_rect_region;

pub use reko_lib::appearance::Material;
pub use reko_lib::island_peer::{
    CIRCLE_RADIUS, CIRCLE_SIZE, ISLAND_GAP, MINIMIZED_HEIGHT, MINIMIZED_TOP_Y, MINIMIZED_WIDTH,
    SURFACE_TOP, UNDER_MINIMIZED_TOP,
};
#[cfg(test)]
use reko_lib::island_peer::MINIMIZED_VISIBLE_HEIGHT;
pub use reko_lib::motion::{lerp, smoothstep, Spring};

use crate::mpris::Stage;

pub const EXPANDED_HEIGHT: f64 = 114.0;
pub const EXPANDED_LYRICS_HEIGHT: f64 = 212.0;
pub const EXPANDED_RADIUS: f64 = 24.0;

pub const MINIMIZED_RADIUS: f64 = MINIMIZED_HEIGHT * 0.5;

pub const PILL_ICON_SIZE: f64 = 38.0;
pub const PILL_ICON_PAD: f64 = (CIRCLE_SIZE - PILL_ICON_SIZE) * 0.5; // 6.0 -> concentric r = 19.0
pub const EXPANDED_ICON_SIZE: f64 = 54.0;
pub const EXPANDED_ICON_PAD: f64 = 12.0; // concentric r = 12.0

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlId {
    Progress,
    Shell,
    Minimize,
    Prev,
    PlayPause,
    Next,
    Captions,
    LyricPrev,
    LyricNext,
    /// The line in the middle, while the reader scrolls through the lyrics.
    LyricHere,
    TrackPrev,
    TrackNext,
}

/// Beat during which the circular music icon pops in before scaling up along X.
pub const PILL_EXPAND_DELAY: f64 = 0.145;
/// Brief beat at the 50 × 50 icon-only circle on exit before popping out and disappearing.
pub const CIRCLE_EXIT_HOLD: f64 = 0.065;
/// Outgoing soundtrack face fade-out duration during an in-place track switch (`85ms`).
pub const CONTENT_FADE_OUT_DUR: f64 = 0.085;
/// Incoming soundtrack face ease-out fade-in duration once outgoing clears (`145ms`).
pub const CONTENT_FADE_IN_DUR: f64 = 0.145;
/// Crisp directional roll duration for counter transitions (`1/2` -> `2/2`, `165ms`).
pub const COUNTER_ROLL_DUR: f64 = 0.165;
/// Pace of a change of lyric rows, critically damped (~85% by 200ms). It starts ahead of the line.
const LYRIC_SCROLL_OMEGA: f64 = 17.0;
/// Pace at which the rows below follow the one in the middle.
const LYRIC_TRAIL_OMEGA: f64 = 30.0;
/// Pace at which the lyrics follow the reader's hand.
const BROWSE_OMEGA: f64 = 32.0;
/// Seconds without scrolling after which the nearest line moves to the middle.
const BROWSE_REST: f64 = 0.16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IconPose {
    pub x: f64,
    pub y: f64,
    pub size: f64,
    pub radius: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShellPose {
    pub x_offset: f64,
    pub width: f64,
    pub height: f64,
    pub radius: f64,
    pub top_y: f64,
    pub pop_scale: f64,
    pub open: f64,
}

/// Distance and strength of each step of the shell's drop shadow.
pub const SHADOW_STEPS: [(f64, f64); 3] = [(1.4, 0.85), (4.0, 0.50), (6.6, 0.18)];

/// Colour, opacity and width of the shell's hairline.
pub fn shell_rim(palette: &Palette, material: Material, hover_blend: f64) -> (Rgb, f64, f64) {
    let rim = lerp_rgb(palette.rim_stroke(), palette.text_primary, 0.18 * hover_blend);
    if material.high_contrast {
        (rim, 1.0, 1.8)
    } else {
        (rim, 0.45 + 0.15 * hover_blend, 1.0)
    }
}

/// Size of a control under the pointer. `full` is its scale when held down, and the release
/// swings a little past its resting size.
pub fn press_scale(full: f64, press: f64) -> f64 {
    1.0 - (1.0 - full) * 1.35 * press
}

impl ShellPose {
    pub const HIDDEN: Self = Self {
        x_offset: 0.0,
        width: CIRCLE_SIZE,
        height: CIRCLE_SIZE,
        radius: CIRCLE_RADIUS,
        top_y: SURFACE_TOP,
        pop_scale: 0.64,
        open: 0.0,
    };

    /// Draws the ReCircles glass shell, stepped exterior drop shadow, and rim highlight.
    pub fn draw_shell(
        &self,
        cr: &Context,
        screen_center_x: f64,
        palette: &Palette,
        material: Material,
        hover_blend: f64,
    ) -> Result<(), cairo::Error> {
        if self.open <= 0.002 {
            return Ok(());
        }
        let shell_alpha = smoothstep(0.0, 0.28, self.open);
        let center_x = screen_center_x + self.x_offset;
        let x = center_x - self.width * 0.5;
        let y = self.top_y;
        let w = self.width;
        let h = self.height;
        let r = self.radius.min(w * 0.5).min(h * 0.5);

        let fill_rgb = palette.ring_fill();
        let fill_alpha = material.panel_opacity() * shell_alpha;
        let (rim, rim_alpha, rim_line_w) = shell_rim(palette, material, hover_blend);

        let mat = cr.matrix();
        let can_cache = self.open >= 0.998
            && mat.xy().abs() < 1e-6
            && mat.yx().abs() < 1e-6
            && mat.xx() > 0.05
            && mat.yy() > 0.05;
        if can_cache {
            #[derive(Clone, Copy, PartialEq, Eq)]
            struct ShellCacheKey {
                x_sub: u64,
                y_sub: u64,
                w: u64,
                h: u64,
                r: u64,
                fill_rgb: (u64, u64, u64),
                fill_alpha: u64,
                rim_rgb: (u64, u64, u64),
                rim_alpha: u64,
                rim_w: u64,
                shadow_rgb: (u64, u64, u64),
                shell_alpha: u64,
                eff_sx: u64,
                eff_sy: u64,
            }
            thread_local! {
                static SHELL_CACHE: std::cell::RefCell<Vec<(ShellCacheKey, gtk::cairo::ImageSurface)>> =
                    const { std::cell::RefCell::new(Vec::new()) };
            }
            const PAD: f64 = 16.0;
            let (dsx, dsy) = cr.target().device_scale();
            let eff_sx = mat.xx() * if dsx.is_finite() && dsx > 0.05 { dsx } else { 1.0 };
            let eff_sy = mat.yy() * if dsy.is_finite() && dsy > 0.05 { dsy } else { 1.0 };
            // Whole pixels at every scale, so the copy lands exactly where the shell was asked for.
            let (pad_x, pad_y) = ((PAD * eff_sx).ceil() / eff_sx, (PAD * eff_sy).ceil() / eff_sy);
            let x_floor = (x * eff_sx).floor() / eff_sx;
            let y_floor = (y * eff_sy).floor() / eff_sy;
            let x_sub = x - x_floor;
            let y_sub = y - y_floor;
            let key = ShellCacheKey {
                x_sub: x_sub.to_bits(),
                y_sub: y_sub.to_bits(),
                w: w.to_bits(),
                h: h.to_bits(),
                r: r.to_bits(),
                fill_rgb: (fill_rgb.0.to_bits(), fill_rgb.1.to_bits(), fill_rgb.2.to_bits()),
                fill_alpha: fill_alpha.to_bits(),
                rim_rgb: (rim.0.to_bits(), rim.1.to_bits(), rim.2.to_bits()),
                rim_alpha: rim_alpha.to_bits(),
                rim_w: rim_line_w.to_bits(),
                shadow_rgb: (
                    palette.shadow.0.to_bits(),
                    palette.shadow.1.to_bits(),
                    palette.shadow.2.to_bits(),
                ),
                shell_alpha: shell_alpha.to_bits(),
                eff_sx: eff_sx.to_bits(),
                eff_sy: eff_sy.to_bits(),
            };
            let surf = SHELL_CACHE.with(|cache| -> Result<gtk::cairo::ImageSurface, cairo::Error> {
                let mut vec = cache.borrow_mut();
                if let Some(pos) = vec.iter().position(|(k, _)| *k == key) {
                    if pos > 0 {
                        let item = vec.remove(pos);
                        vec.insert(0, item);
                    }
                    return Ok(vec[0].1.clone());
                }
                let dev_w = ((w + pad_x * 2.0).ceil() * eff_sx).ceil().max(1.0) as i32;
                let dev_h = ((h + pad_y * 2.0 + 4.0).ceil() * eff_sy).ceil().max(1.0) as i32;
                let surf = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, dev_w, dev_h)?;
                surf.set_device_scale(eff_sx, eff_sy);
                {
                    let ctx = Context::new(&surf)?;
                    Self::draw_shell_uncached(
                        &ctx,
                        pad_x + x_sub,
                        pad_y + y_sub,
                        w,
                        h,
                        r,
                        palette.shadow,
                        shell_alpha,
                        fill_rgb,
                        fill_alpha,
                        rim,
                        rim_alpha,
                        rim_line_w,
                    )?;
                }
                if vec.len() >= 4 {
                    vec.pop();
                }
                vec.insert(0, (key, surf.clone()));
                Ok(surf)
            })?;
            cr.save()?;
            cr.set_source_surface(&surf, x_floor - pad_x, y_floor - pad_y)?;
            cr.source().set_filter(gtk::cairo::Filter::Nearest);
            cr.paint()?;
            return cr.restore();
        }

        Self::draw_shell_uncached(
            cr,
            x,
            y,
            w,
            h,
            r,
            palette.shadow,
            shell_alpha,
            fill_rgb,
            fill_alpha,
            rim,
            rim_alpha,
            rim_line_w,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shell_uncached(
        cr: &Context,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        r: f64,
        shadow: Rgb,
        shell_alpha: f64,
        fill_rgb: Rgb,
        fill_alpha: f64,
        rim: Rgb,
        rim_alpha: f64,
        rim_line_w: f64,
    ) -> Result<(), cairo::Error> {
        // Stepped soft shadow strictly outside the glass outline (EvenOdd clip prevents
        // any shadow tint from darkening the translucent glass interior).
        cr.save()?;
        let pad_outer = 14.0;
        cr.set_fill_rule(FillRule::EvenOdd);
        cr.rectangle(
            x - pad_outer,
            y - pad_outer,
            w + pad_outer * 2.0,
            h + pad_outer * 2.0 + 4.0,
        );
        rounded_rect(cr, x, y, w, h, r);
        cr.clip();
        cr.set_fill_rule(FillRule::Winding);
        cr.set_line_join(LineJoin::Round);
        cr.set_line_width(2.8);
        for (expand, weight) in SHADOW_STEPS {
            cr.new_path();
            rounded_rect(
                cr,
                x - expand,
                y - expand + 1.0,
                w + 2.0 * expand,
                h + 2.0 * expand,
                r + expand,
            );
            color(cr, shadow, 0.13 * weight * shell_alpha);
            cr.stroke()?;
        }
        cr.restore()?;

        // Frosted / translucent glass fill (exact ReCircles ring_fill + panel_opacity).
        cr.new_path();
        rounded_rect(cr, x, y, w, h, r);
        color(cr, fill_rgb, fill_alpha);
        cr.fill()?;

        // Crisp rim stroke (subtly brightened when hovered).
        cr.new_path();
        rounded_rect(
            cr,
            x + 0.5,
            y + 0.5,
            (w - 1.0).max(1.0),
            (h - 1.0).max(1.0),
            (r - 0.5).max(0.0),
        );
        color(cr, rim, rim_alpha * shell_alpha);
        cr.set_line_width(rim_line_w);
        cr.stroke()
    }

    /// Surface-space rounded-rectangle geometry for Wayland `ext_background_effect_v1`.
    pub fn blur_rect_params(&self, surface_width: i32, ui_scale: f64) -> Option<(f64, f64, f64, f64, f64)> {
        if self.open <= 0.02 || ui_scale <= 0.0 || surface_width <= 0 {
            return None;
        }
        let cx = f64::from(surface_width) * 0.5 + self.x_offset * ui_scale;
        let w = self.width * ui_scale;
        let h = self.height * ui_scale;
        let r = (self.radius * ui_scale).min(w * 0.5).min(h * 0.5);
        let cy = self.top_y * ui_scale + h * 0.5;
        Some((cx, cy, w, h, r))
    }

    /// Appends the pointer input region (and optional top hover bridge) to `scratch`.
    pub fn append_input_region(
        &self,
        scratch: &mut RegionScratch,
        surface_width: i32,
        ui_scale: f64,
        bridge_top: bool,
    ) {
        scratch.clear();
        let Some((cx, cy, w, h, r)) = self.blur_rect_params(surface_width, ui_scale) else {
            return;
        };
        scratch.append_clamped_rounded_rect(cx, cy, w, h, r, surface_width);
        if bridge_top {
            let first_pixel = |edge: f64| (edge - 0.5).ceil() as i32;
            let y0 = first_pixel(self.top_y * ui_scale).max(0);
            if y0 > 0 {
                let left = first_pixel(cx - w * 0.5).max(0);
                let right = first_pixel(cx + w * 0.5).min(surface_width);
                if right > left {
                    scratch.push_rect(RectangleInt::new(left, 0, right - left, y0));
                }
            }
        }
    }

    /// Surface-space rounded-rectangle region used for Wayland `ext_background_effect_v1`
    /// live background blur (clamped to `py >= 0` when tucked into the top screen edge).
    #[cfg(test)]
    pub fn surface_region(&self, surface_width: i32, ui_scale: f64) -> Region {
        self.build_region(surface_width, ui_scale, false)
    }

    /// Surface-space pointer input region. When `bridge_top` is `true` (Expanded view),
    /// bridges `y = 0..top_y` across the shell width so hovering the top-edge minimized pill
    /// never loses hover focus as the box slides down to `SURFACE_TOP`.
    #[cfg(test)]
    pub fn input_region(&self, surface_width: i32, ui_scale: f64, bridge_top: bool) -> Region {
        self.build_region(surface_width, ui_scale, bridge_top)
    }

    #[cfg(test)]
    fn build_region(&self, surface_width: i32, ui_scale: f64, bridge_top: bool) -> Region {
        if self.open <= 0.02 || ui_scale <= 0.0 || surface_width <= 0 {
            return Region::create();
        }
        let cx = f64::from(surface_width) * 0.5 + self.x_offset * ui_scale;
        let w = self.width * ui_scale;
        let h = self.height * ui_scale;
        let r = (self.radius * ui_scale).min(w * 0.5).min(h * 0.5);
        let top = self.top_y * ui_scale;
        let cy = top + h * 0.5;
        let region = clamped_rounded_rect_region(cx, cy, w, h, r, surface_width);

        if bridge_top {
            let first_pixel = |edge: f64| (edge - 0.5).ceil() as i32;
            let y0 = first_pixel(top).max(0);
            if y0 > 0 {
                let left = first_pixel(cx - w * 0.5).max(0);
                let right = first_pixel(cx + w * 0.5).min(surface_width);
                if right > left {
                    let _ = region.union_rectangle(&RectangleInt::new(left, 0, right - left, y0));
                }
            }
        }
        region
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TargetLayout {
    pub pill_width: f64,
    pub expanded_size: (f64, f64),
    pub stacked: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ExitPhase {
    #[default]
    None,
    ToCircle,
    HoldCircle,
    PopOut,
}

#[derive(Clone, Debug)]
struct Browse {
    /// Row in the middle.
    view: Spring,
    /// Seconds since the last scroll.
    idle: f64,
    /// The sung line has left the middle, so finding it there again means something.
    away: bool,
    /// The player closed in the meantime.
    left: bool,
}

#[derive(Clone, Debug)]
pub struct CounterRoll {
    pub from: String,
    pub to: String,
    pub progress: f64,
    pub direction: f64,
}

pub struct Face<T> {
    pub card: T,
    pub opacity: f64,
    enter_progress: f64,
    slide_dir: f64,
    exiting: bool,
    pub frozen_progress: Option<f64>,
    pub frozen_lyric_scroll: Option<f64>,
}

impl<T> Face<T> {
    /// Horizontal directional drift (in logical px) during a soundtrack switch.
    /// Zero at rest or under reduced motion.
    pub fn slide_offset(&self, animate: bool) -> f64 {
        if !animate || self.slide_dir.abs() < 0.01 {
            return 0.0;
        }
        if self.exiting {
            let t = (1.0 - self.opacity).clamp(0.0, 1.0);
            -self.slide_dir * 10.0 * t
        } else if self.enter_progress < 0.999 {
            let inv = (1.0 - self.enter_progress).clamp(0.0, 1.0);
            self.slide_dir * 12.0 * inv * inv * inv
        } else {
            0.0
        }
    }
}

pub struct Motion<T> {
    x_offset: Spring,
    /// Spring of `x_offset`, at the pace of the island that changed, so the gap stays steady.
    slide: SpringTuning,
    placed_slot: IslandSlotState,
    shown_at_us: u64,
    peers: Vec<PeerSlot>,
    max_half_span: f64,
    self_tie_left: bool,
    open: Spring,
    width: Spring,
    height: Spring,
    top_y: Spring,
    expand: Spring,
    minimize: Spring,
    /// `0.0` while another island draws the lip at the top edge for this one too.
    presence: Spring,
    lift: Lift,
    /// The shell is on its way to another stage, rather than following its content.
    changing_stage: bool,
    play_blend: Spring,
    icon_pop: Spring,
    stack_chrome: Spring,
    hover_focus: Spring,
    minimize_focus: Spring,
    prev_focus: Spring,
    play_pause_focus: Spring,
    next_focus: Spring,
    captions_focus: Spring,
    lyric_prev_focus: Spring,
    lyric_next_focus: Spring,
    lyric_here_focus: Spring,
    track_prev_focus: Spring,
    track_next_focus: Spring,
    hovered_control: Option<ControlId>,
    pressed_control: Option<ControlId>,
    /// Depth of the last press, `1.0` when held. It outlives the press to spring back.
    press: Spring,
    press_control: Option<ControlId>,
    pill_hold: f64,
    in_place_morph: bool,
    exit_phase: ExitPhase,
    exit_hold: f64,
    suppress_right_text: bool,
    pill_target_width: f64,
    expanded_target_size: (f64, f64),
    stage_goal: Option<Stage>,
    silk: SilkMotion,
    /// Whether the silk bar already follows the length of the current track.
    timed: bool,
    lyric_scroll: Option<Spring>,
    lyric_trail: Spring,
    /// Where the reader scrolled to. The lyrics stop following playback until it ends.
    browse: Option<Browse>,
    browse_blend: Spring,
    /// Frames in a row in which nothing but the lyrics and the progress bar moved.
    quiet: u32,
    lyrics_moving: bool,
    counter_label: Option<String>,
    last_counter_label: Option<String>,
    counter_roll: Option<CounterRoll>,
    pub faces: Vec<Face<T>>,
}

impl<T> Default for Motion<T> {
    fn default() -> Self {
        Self {
            x_offset: Spring::at(0.0),
            slide: SPREAD,
            placed_slot: IslandSlotState::HIDDEN,
            shown_at_us: 0,
            peers: Vec::new(),
            max_half_span: 410.0,
            self_tie_left: true,
            open: Spring::at(0.0),
            width: Spring::at(CIRCLE_SIZE),
            height: Spring::at(CIRCLE_SIZE),
            top_y: Spring::at(SURFACE_TOP),
            expand: Spring::at(0.0),
            minimize: Spring::at(0.0),
            presence: Spring::at(1.0),
            lift: Lift::default(),
            changing_stage: false,
            play_blend: Spring::at(1.0),
            icon_pop: Spring::at(0.0),
            stack_chrome: Spring::at(0.0),
            hover_focus: Spring::at(0.0),
            minimize_focus: Spring::at(0.0),
            prev_focus: Spring::at(0.0),
            play_pause_focus: Spring::at(0.0),
            next_focus: Spring::at(0.0),
            captions_focus: Spring::at(0.0),
            lyric_prev_focus: Spring::at(0.0),
            lyric_next_focus: Spring::at(0.0),
            lyric_here_focus: Spring::at(0.0),
            track_prev_focus: Spring::at(0.0),
            track_next_focus: Spring::at(0.0),
            hovered_control: None,
            pressed_control: None,
            press: Spring::at(0.0),
            press_control: None,
            pill_hold: 0.0,
            in_place_morph: false,
            exit_phase: ExitPhase::None,
            exit_hold: 0.0,
            suppress_right_text: false,
            pill_target_width: CIRCLE_SIZE,
            expanded_target_size: (CIRCLE_SIZE, EXPANDED_HEIGHT),
            stage_goal: None,
            silk: SilkMotion::default(),
            timed: false,
            lyric_scroll: None,
            lyric_trail: Spring::at(0.0),
            browse: None,
            browse_blend: Spring::at(0.0),
            quiet: 0,
            lyrics_moving: false,
            counter_label: None,
            last_counter_label: None,
            counter_roll: None,
            faces: Vec::new(),
        }
    }
}

impl<T> Motion<T> {
    pub fn is_hidden_at_rest(&self) -> bool {
        self.exit_phase != ExitPhase::ToCircle
            && self.exit_phase != ExitPhase::HoldCircle
            && self.open.goal == 0.0
            && self.open.value <= 0.001
            && self.open.velocity.abs() < 0.01
    }

    pub fn is_open_goal(&self) -> bool {
        self.exit_phase == ExitPhase::None && self.stage_goal.is_some()
    }

    /// Advertised horizontal slot state broadcast to `JANODI`.
    pub fn slot_state(&self) -> IslandSlotState {
        match self.exit_phase {
            ExitPhase::None => match self.stage_goal {
                Some(Stage::Minimized) => IslandSlotState {
                    visible: true,
                    shown_at_us: self.shown_at_us,
                    target_width: MINIMIZED_WIDTH,
                    minimized: true,
                },
                Some(Stage::Compact | Stage::Expanded) => IslandSlotState {
                    visible: true,
                    shown_at_us: self.shown_at_us,
                    target_width: self.width.goal.max(CIRCLE_SIZE),
                    minimized: false,
                },
                None => IslandSlotState::HIDDEN,
            },
            ExitPhase::ToCircle => IslandSlotState {
                visible: true,
                shown_at_us: self.shown_at_us,
                target_width: CIRCLE_SIZE,
                minimized: false,
            },
            ExitPhase::HoldCircle | ExitPhase::PopOut => IslandSlotState::HIDDEN,
        }
    }

    pub fn set_max_half_span(&mut self, max_half_span: f64, animate: bool) -> bool {
        let clamped = max_half_span.max(CIRCLE_SIZE);
        if (self.max_half_span - clamped).abs() < 0.5 {
            return false;
        }
        self.max_half_span = clamped;
        self.recompute_x_goal(false, animate)
    }

    fn effective_role(&self) -> IslandRole {
        if self.self_tie_left {
            IslandRole::Jamewi
        } else {
            IslandRole::Janodi
        }
    }

    #[allow(dead_code)]
    pub fn set_peer(&mut self, peer: IslandSlotState, animate: bool) -> bool {
        let peer_role = if self.self_tie_left {
            IslandRole::Janodi
        } else {
            IslandRole::Jamewi
        };
        self.set_peers(
            &[PeerSlot {
                role: peer_role,
                state: peer,
            }],
            animate,
        )
    }

    pub fn set_peers(&mut self, peers: &[PeerSlot], animate: bool) -> bool {
        let sanitized: Vec<PeerSlot> = peers
            .iter()
            .map(|p| PeerSlot {
                role: p.role,
                state: p.state.sanitized(),
            })
            .collect();
        let unchanged = self.peers.len() == sanitized.len()
            && self
                .peers
                .iter()
                .zip(&sanitized)
                .all(|(a, b)| a.role == b.role && a.state.approx_eq(b.state));
        if unchanged {
            return false;
        }
        self.slide = slide_tuning(&self.peers, &sanitized);
        self.peers = sanitized;
        let mut moving = self.join_dock(animate);
        if self.exit_phase == ExitPhase::None
            && matches!(self.stage_goal, Some(Stage::Compact | Stage::Expanded))
        {
            moving |= self.top_y.retarget(self.resting_top(), animate);
        }
        self.recompute_x_goal(false, animate) || moving
    }

    fn is_under_minimized_peer(&self) -> bool {
        self.peers.iter().any(|p| p.state.is_docked_top())
    }

    /// Top edge of the pill and the player, which make room for a lip above them.
    fn resting_top(&self) -> f64 {
        if self.is_under_minimized_peer() { UNDER_MINIMIZED_TOP } else { SURFACE_TOP }
    }

    /// Whether the open player answers the pointer up to the edge of the screen. The lip of
    /// another island there keeps its own hover.
    pub fn bridges_top(&self) -> bool {
        self.stage_goal() == Some(Stage::Expanded) && !self.is_under_minimized_peer()
    }

    pub fn peers(&self) -> &[PeerSlot] {
        &self.peers
    }

    /// Share one lip with the other islands rolled up to the top edge.
    fn join_dock(&mut self, animate: bool) -> bool {
        if self.exit_phase != ExitPhase::None {
            // Leaving the lip must not bring back glass that another island already draws.
            return false;
        }
        let dock = Dock::of(self.effective_role(), self.slot_state(), &self.peers);
        let shown = dock.is_none_or(|dock| dock.leads);
        let mut moving = self.presence.retarget(f64::from(shown), animate);
        if let Some(dock) = dock {
            moving |= self.width.retarget(dock.width(), animate);
        }
        moving
    }

    fn placement_config(&self) -> PlacementConfig {
        PlacementConfig {
            surface_top: SURFACE_TOP,
            under_minimized_top: UNDER_MINIMIZED_TOP,
            island_gap: ISLAND_GAP,
            circle_radius: CIRCLE_RADIUS,
            max_half_span: self.max_half_span,
            self_tie_left: self.self_tie_left,
        }
    }

    fn recompute_x_goal(&mut self, just_opened_from_hidden: bool, animate: bool) -> bool {
        if self.is_hidden_at_rest() {
            self.x_offset.snap(0.0);
            return false;
        }

        let own = self.slot_state();
        if !own.approx_eq(self.placed_slot) {
            let room = |slot: IslandSlotState| {
                if slot.occupies_horizontal_row() { slot.target_width } else { 0.0 }
            };
            self.slide = if room(own) < room(self.placed_slot) { GATHER } else { SPREAD };
            self.placed_slot = own;
        }
        let cfg = self.placement_config();
        let role = self.effective_role();

        if !own.visible {
            if matches!(self.exit_phase, ExitPhase::HoldCircle | ExitPhase::PopOut)
                && self.minimize.value <= 0.45
            {
                if let Some(goal) =
                    compute_multi_exit_circle_x_offset(role, self.shown_at_us, &self.peers, cfg)
                {
                    self.x_offset.goal = goal;
                    if !animate {
                        self.x_offset.snap(goal);
                        return false;
                    }
                    return (self.x_offset.value - goal).abs() > 0.001;
                }
            }
            if !animate {
                self.x_offset.snap(0.0);
            } else if self.minimize.value > 0.45 {
                self.x_offset.goal = 0.0;
            }
            return false;
        }

        let placement = compute_multi_placement(role, own, &self.peers, cfg);

        if !placement.side_by_side {
            self.x_offset.goal = 0.0;
            if !animate || just_opened_from_hidden {
                self.x_offset.snap(0.0);
                return false;
            }
            return (self.x_offset.value - 0.0).abs() > 0.001
                || self.x_offset.velocity.abs() > 0.01;
        }

        if !animate {
            self.x_offset.snap(placement.x_offset);
            return false;
        }

        if just_opened_from_hidden {
            self.x_offset = Spring {
                value: placement.spawn_x_offset,
                velocity: 0.0,
                goal: placement.x_offset,
            };
        } else {
            self.x_offset.goal = placement.x_offset;
        }
        (self.x_offset.value - placement.x_offset).abs() > 0.001
            || self.x_offset.velocity.abs() > 0.01
    }

    pub fn stage_goal(&self) -> Option<Stage> {
        if self.exit_phase == ExitPhase::None {
            self.stage_goal
        } else {
            None
        }
    }

    pub fn expand_value(&self) -> f64 {
        self.expand.value.clamp(0.0, 1.0)
    }

    pub fn unscaled_size(&self) -> (f64, f64) {
        (
            self.width.value.max(CIRCLE_SIZE * 0.8),
            self.height.value.max(MINIMIZED_HEIGHT * 0.8),
        )
    }

    pub fn pose(&self) -> ShellPose {
        let open = self.open.value.clamp(0.0, 1.0);
        if open <= 0.0005 && self.open.goal == 0.0 {
            return ShellPose::HIDDEN;
        }
        let (base_w, base_h) = self.unscaled_size();
        let min_t = smoothstep(0.0, 1.0, self.minimize.value.clamp(0.0, 1.0));
        // The first bead is a small drop that lands with a slight rebound.
        let base_pop = lerp(lerp(0.30, 1.0, self.open.value.max(0.0)), 1.0, min_t);
        let pop_scale = base_pop * press_scale(0.98, self.press_depth(ControlId::Shell));

        let w = base_w * pop_scale;
        let h = base_h * pop_scale;
        let normal_r = lerp(
            CIRCLE_RADIUS,
            EXPANDED_RADIUS,
            smoothstep(0.0, 0.85, self.expand.value.clamp(0.0, 1.0)),
        );
        let base_r = lerp(normal_r, MINIMIZED_RADIUS, min_t);
        let r = (base_r * pop_scale).min(w * 0.5).min(h * 0.5);
        let center_rest_y = self.top_y.value + base_h * 0.5;
        let top_y = center_rest_y - h * 0.5;

        ShellPose {
            x_offset: self.x_offset.value,
            width: w,
            height: h,
            radius: r,
            top_y,
            pop_scale,
            open: open * self.presence.value.clamp(0.0, 1.0),
        }
    }

    /// How far the glass has lifted, `0.0` at rest.
    pub fn lift(&self) -> f64 {
        self.lift.get()
    }

    /// Outline of the moving glass. Speed swells the side that leads and thins the pill, and a
    /// pill on its way up or down stretches into a drop.
    pub fn lens_shape(&self, screen_center_x: f64) -> Shape {
        let pose = self.pose();
        let (vw, vh) = (self.width.velocity, self.height.velocity);
        let vx = self.x_offset.velocity.abs();
        let expand = self.expand.value;
        let compact = 1.0 - smoothstep(0.05, 0.45, expand);
        let thin = ((vw.abs() + vx * 0.6) * 0.0052).min(7.0) * compact;
        let fall = (self.top_y.velocity.abs() * 0.022).min(13.0) * compact;
        let width = (pose.width + (vx * 0.014).min(12.0) * compact - fall * 0.75).max(10.0);
        let height = (pose.height - thin + fall).max(10.0);
        let half = width.min(height) * 0.5;
        // Rounder in motion, less so once the player is nearly open.
        let round = 0.72 * self.lift.get() * lerp(1.0, 0.16, smoothstep(0.45, 0.90, expand));
        Shape {
            cx: screen_center_x + pose.x_offset,
            cy: pose.top_y + pose.height * 0.5,
            width,
            height,
            radius: lerp(pose.radius, half.min(66.0).max(pose.radius), round).min(half),
            hole: 0.0,
            top: 0.0,
            bottom: (vh * 0.0088).clamp(-13.0, 22.0).min(width * 0.055),
            side: (vw * 0.0040 - vh * 0.0005).clamp(-3.0, 9.0).min(height * 0.055),
        }
    }

    /// Strength of the content fade along the travelling bottom edge.
    pub fn bottom_fade(&self) -> f64 {
        (self.height.velocity.abs() * 0.00055).min(1.0)
    }

    /// Height the content is laid out for. A pill that swings a little too thin keeps its content
    /// centred, while a minimizing one takes it along.
    pub fn content_height(&self) -> f64 {
        let height = self.unscaled_size().1;
        let min_t = smoothstep(0.0, 1.0, self.minimize.value.clamp(0.0, 1.0));
        height + (CIRCLE_SIZE - height).max(0.0) * (1.0 - min_t)
    }

    pub fn content_envelope_alpha(&self) -> f64 {
        let open = self.open.value.clamp(0.0, 1.0);
        let open_env = if self.open.goal > 0.5 {
            smoothstep(0.08, 0.52, open)
        } else {
            smoothstep(0.24, 0.78, open)
        };
        let min_fade = 1.0 - smoothstep(0.04, 0.52, self.minimize.value.clamp(0.0, 1.0));
        open_env * min_fade
    }

    /// Alpha (`0.0..=1.0`) for Expanded-only chrome (`Minimize` button + bottom transport bar).
    pub fn expanded_controls_alpha(&self) -> f64 {
        if self.suppress_right_text {
            return 0.0;
        }
        smoothstep(0.42, 0.96, self.expand.value.clamp(0.0, 1.0))
    }

    /// Persistent left music/cover icon pose inside the unscaled logical shell.
    /// Starts centered inside the 50×50 circle `(6, 6, 38×38, r=19)` and scales smoothly in place
    /// to `(12, 12, 54×54, r=12)` when hovered.
    pub fn icon_pose(&self) -> IconPose {
        let t = smoothstep(0.0, 1.0, self.expand.value.clamp(0.0, 1.0));
        let size = lerp(PILL_ICON_SIZE, EXPANDED_ICON_SIZE, t);
        let pad = lerp(PILL_ICON_PAD, EXPANDED_ICON_PAD, t);
        IconPose {
            x: pad,
            y: pad,
            size,
            radius: lerp(PILL_ICON_SIZE * 0.5, EXPANDED_RADIUS - EXPANDED_ICON_PAD, t),
        }
    }

    /// Alpha (`0.0..=1.0`) for the right-hand song title, silk progress bar, and timestamp.
    /// Hidden during the 50×50 circular icon pop-in/out beat; stays continuously at `1.0` across
    /// Compact, Hovered/Expanded, and live full-verse width resizes so content never fades out.
    pub fn right_content_alpha(&self, pill_width: f64, expanded_width: f64) -> f64 {
        if self.suppress_right_text {
            return 0.0;
        }
        let t = self.expand.value.clamp(0.0, 1.0);
        let ref_w = lerp(pill_width, expanded_width, t).clamp(CIRCLE_SIZE + 1.0, 224.0);
        let span = (ref_w - CIRCLE_SIZE).max(1.0);
        let x_progress = ((self.width.value - CIRCLE_SIZE) / span).clamp(0.0, 1.0);
        smoothstep(0.20, 0.86, x_progress)
    }

    pub fn expand_blend(&self) -> f64 {
        smoothstep(0.0, 1.0, self.expand.value.clamp(0.0, 1.0))
    }

    pub fn hover_blend(&self) -> f64 {
        self.hover_focus.value.clamp(0.0, 1.0)
    }

    pub fn stack_chrome_alpha(&self) -> f64 {
        self.stack_chrome.value.clamp(0.0, 1.0)
    }

    pub fn counter_roll(&self) -> Option<&CounterRoll> {
        self.counter_roll.as_ref()
    }

    pub fn last_counter_label(&self) -> Option<&str> {
        self.last_counter_label.as_deref()
    }

    pub fn update_counter_label(
        &mut self,
        next: Option<String>,
        direction: i8,
        animate: bool,
    ) -> bool {
        if self.counter_label == next {
            return self.counter_roll.is_some();
        }
        let prev = self.counter_label.clone();
        self.counter_label = next.clone();
        if let Some(cur) = next {
            self.last_counter_label = Some(cur.clone());
            if animate {
                if let Some(old) = prev.filter(|s| !s.is_empty() && *s != cur) {
                    let inferred_dir = if direction != 0 {
                        f64::from(direction.signum())
                    } else {
                        infer_counter_direction(&old, &cur)
                    };
                    self.counter_roll = Some(CounterRoll {
                        from: old,
                        to: cur,
                        progress: 0.0,
                        direction: inferred_dir,
                    });
                    return true;
                }
            }
            self.counter_roll = None;
            false
        } else {
            self.counter_roll = None;
            false
        }
    }

    pub fn play_blend(&self) -> f64 {
        self.play_blend.value.clamp(0.0, 1.0)
    }

    pub fn icon_tilt(&self) -> f64 {
        self.icon_pop.value.clamp(-0.14, 0.14)
    }

    pub fn nudge_icon(&mut self, velocity: f64, animate: bool) {
        if animate {
            self.icon_pop.velocity = velocity;
        }
    }

    /// The progress bar of the current track, whose live fraction is `raw_progress`. A stream
    /// without a length fills the whole bar.
    pub fn progress_silk(&self, raw_progress: Option<f64>) -> SilkMotion {
        match raw_progress {
            Some(raw) if !self.timed => self.silk.showing(raw),
            Some(_) => self.silk,
            None => self.silk.showing(1.0),
        }
    }

    /// Follow the track. The ribbons flow while it plays and fold away when it pauses.
    pub fn update_progress_target(
        &mut self,
        target: Option<f64>,
        animate: bool,
        high_contrast: bool,
    ) {
        let progress = target.unwrap_or(1.0);
        if self.timed != target.is_some() || target.is_none() {
            // A new track, or one whose length just became known, starts where it is.
            self.silk = self.silk.showing(progress);
        }
        self.timed = target.is_some();
        let flow = if self.play_blend.goal > 0.5 {
            SilkFlow::in_progress(Some(progress), animate, high_contrast)
        } else {
            SilkFlow::Flat
        };
        self.silk.retarget(progress, flow, animate);
    }

    /// Put the bar where the pointer let go of it.
    pub fn drop_progress(&mut self, progress: f64) {
        self.silk = self.silk.showing(progress);
        self.timed = true;
    }

    pub fn lyric_scroll(&self, fallback_index: usize) -> f64 {
        match self.lyric_scroll {
            Some(s) => s.value,
            None => fallback_index as f64,
        }
    }

    pub fn update_lyric_target(&mut self, target: Option<usize>, animate: bool) -> bool {
        let Some(goal) = target.map(|i| i as f64) else {
            self.lyric_scroll = None;
            return false;
        };
        match &mut self.lyric_scroll {
            Some(s) if animate => {
                if (s.goal - goal).abs() < 1e-6 {
                    return (s.value - s.goal).abs() >= 0.0005 || s.velocity.abs() >= 0.01;
                }
                let distance = goal - s.value;
                if distance.abs() > 2.5 {
                    // For long seeks across a track, glide smoothly through the final verse
                    // in the seek direction instead of whipping dozens of lines past.
                    s.value = goal - distance.signum() * 1.15;
                    s.velocity = 0.0;
                    self.lyric_trail.snap(s.value);
                }
                s.goal = goal;
                true
            }
            _ => {
                self.lyric_scroll = Some(Spring::at(goal));
                self.lyric_trail.snap(goal);
                false
            }
        }
    }

    /// Show a row at once. `dt` is the time since the last call, for a reader who stopped scrolling.
    pub fn snap_lyric_scroll(&mut self, target: Option<usize>, dt: f64) {
        self.lyric_scroll = target.map(|i| Spring::at(i as f64));
        self.lyric_trail.snap(target.map_or(0.0, |i| i as f64));
        self.follow_browse(dt, false);
    }

    /// Row in the middle of the pill, and the same a moment later for the rows below it.
    pub fn pill_lyrics(&self, playing: usize) -> (f64, f64) {
        let scroll = self.lyric_scroll(playing);
        (scroll, if self.lyric_scroll.is_some() { self.lyric_trail.value } else { scroll })
    }

    /// The same for the open player, where the reader may have scrolled elsewhere. The last value
    /// is 1 while that lasts.
    pub fn reel_lyrics(&self, playing: usize) -> (f64, f64, f64) {
        let (scroll, trail) = self.pill_lyrics(playing);
        let blend = self.browse_blend.value.clamp(0.0, 1.0);
        match &self.browse {
            Some(browse) => (browse.view.value, browse.view.value, blend),
            None => (scroll, trail, blend),
        }
    }

    /// Row the reader scrolled to.
    pub fn browsed_row(&self) -> Option<usize> {
        self.browse.as_ref().map(|b| b.view.goal.round().max(0.0) as usize)
    }

    /// Scroll the lyrics of the open player by a number of rows, out of `rows`.
    pub fn browse_lyrics(&mut self, delta: f64, rows: usize, animate: bool) -> bool {
        let Some(follow) = self.lyric_scroll.filter(|_| rows > 0) else {
            return false;
        };
        let last = rows as f64 - 1.0;
        let browse = self.browse.get_or_insert(Browse {
            view: follow,
            idle: 0.0,
            away: false,
            left: false,
        });
        let goal = (browse.view.goal + delta).clamp(0.0, last);
        let moved = goal != browse.view.goal;
        browse.view.goal = goal;
        browse.idle = 0.0;
        self.follow_browse(0.0, animate);
        moved
    }

    /// Go back to following playback, from where the reader is.
    pub fn end_browse(&mut self, animate: bool) {
        self.browse_blend.goal = 0.0;
        if !animate {
            self.browse_blend.snap(0.0);
        }
        let Some(browse) = self.browse.take() else { return };
        let Some(scroll) = &mut self.lyric_scroll else { return };
        if animate {
            let distance = scroll.goal - browse.view.value;
            let near = distance.abs() <= 2.5;
            scroll.value = if near { browse.view.value } else { scroll.goal - distance.signum() * 1.15 };
            scroll.velocity = if near { browse.view.velocity } else { 0.0 };
            self.lyric_trail = Spring::at(scroll.value);
        }
    }

    /// Settle on a line once the reader stops, and follow playback again when the sung line is
    /// back in the middle or the player closes. Returns whether that needs more frames.
    fn follow_browse(&mut self, dt: f64, animate: bool) -> bool {
        let expanded = self.stage_goal == Some(Stage::Expanded);
        let hidden = self.expanded_controls_alpha() <= 0.0;
        let playing = self.lyric_scroll.map(|s| s.goal);
        let Some(browse) = &mut self.browse else {
            return self.browse_blend.advance_critical(dt, 20.0);
        };
        browse.left |= !expanded;
        if browse.left && (expanded || hidden || !animate) {
            // The closing player keeps its rows until they are gone. The pill never left.
            if hidden || !animate {
                self.browse = None;
                self.browse_blend.snap(0.0);
            } else {
                self.end_browse(animate);
            }
            return false;
        }
        browse.idle += dt;
        let resting = browse.idle >= BROWSE_REST;
        if resting {
            browse.view.goal = browse.view.goal.round();
        }
        let moving = if animate {
            browse.view.advance_critical(dt, BROWSE_OMEGA)
        } else {
            // From line to line. The goal still adds up the small steps of a touchpad.
            browse.view.value = browse.view.goal.round();
            browse.view.velocity = 0.0;
            false
        };
        let Some(playing) = playing else {
            self.browse = None;
            return false;
        };
        let off = (browse.view.goal - playing).abs();
        browse.away |= off >= 0.75;
        // On the way through, only the line itself counts. A hand at rest has chosen the nearest.
        if off < if resting { 0.5 } else { 0.08 } && (browse.away || resting) {
            self.end_browse(animate);
            return true;
        }
        self.browse_blend.goal = 1.0;
        if !animate {
            self.browse_blend.snap(1.0);
        }
        self.browse_blend.advance_critical(dt, 20.0) | moving | !resting
    }

    /// Whether only the lyrics and the progress bar changed since the last frame, so that the
    /// rest of the island can stay as it is.
    pub fn is_quiet(&self) -> bool {
        self.quiet >= 2
    }

    /// Whether rows of lyrics changed place in the last frame.
    pub fn lyrics_moving(&self) -> bool {
        self.lyrics_moving
    }

    pub fn set_playing(&mut self, playing: bool, animate: bool) -> bool {
        let goal = f64::from(playing);
        let changed = (self.play_blend.goal - goal).abs() > 1e-6;
        self.play_blend.goal = goal;
        if !animate {
            self.play_blend.snap(goal);
            return false;
        }
        changed
    }

    pub fn set_hovered(
        &mut self,
        shell_hovered: bool,
        control: Option<ControlId>,
        animate: bool,
    ) -> bool {
        self.hovered_control = control;
        let mut changed = false;
        let mut set = |spring: &mut Spring, active: bool| {
            let goal = f64::from(active);
            if (spring.goal - goal).abs() > 1e-6 {
                spring.goal = goal;
                changed = true;
            }
            if !animate {
                spring.snap(goal);
            }
        };
        set(&mut self.hover_focus, shell_hovered);
        set(
            &mut self.minimize_focus,
            control == Some(ControlId::Minimize),
        );
        set(&mut self.prev_focus, control == Some(ControlId::Prev));
        set(
            &mut self.play_pause_focus,
            control == Some(ControlId::PlayPause),
        );
        set(&mut self.next_focus, control == Some(ControlId::Next));
        set(
            &mut self.captions_focus,
            control == Some(ControlId::Captions),
        );
        set(
            &mut self.lyric_prev_focus,
            control == Some(ControlId::LyricPrev),
        );
        set(
            &mut self.lyric_next_focus,
            control == Some(ControlId::LyricNext),
        );
        set(
            &mut self.lyric_here_focus,
            control == Some(ControlId::LyricHere),
        );
        set(
            &mut self.track_prev_focus,
            control == Some(ControlId::TrackPrev),
        );
        set(
            &mut self.track_next_focus,
            control == Some(ControlId::TrackNext),
        );
        self.aim_press(animate);
        changed && animate
    }

    pub fn hovered_control(&self) -> Option<ControlId> {
        self.hovered_control
    }

    pub fn set_pressed(&mut self, pressed: Option<ControlId>, animate: bool) -> bool {
        let prev = self.pressed_control;
        self.pressed_control = pressed;
        self.aim_press(animate);
        prev != pressed && animate
    }

    pub fn take_pressed(&mut self, animate: bool) -> Option<ControlId> {
        let pressed = self.pressed_control.take();
        self.aim_press(animate);
        pressed
    }

    /// How deep a control is pressed: `1.0` when held, below zero while it springs back.
    pub fn press_depth(&self, id: ControlId) -> f64 {
        if self.press_control == Some(id) { self.press.value } else { 0.0 }
    }

    /// Follow the held control, as long as the pointer stays on it.
    fn aim_press(&mut self, animate: bool) {
        let held = self.pressed_control.filter(|id| self.hovered_control == Some(*id));
        if held.is_some() && held != self.press_control {
            self.press_control = held;
            self.press.snap(0.0);
        }
        self.press.goal = f64::from(held.is_some());
        if !animate {
            self.press.snap(self.press.goal);
        }
    }

    pub fn control_focus(&self, id: ControlId) -> f64 {
        match id {
            ControlId::Shell => self.hover_focus.value.clamp(0.0, 1.0),
            ControlId::Minimize => self.minimize_focus.value.clamp(0.0, 1.0),
            ControlId::Prev => self.prev_focus.value.clamp(0.0, 1.0),
            ControlId::PlayPause => self.play_pause_focus.value.clamp(0.0, 1.0),
            ControlId::Next => self.next_focus.value.clamp(0.0, 1.0),
            ControlId::Captions => self.captions_focus.value.clamp(0.0, 1.0),
            ControlId::LyricPrev => self.lyric_prev_focus.value.clamp(0.0, 1.0),
            ControlId::LyricNext => self.lyric_next_focus.value.clamp(0.0, 1.0),
            ControlId::LyricHere => self.lyric_here_focus.value.clamp(0.0, 1.0),
            ControlId::TrackPrev => self.track_prev_focus.value.clamp(0.0, 1.0),
            ControlId::TrackNext => self.track_next_focus.value.clamp(0.0, 1.0),
            ControlId::Progress => 0.0,
        }
    }

    pub fn close(&mut self, animate: bool) -> bool {
        self.pressed_control = None;
        self.stage_goal = None;
        self.pill_hold = 0.0;
        self.in_place_morph = false;
        self.counter_roll = None;
        let _ = self.set_hovered(false, None, animate);

        if !animate {
            self.lift.snap_to_rest();
            self.press.snap(0.0);
            self.changing_stage = false;
            self.exit_phase = ExitPhase::None;
            self.exit_hold = 0.0;
            self.suppress_right_text = false;
            self.open.snap(0.0);
            self.x_offset.snap(0.0);
            self.width.snap(CIRCLE_SIZE);
            self.height.snap(CIRCLE_SIZE);
            self.top_y.snap(SURFACE_TOP);
            self.expand.snap(0.0);
            self.minimize.snap(0.0);
            self.play_blend.snap(1.0);
            self.icon_pop.snap(0.0);
            self.stack_chrome.snap(0.0);
            self.silk = SilkMotion::default();
            self.timed = false;
            self.lyric_scroll = None;
            self.browse = None;
            self.browse_blend.snap(0.0);
            self.counter_label = None;
            self.last_counter_label = None;
            self.faces.clear();
            return false;
        }

        if self.is_hidden_at_rest() {
            self.exit_phase = ExitPhase::None;
            self.exit_hold = 0.0;
            self.suppress_right_text = false;
            self.x_offset.snap(0.0);
            self.top_y.snap(SURFACE_TOP);
            self.minimize.snap(0.0);
            self.stack_chrome.snap(0.0);
            self.counter_label = None;
            self.last_counter_label = None;
            self.faces.clear();
            return false;
        }

        if self.exit_phase != ExitPhase::None {
            return true;
        }

        // Keep the collapsing 50×50 icon circle opaque even if close() lands mid-track-switch.
        if let Some(mut primary) = self.faces.pop() {
            let max_live = self
                .faces
                .iter()
                .fold(primary.opacity, |acc, f| acc.max(f.opacity));
            primary.opacity = max_live.max(1.0);
            primary.enter_progress = 1.0;
            primary.slide_dir = 0.0;
            primary.exiting = false;
            self.faces.clear();
            self.faces.push(primary);
        }

        // If closing while minimized at the top screen edge, slip quietly into the top bezel
        // instead of popping down into a 50×50 circle first.
        if self.minimize.value > 0.45 {
            self.suppress_right_text = true;
            self.exit_phase = ExitPhase::PopOut;
            self.exit_hold = 0.0;
            self.top_y.goal = -MINIMIZED_HEIGHT - 4.0;
            self.open.goal = 0.0;
            self.stack_chrome.goal = 0.0;
            let _ = self.recompute_x_goal(false, true);
            return true;
        }

        self.width.goal = CIRCLE_SIZE;
        self.height.goal = CIRCLE_SIZE;
        self.top_y.goal = self.resting_top();
        self.expand.goal = 0.0;
        self.minimize.goal = 0.0;
        self.stack_chrome.goal = 0.0;

        let already_circle = (self.width.value - CIRCLE_SIZE).abs() < 2.0
            && (self.height.value - CIRCLE_SIZE).abs() < 2.0
            && self.expand.value < 0.04;

        if already_circle {
            self.suppress_right_text = true;
            self.exit_phase = ExitPhase::PopOut;
            self.exit_hold = 0.0;
            self.open.goal = 0.0;
        } else {
            self.exit_phase = ExitPhase::ToCircle;
            self.exit_hold = 0.0;
            self.open.goal = 1.0;
        }
        let _ = self.recompute_x_goal(false, true);
        true
    }

    #[cfg(test)]
    pub fn show<F>(
        &mut self,
        card: T,
        stage: Stage,
        layout: TargetLayout,
        now_us: u64,
        animate: bool,
        same_track: F,
    ) -> bool
    where
        F: Fn(&T, &T) -> bool,
    {
        self.show_with_dir(card, stage, layout, now_us, animate, 0, same_track)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_with_dir<F>(
        &mut self,
        card: T,
        stage: Stage,
        layout: TargetLayout,
        now_us: u64,
        animate: bool,
        switch_dir: i8,
        same_track: F,
    ) -> bool
    where
        F: Fn(&T, &T) -> bool,
    {
        let was_open = self.is_open_goal();
        let was_hidden = self.is_hidden_at_rest();
        let was_settled_minimized = self.stage_goal == Some(Stage::Minimized)
            && self.exit_phase == ExitPhase::None
            && self.minimize.value > 0.5;
        if !was_open || (was_settled_minimized && stage != Stage::Minimized) {
            self.shown_at_us = now_us;
        }

        let pill_w = layout.pill_width.max(CIRCLE_SIZE);
        let (exp_w, exp_h) = (
            layout.expanded_size.0.max(pill_w),
            layout.expanded_size.1.max(CIRCLE_SIZE),
        );
        let prev_stage = self.stage_goal;
        let was_closing = self.exit_phase != ExitPhase::None;

        self.pill_target_width = pill_w;
        self.expanded_target_size = (exp_w, exp_h);
        self.stage_goal = Some(stage);
        self.exit_phase = ExitPhase::None;
        self.exit_hold = 0.0;
        self.suppress_right_text = false;

        if was_hidden {
            self.width.snap(CIRCLE_SIZE);
            self.height.snap(CIRCLE_SIZE);
            self.top_y.snap(self.resting_top());
            self.expand.snap(0.0);
            self.minimize.snap(0.0);
            self.presence.snap(1.0);
            self.play_blend.snap(1.0);
            self.in_place_morph = false;
            self.silk = SilkMotion::default();
            self.timed = false;
            self.lyric_scroll = None;
            self.browse = None;
            self.browse_blend.snap(0.0);
            self.counter_label = None;
            self.last_counter_label = None;
            self.counter_roll = None;
            self.faces.clear();
        }

        let stack_goal = f64::from(layout.stacked);
        self.stack_chrome.goal = stack_goal;
        if was_hidden || !animate {
            self.stack_chrome.snap(stack_goal);
        }

        self.open.goal = 1.0;
        self.changing_stage |= was_hidden || was_closing || prev_stage != Some(stage);

        let matched_current = self
            .faces
            .last()
            .is_some_and(|f| same_track(&f.card, &card));

        if matched_current {
            if let Some(last) = self.faces.last_mut() {
                last.card = card;
            }
            if prev_stage != Some(stage) {
                self.in_place_morph = false;
            }
        } else {
            let dir = f64::from(switch_dir.signum());
            if let Some(prev_face) = self.faces.last_mut() {
                prev_face.frozen_progress = self.silk.progress().filter(|_| self.timed);
                prev_face.frozen_lyric_scroll =
                    self.browse.as_ref().map(|b| b.view).or(self.lyric_scroll).map(|s| s.value);
                prev_face.exiting = true;
                if dir.abs() > 0.01 {
                    prev_face.slide_dir = dir;
                }
            }
            // Drop unseen intermediate faces on rapid multi-clicks so clicks never queue lag.
            self.faces.retain(|f| f.opacity > 0.004);

            self.pressed_control = None;
            // The next track takes over the ribbons and brings its own fill.
            self.timed = false;
            self.lyric_scroll = None;
            self.browse = None;
            self.browse_blend.snap(0.0);

            let immediate_content = was_hidden || !animate || self.pill_hold > 0.0;
            let (initial_opacity, enter_progress) = if immediate_content {
                self.faces.clear();
                (1.0, 1.0)
            } else {
                (0.0, 0.0)
            };
            self.faces.push(Face {
                card,
                opacity: initial_opacity,
                enter_progress,
                slide_dir: if immediate_content { 0.0 } else { dir },
                exiting: false,
                frozen_progress: None,
                frozen_lyric_scroll: None,
            });
            if animate {
                if was_hidden || was_closing {
                    self.in_place_morph = false;
                    self.icon_pop.velocity = -4.0;
                    if was_hidden && stage == Stage::Compact {
                        self.pill_hold = PILL_EXPAND_DELAY;
                    }
                } else {
                    self.in_place_morph = prev_stage == Some(stage);
                    self.icon_pop.velocity = if dir.abs() > 0.01 { -dir * 3.0 } else { -3.6 };
                }
            }
        }

        match stage {
            Stage::Minimized => {
                self.pill_hold = 0.0;
                self.expand.goal = 0.0;
                self.minimize.goal = 1.0;
                self.width.goal = MINIMIZED_WIDTH;
                self.height.goal = MINIMIZED_HEIGHT;
                self.top_y.goal = MINIMIZED_TOP_Y;
            }
            Stage::Compact => {
                self.expand.goal = 0.0;
                self.minimize.goal = 0.0;
                self.height.goal = CIRCLE_SIZE;
                self.top_y.goal = self.resting_top();
                self.width.goal = if animate && self.pill_hold > 0.0 {
                    CIRCLE_SIZE
                } else {
                    pill_w
                };
            }
            Stage::Expanded => {
                self.pill_hold = 0.0;
                self.expand.goal = 1.0;
                self.minimize.goal = 0.0;
                self.width.goal = exp_w;
                self.height.goal = exp_h;
                self.top_y.goal = self.resting_top();
            }
        }

        let _ = self.join_dock(animate);

        if !animate {
            self.lift.snap_to_rest();
            self.press.snap(0.0);
            self.changing_stage = false;
            self.pill_hold = 0.0;
            self.in_place_morph = false;
            self.open.snap(1.0);
            match stage {
                Stage::Minimized => {
                    self.expand.snap(0.0);
                    self.minimize.snap(1.0);
                    self.width.snap(self.width.goal);
                    self.height.snap(MINIMIZED_HEIGHT);
                    self.top_y.snap(MINIMIZED_TOP_Y);
                }
                Stage::Compact => {
                    self.expand.snap(0.0);
                    self.minimize.snap(0.0);
                    self.width.snap(pill_w);
                    self.height.snap(CIRCLE_SIZE);
                    self.top_y.snap(self.resting_top());
                }
                Stage::Expanded => {
                    self.expand.snap(1.0);
                    self.minimize.snap(0.0);
                    self.width.snap(exp_w);
                    self.height.snap(exp_h);
                    self.top_y.snap(self.resting_top());
                }
            }
            self.icon_pop.snap(0.0);
            self.counter_roll = None;
            let _ = self.recompute_x_goal(was_hidden, false);
            if let Some(mut active) = self.faces.pop() {
                active.opacity = 1.0;
                active.enter_progress = 1.0;
                active.slide_dir = 0.0;
                active.exiting = false;
                self.faces.clear();
                self.faces.push(active);
            }
            return false;
        }

        let _ = self.recompute_x_goal(was_hidden, true);
        self.advance(0.0, animate)
    }

    /// Updates target pill / expanded dimensions in place (e.g. when a full-verse lyric
    /// changes) without disturbing the active stage or crossfade state.
    pub fn update_layout(&mut self, layout: TargetLayout, animate: bool) -> bool {
        let pill_w = layout.pill_width.max(CIRCLE_SIZE);
        let (exp_w, exp_h) = (
            layout.expanded_size.0.max(pill_w),
            layout.expanded_size.1.max(CIRCLE_SIZE),
        );
        self.pill_target_width = pill_w;
        self.expanded_target_size = (exp_w, exp_h);

        if self.exit_phase != ExitPhase::None {
            return false;
        }

        let mut changed = false;
        let stack_goal = f64::from(layout.stacked);
        if (self.stack_chrome.goal - stack_goal).abs() > 1e-6 {
            self.stack_chrome.goal = stack_goal;
            changed = true;
        }
        if !animate {
            self.stack_chrome.snap(stack_goal);
        }

        match self.stage_goal {
            Some(Stage::Compact) => {
                if self.pill_hold == 0.0 {
                    if (self.width.goal - pill_w).abs() > 0.05 {
                        self.width.goal = pill_w;
                        changed = true;
                    }
                    if !animate {
                        self.width.snap(pill_w);
                    }
                }
            }
            Some(Stage::Expanded) => {
                if (self.width.goal - exp_w).abs() > 0.05 {
                    self.width.goal = exp_w;
                    changed = true;
                }
                if (self.height.goal - exp_h).abs() > 0.05 {
                    self.height.goal = exp_h;
                    changed = true;
                }
                if !animate {
                    self.width.snap(exp_w);
                    self.height.snap(exp_h);
                }
            }
            Some(Stage::Minimized) | None => {}
        }

        let x_moving = self.recompute_x_goal(false, animate);
        animate && (changed || x_moving)
    }

    pub fn advance(&mut self, dt: f64, animate_wave: bool) -> bool {
        let dt_clamped = dt.clamp(0.0, 0.05);
        let closing = self.exit_phase != ExitPhase::None;

        if !closing && self.pill_hold > 0.0 {
            self.pill_hold = (self.pill_hold - dt_clamped).max(0.0);
            if self.pill_hold == 0.0 && self.stage_goal == Some(Stage::Compact) {
                self.width.goal = self.pill_target_width;
                let _ = self.recompute_x_goal(false, true);
            }
        }

        let open = match self.exit_phase {
            ExitPhase::PopOut => (26.0, 1.0),
            _ => (19.0, 0.62),
        };
        let critical = |omega: f64| (omega, 1.0);
        // Springs of the width, height and top edge, then of the expansion and minimizing.
        let (width, height, top, expand_omega, min_omega) = if closing {
            // Drawn up first, then gathered into the 50 × 50 circle with hardly a rebound.
            (GATHER, (24.0, 0.84), critical(30.0), 32.0, 30.0)
        } else if self.stage_goal == Some(Stage::Minimized) {
            // Crisp critically damped upward tuck into the top screen edge (zero bezel bounce).
            // Faster vertical/size tuck than the lateral slide, so when minimizing beside peers,
            // JAMeWi arcs up into the top tray cleanly.
            (critical(32.0), critical(32.0), critical(32.0), 34.0, 32.0)
        } else if self.in_place_morph || !self.changing_stage {
            // The shell follows its content, a new verse or soundtrack: critically damped, so
            // nothing overshoots or clips.
            match (self.stage_goal, self.in_place_morph) {
                (Some(Stage::Expanded), true) => {
                    (critical(28.0), critical(28.0), critical(30.0), 30.0, 30.0)
                }
                (Some(Stage::Expanded), false) => {
                    (critical(22.0), critical(30.0), critical(30.0), 30.0, 30.0)
                }
                (_, true) => (critical(26.0), critical(28.0), critical(30.0), 30.0, 32.0),
                (_, false) => (critical(22.0), critical(28.0), critical(30.0), 30.0, 32.0),
            }
        } else {
            // Coming back down, the drop lands softly.
            let top = if self.minimize.value > 0.02 { SPREAD } else { critical(30.0) };
            match self.stage_goal {
                // The sides part first, then the glass pours down.
                Some(Stage::Expanded) => (SPREAD, (14.5, 0.76), top, 15.0, 24.0),
                _ if self.pill_hold > 0.0 => (critical(30.0), critical(30.0), top, 32.0, 32.0),
                // Drawn back up first, then gathered in. Quicker, and it hardly rebounds.
                _ if self.width.goal < self.width.value => (GATHER, (24.0, 0.84), top, 30.0, 30.0),
                _ => (SPREAD, (24.0, 0.84), top, 30.0, 26.0),
            }
        };

        let glide = |spring: &mut Spring, (omega, zeta): SpringTuning| {
            spring.advance_damped(dt_clamped, omega, zeta) && spring.settle_pixels()
        };
        let width_moving = glide(&mut self.width, width);
        let height_moving = glide(&mut self.height, height);
        let top_moving = glide(&mut self.top_y, top);
        if self.pill_hold == 0.0 && !width_moving && !height_moving && !top_moving {
            self.changing_stage = false;
            self.in_place_morph = false;
        }
        self.aim_press(true);
        let press_moving = if self.press.goal > 0.5 {
            self.press.advance_critical(dt_clamped, 34.0)
        } else {
            self.press.advance_damped(dt_clamped, 21.0, 0.42)
        };

        let mut moving = self.open.advance_damped(dt_clamped, open.0, open.1)
            | glide(&mut self.x_offset, self.slide)
            | width_moving
            | height_moving
            | top_moving
            | press_moving
            | self.expand.advance_critical(dt_clamped, expand_omega)
            | self.minimize.advance_critical(dt_clamped, min_omega)
            // Fades only once it is tucked in, and is back at once when the lip opens.
            | self.presence.advance_critical(
                dt_clamped,
                if self.presence.goal < 0.5 { 18.0 } else { 50.0 },
            )
            | self.play_blend.advance_critical(dt_clamped, 34.0)
            | self.icon_pop.advance_critical(dt_clamped, 50.0)
            | self.stack_chrome.advance_critical(dt_clamped, 26.0)
            | self.hover_focus.advance_critical(dt_clamped, 58.0)
            | self.minimize_focus.advance_critical(dt_clamped, 58.0)
            | self.prev_focus.advance_critical(dt_clamped, 58.0)
            | self.play_pause_focus.advance_critical(dt_clamped, 58.0)
            | self.next_focus.advance_critical(dt_clamped, 58.0)
            | self.captions_focus.advance_critical(dt_clamped, 58.0)
            | self.lyric_prev_focus.advance_critical(dt_clamped, 58.0)
            | self.lyric_next_focus.advance_critical(dt_clamped, 58.0)
            | self.lyric_here_focus.advance_critical(dt_clamped, 58.0)
            | self.track_prev_focus.advance_critical(dt_clamped, 58.0)
            | self.track_next_focus.advance_critical(dt_clamped, 58.0)
            | (self.pill_hold > 0.0);

        let speed = (self.width.velocity.abs())
            .max(self.height.velocity.abs() * 0.8)
            .max(self.top_y.velocity.abs() * 1.4)
            .max(self.x_offset.velocity.abs() * 1.3)
            .max(self.open.velocity.abs() * 90.0);
        moving |= self.lift.advance(dt_clamped, speed, 45.0, 620.0);

        if let Some(roll) = &mut self.counter_roll {
            if dt_clamped > 0.0 {
                roll.progress = (roll.progress + dt_clamped / COUNTER_ROLL_DUR).min(1.0);
            }
            if roll.progress >= 0.999 {
                self.counter_roll = None;
            } else {
                moving = true;
            }
        }

        self.quiet = if moving || self.faces.len() != 1 || self.faces[0].opacity < 0.999 {
            0
        } else {
            self.quiet.saturating_add(1)
        };
        let mut rows_moving = self.follow_browse(dt_clamped, true);
        if let Some(scroll) = &mut self.lyric_scroll {
            rows_moving |= scroll.advance_critical(dt_clamped, LYRIC_SCROLL_OMEGA);
            self.lyric_trail.goal = scroll.value;
            rows_moving |= self.lyric_trail.advance_critical(dt_clamped, LYRIC_TRAIL_OMEGA);
        }
        self.lyrics_moving = rows_moving;
        moving |= rows_moving;

        // Move the progress bar while it is visible. Its ribbons open once the pill makes room.
        if animate_wave
            && self.is_open_goal()
            && self.pill_hold == 0.0
            && self.minimize.value < 0.98
        {
            moving |= self.silk.advance(dt_clamped);
        }

        // Sequential directional content swap (`Container morph` / `Text state swap` recipe):
        // Phase 1: Outgoing soundtrack fades out with subtle directional drift over `85ms`.
        // Phase 2: Once outgoing clears, incoming soundtrack glides in with steep ease-out
        //          over `145ms` while the shell finishes its critically damped resize.
        if dt_clamped > 0.0 && !self.faces.is_empty() {
            let mut in_dt = dt_clamped;
            if self.faces.len() > 1 {
                let last_idx = self.faces.len() - 1;
                let max_out_opacity = self.faces[..last_idx]
                    .iter()
                    .fold(0.0_f64, |acc, f| acc.max(f.opacity));
                let out_step = dt_clamped / CONTENT_FADE_OUT_DUR;
                for face in &mut self.faces[..last_idx] {
                    face.opacity = (face.opacity - out_step).max(0.0);
                    face.enter_progress = face.opacity;
                }
                let latest = self.faces.pop().expect("faces non-empty");
                self.faces.retain(|f| f.opacity > 0.002);
                self.faces.push(latest);

                if self.faces.len() > 1 {
                    in_dt = 0.0;
                    moving = true;
                } else {
                    let time_spent_fading_out = max_out_opacity * CONTENT_FADE_OUT_DUR;
                    in_dt = (dt_clamped - time_spent_fading_out).max(0.0);
                }
            }

            if self.faces.len() == 1 {
                let active = &mut self.faces[0];
                if active.opacity < 0.999 {
                    if in_dt > 0.0 {
                        active.enter_progress =
                            (active.enter_progress + in_dt / CONTENT_FADE_IN_DUR).min(1.0);
                        let inv = 1.0 - active.enter_progress;
                        active.opacity = 1.0 - inv * inv;
                    }
                    if active.enter_progress >= 0.999 {
                        active.enter_progress = 1.0;
                        active.opacity = 1.0;
                        active.slide_dir = 0.0;
                    } else {
                        moving = true;
                    }
                }
            }
        } else if dt_clamped == 0.0
            && (self.faces.len() > 1
                || self
                    .faces
                    .last()
                    .is_some_and(|f| (f.opacity - 1.0).abs() > 0.002))
        {
            moving = true;
        }

        match self.exit_phase {
            ExitPhase::ToCircle => {
                let at_circle = (self.width.value - CIRCLE_SIZE).abs() < 1.5
                    && (self.height.value - CIRCLE_SIZE).abs() < 1.5
                    && self.expand.value < 0.03;
                if at_circle {
                    self.width.snap(CIRCLE_SIZE);
                    self.height.snap(CIRCLE_SIZE);
                    self.expand.snap(0.0);
                    self.suppress_right_text = true;
                    self.exit_phase = ExitPhase::HoldCircle;
                    self.exit_hold = CIRCLE_EXIT_HOLD;
                    let _ = self.recompute_x_goal(false, true);
                }
                moving = true;
            }
            ExitPhase::HoldCircle => {
                self.exit_hold = (self.exit_hold - dt_clamped).max(0.0);
                if self.exit_hold == 0.0 {
                    self.exit_phase = ExitPhase::PopOut;
                    self.open.goal = 0.0;
                }
                moving = true;
            }
            ExitPhase::PopOut => {
                if self.open.goal == 0.0
                    && self.open.value <= 0.001
                    && self.open.velocity.abs() < 0.01
                {
                    self.open.snap(0.0);
                    self.x_offset.snap(0.0);
                    self.top_y.snap(SURFACE_TOP);
                    self.minimize.snap(0.0);
                    self.stack_chrome.snap(0.0);
                    self.exit_phase = ExitPhase::None;
                    self.suppress_right_text = false;
                    self.silk = SilkMotion::default();
                    self.timed = false;
                    self.lyric_scroll = None;
                    self.browse = None;
                    self.browse_blend.snap(0.0);
                    self.counter_label = None;
                    self.counter_roll = None;
                    self.faces.clear();
                } else {
                    moving = true;
                }
            }
            ExitPhase::None => {}
        }

        moving
    }
}

fn infer_counter_direction(old: &str, new: &str) -> f64 {
    let parse_idx = |s: &str| s.split('/').next().and_then(|n| n.parse::<i64>().ok());
    match (parse_idx(old), parse_idx(new)) {
        (Some(a), Some(b)) if b > a => 1.0,
        (Some(a), Some(b)) if b < a => -1.0,
        _ => 1.0,
    }
}

pub fn color(cr: &Context, (r, g, b): Rgb, alpha: f64) {
    cr.set_source_rgba(r, g, b, alpha.clamp(0.0, 1.0));
}

pub fn rounded_rect(cr: &Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let w = width.max(0.0);
    let h = height.max(0.0);
    let r = radius.clamp(0.0, w * 0.5).min(h * 0.5);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    cr.arc(x + r, y + r, r, PI, PI + FRAC_PI_2);
    cr.close_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slides_at_the_pace_of_the_island_that_changed() {
        let peer = |width| PeerSlot {
            role: IslandRole::Reisland,
            state: IslandSlotState {
                visible: true,
                shown_at_us: 1,
                target_width: width,
                minimized: false,
            },
        };
        let mut motion = Motion::<u8>::default();
        motion.set_peers(&[peer(84.0)], true);
        motion.set_peers(&[peer(372.0)], true);
        assert_eq!(motion.slide, reko_lib::motion::SPREAD);
        motion.set_peers(&[peer(84.0)], true);
        assert_eq!(motion.slide, reko_lib::motion::GATHER);
    }

    #[test]
    fn without_animations_the_glass_never_lifts() {
        let mut motion = Motion::<u32>::default();
        let layout = TargetLayout {
            pill_width: 256.0,
            expanded_size: (336.0, EXPANDED_HEIGHT),
            stacked: false,
        };
        for stage in [Stage::Compact, Stage::Expanded, Stage::Minimized, Stage::Compact] {
            motion.show(1, stage, layout, 1_000, false, |a, b| a == b);
            motion.set_hovered(true, Some(ControlId::PlayPause), false);
            assert!(!motion.set_pressed(Some(ControlId::PlayPause), false));
            assert_eq!(motion.press_depth(ControlId::PlayPause), 1.0);
            assert_eq!(motion.take_pressed(false), Some(ControlId::PlayPause));
            assert_eq!((motion.lift(), motion.press_depth(ControlId::PlayPause)), (0.0, 0.0));
            assert!(!motion.advance(1.0 / 144.0, false) && motion.lift() == 0.0);
        }
        motion.close(false);
        assert_eq!(motion.lift(), 0.0);
    }

    #[test]
    fn live_compositor_blur_uses_full_frosted_tint() {
        let frosted = Material {
            translucency: 60,
            compositor_blur: true,
            high_contrast: false,
        };
        let translucent = Material {
            compositor_blur: false,
            ..frosted
        };

        assert!((frosted.panel_opacity() - 0.75).abs() < 1e-12);
        assert!((translucent.panel_opacity() - 0.88).abs() < 1e-12);
    }

    fn settle_without_wave<T>(motion: &mut Motion<T>) {
        for _ in 0..240 {
            if !motion.advance(1.0 / 120.0, false) {
                return;
            }
        }
        panic!("motion did not settle within 2.0s");
    }

    #[test]
    fn circle_pops_in_scales_to_pill_morphs_bigger_on_hover_and_pauses_off_screen() {
        let mut motion = Motion::<u32>::default();
        assert!(motion.is_hidden_at_rest());

        let layout = TargetLayout {
            pill_width: 256.0,
            expanded_size: (336.0, EXPANDED_HEIGHT),
            stacked: false,
        };
        assert!(motion.show(1, Stage::Compact, layout, 1_000, true, |a, b| a == b));

        for _ in 0..10 {
            motion.advance(0.01, true);
        }
        let (uw, uh) = motion.unscaled_size();
        assert!((uw - CIRCLE_SIZE).abs() < 1e-4);
        assert!((uh - CIRCLE_SIZE).abs() < 1e-4);
        assert_eq!(motion.right_content_alpha(256.0, 336.0), 0.0);

        settle_without_wave(&mut motion);
        let compact_pose = motion.pose();
        assert!((compact_pose.width - 256.0).abs() < 0.02);
        assert!((compact_pose.height - CIRCLE_SIZE).abs() < 0.02);
        assert!((motion.right_content_alpha(256.0, 336.0) - 1.0).abs() < 1e-4);

        // Hovering morphs continuously into the enlarged media widget without hiding right content.
        motion.show(1, Stage::Expanded, layout, 1_500, true, |a, b| a == b);
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0, false);
            assert!(
                motion.right_content_alpha(256.0, 336.0) > 0.95,
                "title and progress bar stay visible in-place during hover enlargement"
            );
            if !moving {
                break;
            }
        }
        let exp_pose = motion.pose();
        assert!((exp_pose.width - 336.0).abs() < 0.02);
        assert!((exp_pose.height - EXPANDED_HEIGHT).abs() < 0.02);
        assert!((exp_pose.radius - EXPANDED_RADIUS).abs() < 0.02);

        // Closing collapses back to 50×50 circle and stops ticking completely once off-screen.
        assert!(motion.close(true));
        for _ in 0..240 {
            if !motion.advance(1.0 / 120.0, true) {
                break;
            }
        }
        assert!(motion.is_hidden_at_rest());
        assert!(!motion.advance(1.0 / 60.0, true));
    }

    #[test]
    fn first_island_moves_left_and_pair_stays_centered_in_both_arrival_orders() {
        let jamewi_layout = TargetLayout {
            pill_width: 244.0,
            expanded_size: (328.0, EXPANDED_HEIGHT),
            stacked: false,
        };
        let janodi_layout = TargetLayout {
            pill_width: 276.0,
            expanded_size: (380.0, 160.0),
            stacked: false,
        };

        // Order A: JAMeWi already playing (`t = 1000`), JANODI arrives (`t = 2000`) -> JAMeWi moves left.
        let mut jamewi = Motion::<u32>::default();
        let mut janodi = Motion::<u32> {
            self_tie_left: false,
            ..Motion::default()
        };

        jamewi.show(1, Stage::Compact, jamewi_layout, 1_000, false, |a, b| {
            a == b
        });
        janodi.set_peer(jamewi.slot_state(), true);
        janodi.show(2, Stage::Compact, janodi_layout, 2_000, true, |a, b| a == b);
        jamewi.set_peer(janodi.slot_state(), true);

        for _ in 0..240 {
            let m1 = jamewi.advance(1.0 / 120.0, false);
            let m2 = janodi.advance(1.0 / 120.0, false);
            jamewi.set_peer(janodi.slot_state(), true);
            janodi.set_peer(jamewi.slot_state(), true);
            if !m1 && !m2 {
                break;
            }
        }
        assert!(jamewi.pose().x_offset < 0.0);
        assert!(janodi.pose().x_offset > 0.0);
        let left_edge = jamewi.pose().x_offset - jamewi.pose().width * 0.5;
        let right_edge = janodi.pose().x_offset + janodi.pose().width * 0.5;
        assert!((left_edge + right_edge).abs() < 0.05);

        // Order B: JANODI already showing (`t = 3000`), JAMeWi starts (`t = 4000`) -> JANODI moves left.
        jamewi.close(false);
        janodi.close(false);
        janodi.set_peer(IslandSlotState::HIDDEN, false);
        jamewi.set_peer(IslandSlotState::HIDDEN, false);

        janodi.show(3, Stage::Compact, janodi_layout, 3_000, false, |a, b| {
            a == b
        });
        jamewi.set_peer(janodi.slot_state(), true);
        jamewi.show(4, Stage::Compact, jamewi_layout, 4_000, true, |a, b| a == b);
        janodi.set_peer(jamewi.slot_state(), true);

        for _ in 0..240 {
            let m1 = jamewi.advance(1.0 / 120.0, false);
            let m2 = janodi.advance(1.0 / 120.0, false);
            jamewi.set_peer(janodi.slot_state(), true);
            janodi.set_peer(jamewi.slot_state(), true);
            if !m1 && !m2 {
                break;
            }
        }
        assert!(janodi.pose().x_offset < 0.0);
        assert!(jamewi.pose().x_offset > 0.0);
        let left_edge_b = janodi.pose().x_offset - janodi.pose().width * 0.5;
        let right_edge_b = jamewi.pose().x_offset + jamewi.pose().width * 0.5;
        assert!((left_edge_b + right_edge_b).abs() < 0.05);
    }

    #[test]
    fn minimized_tucks_to_top_edge_pauses_wave_and_restores_to_expanded_then_compact() {
        let mut motion = Motion::<u32>::default();
        let layout = TargetLayout {
            pill_width: 256.0,
            expanded_size: (340.0, EXPANDED_HEIGHT),
            stacked: false,
        };
        motion.show(1, Stage::Expanded, layout, 1_000, false, |a, b| a == b);
        assert!((motion.expanded_controls_alpha() - 1.0).abs() < 1e-4);

        // Minimize to top screen edge: docks cleanly without bounce and pauses wave ticks at rest.
        assert!(motion.show(1, Stage::Minimized, layout, 1_200, true, |a, b| a == b));
        settle_without_wave(&mut motion);
        let min_pose = motion.pose();
        assert!((min_pose.width - MINIMIZED_WIDTH).abs() < 0.05);
        assert!((min_pose.height - MINIMIZED_HEIGHT).abs() < 0.05);
        assert!((min_pose.top_y - MINIMIZED_TOP_Y).abs() < 0.05);
        assert_eq!(motion.content_envelope_alpha(), 0.0);
        assert!(
            !motion.advance(1.0 / 60.0, true),
            "wave animation pauses completely while minimized off-screen"
        );

        let region = min_pose.surface_region(800, 1.0);
        assert!(!region.is_empty());
        assert_eq!(region.rectangle(0).y(), 0);
        let last_rect = region.rectangle(region.num_rectangles() - 1);
        assert_eq!(
            last_rect.y() + last_rect.height(),
            MINIMIZED_VISIBLE_HEIGHT as i32
        );

        // Hovering minimized expands directly into Full View with top bridge active.
        assert!(motion.show(1, Stage::Expanded, layout, 1_500, true, |a, b| a == b));
        settle_without_wave(&mut motion);
        let exp_pose = motion.pose();
        assert!((exp_pose.width - 340.0).abs() < 0.05);
        assert!((exp_pose.height - EXPANDED_HEIGHT).abs() < 0.05);
        assert!((exp_pose.top_y - SURFACE_TOP).abs() < 0.05);
        assert!((motion.expanded_controls_alpha() - 1.0).abs() < 1e-4);
        assert_eq!(exp_pose.input_region(800, 1.0, true).rectangle(0).y(), 0);

        // Unhovering returns to normal Dynamic Island Compact pill.
        assert!(motion.show(1, Stage::Compact, layout, 1_800, true, |a, b| a == b));
        settle_without_wave(&mut motion);
        let pill_pose = motion.pose();
        assert!((pill_pose.width - 256.0).abs() < 0.05);
        assert!((pill_pose.height - CIRCLE_SIZE).abs() < 0.05);
        assert!((pill_pose.top_y - SURFACE_TOP).abs() < 0.05);
    }

    #[test]
    fn ribbons_follow_playback_and_carry_over_to_the_next_track() {
        let layout = TargetLayout {
            pill_width: 256.0,
            expanded_size: (340.0, EXPANDED_HEIGHT),
            stacked: false,
        };
        let step = |motion: &mut Motion<u32>, target: Option<f64>, contrast: bool| {
            (0..400).fold(true, |_, _| {
                motion.update_progress_target(target, true, contrast);
                motion.advance(1.0 / 144.0, true)
            })
        };
        let mut motion = Motion::<u32>::default();
        motion.show(1, Stage::Compact, layout, 1_000, false, |a, b| a == b);

        // Playing keeps the bar flowing. Pausing folds it flat and stops the frames.
        assert!(step(&mut motion, Some(0.3), false));
        assert_eq!(motion.progress_silk(Some(0.3)).progress(), Some(0.3));
        motion.set_playing(false, true);
        assert!(!step(&mut motion, Some(0.3), false));
        motion.set_playing(true, true);
        assert!(!step(&mut motion, Some(0.3), true), "high contrast stays flat");
        assert!(step(&mut motion, Some(0.3), false));

        // The next track starts at its own position without folding the ribbons.
        motion.show(2, Stage::Compact, layout, 2_000, true, |a, b| a == b);
        assert_eq!(motion.faces[0].frozen_progress, Some(0.3));
        assert_eq!(motion.progress_silk(Some(0.0)).progress(), Some(0.0));
        motion.update_progress_target(Some(0.0), true, false);
        assert_eq!(motion.progress_silk(Some(0.0)).progress(), Some(0.0));

        // A stream has no length to show, and dropping the handle needs no glide.
        motion.update_progress_target(None, true, false);
        assert_eq!(motion.progress_silk(None).progress(), Some(1.0));
        motion.update_progress_target(Some(0.4), true, false);
        assert_eq!(motion.progress_silk(Some(0.4)).progress(), Some(0.4));
        motion.drop_progress(0.8);
        assert_eq!(motion.progress_silk(Some(0.4)).progress(), Some(0.8));
    }

    /// An open player with ten rows of lyrics whose row 4 is sung.
    fn reading() -> Motion<u32> {
        let mut motion = Motion::<u32>::default();
        let layout = TargetLayout {
            pill_width: 332.0,
            expanded_size: (380.0, EXPANDED_LYRICS_HEIGHT),
            stacked: false,
        };
        motion.show(1, Stage::Expanded, layout, 1_000, false, |a, b| a == b);
        motion.update_lyric_target(Some(4), false);
        motion
    }

    fn wait(motion: &mut Motion<u32>, playing: usize, frames: u32) -> bool {
        (0..frames).fold(false, |_, _| {
            motion.update_lyric_target(Some(playing), true);
            motion.advance(1.0 / 144.0, true)
        })
    }

    #[test]
    fn the_reader_keeps_a_place_until_the_sung_line_is_back_in_the_middle() {
        let mut motion = reading();
        motion.browse_lyrics(-1.0, 10, true);
        motion.browse_lyrics(-1.0, 10, true);
        assert!(!wait(&mut motion, 4, 300), "it comes to rest");
        assert_eq!(motion.reel_lyrics(4), (2.0, 2.0, 1.0));
        assert!(motion.is_quiet() && !motion.lyrics_moving());

        // The song goes on, and only the pill follows it.
        wait(&mut motion, 6, 300);
        assert_eq!((motion.pill_lyrics(6).0, motion.reel_lyrics(6).0), (6.0, 2.0));

        // Neither end of the lyrics can be passed.
        motion.browse_lyrics(-50.0, 10, true);
        assert_eq!(motion.browsed_row(), Some(0));
        motion.browse_lyrics(50.0, 10, true);
        assert_eq!(motion.browsed_row(), Some(9));

        // Back at the sung line the lyrics follow again, without a jump.
        motion.browse_lyrics(-2.0, 10, true);
        assert_eq!(motion.browsed_row(), Some(7));
        wait(&mut motion, 6, 20);
        let before = motion.reel_lyrics(6).0;
        motion.browse_lyrics(-1.0, 10, true);
        assert_eq!(motion.browsed_row(), None);
        assert!((motion.reel_lyrics(6).0 - before).abs() < 1e-9);
        wait(&mut motion, 6, 300);
        assert_eq!(motion.reel_lyrics(6), (6.0, 6.0, 0.0));
        wait(&mut motion, 7, 300);
        assert_eq!(motion.reel_lyrics(7).0, 7.0);
    }

    #[test]
    fn the_song_can_catch_up_with_the_reader() {
        let mut motion = reading();
        motion.browse_lyrics(2.0, 10, true);
        wait(&mut motion, 5, 100);
        assert_eq!(motion.browsed_row(), Some(6));
        wait(&mut motion, 6, 1);
        assert_eq!(motion.browsed_row(), None);
    }

    #[test]
    fn a_touchpad_moves_by_parts_of_a_row_and_settles_on_the_nearest() {
        for animate in [true, false] {
            let rest = |motion: &mut Motion<u32>| match animate {
                true => _ = wait(motion, 4, 200),
                false => motion.snap_lyric_scroll(Some(4), 0.25),
            };
            let mut motion = reading();
            // A nudge is not worth leaving the song for.
            (0..3).for_each(|_| _ = motion.browse_lyrics(0.1, 10, animate));
            rest(&mut motion);
            assert_eq!(motion.browsed_row(), None);

            (0..14).for_each(|_| _ = motion.browse_lyrics(0.1, 10, animate));
            rest(&mut motion);
            assert_eq!(motion.browsed_row(), Some(5), "animate {animate}");
            assert_eq!(motion.reel_lyrics(4).0, 5.0);
            // Passing the sung line quickly does not hold the hand back.
            motion.browse_lyrics(-1.6, 10, animate);
            assert_eq!(motion.browsed_row(), Some(3));
            motion.browse_lyrics(1.3, 10, animate);
            rest(&mut motion);
            assert_eq!(motion.browsed_row(), Some(5));
        }
    }

    #[test]
    fn closing_the_player_returns_to_the_song() {
        let layout = TargetLayout {
            pill_width: 332.0,
            expanded_size: (380.0, EXPANDED_LYRICS_HEIGHT),
            stacked: false,
        };
        let mut motion = reading();
        motion.browse_lyrics(-3.0, 10, true);
        wait(&mut motion, 4, 200);
        motion.show(1, Stage::Compact, layout, 2_000, true, |a, b| a == b);
        // The rows stay while they fade out. The pill shows the song from the first frame.
        wait(&mut motion, 4, 4);
        assert_eq!((motion.pill_lyrics(4).0, motion.reel_lyrics(4).0), (4.0, 1.0));
        wait(&mut motion, 4, 200);
        assert_eq!(motion.reel_lyrics(4), (4.0, 4.0, 0.0));

        // Opened again before it had closed, it glides back.
        motion.show(1, Stage::Expanded, layout, 3_000, true, |a, b| a == b);
        wait(&mut motion, 4, 200);
        motion.browse_lyrics(-2.0, 10, true);
        wait(&mut motion, 4, 200);
        motion.show(1, Stage::Compact, layout, 4_000, true, |a, b| a == b);
        wait(&mut motion, 4, 3);
        motion.show(1, Stage::Expanded, layout, 5_000, true, |a, b| a == b);
        wait(&mut motion, 4, 1);
        assert_eq!(motion.browsed_row(), None);
        assert!(motion.reel_lyrics(4).0 < 3.0);
        wait(&mut motion, 4, 200);
        assert_eq!(motion.reel_lyrics(4).0, 4.0);

        // Another track starts from its own line.
        motion.browse_lyrics(-2.0, 10, true);
        motion.show(2, Stage::Expanded, layout, 6_000, true, |a, b| a == b);
        assert_eq!(motion.browsed_row(), None);
    }

    #[test]
    fn lyric_scroll_glides_critically_retargets_and_clamps_long_seeks() {
        let mut motion = Motion::<u32>::default();
        let layout = TargetLayout {
            pill_width: 332.0,
            expanded_size: (380.0, EXPANDED_LYRICS_HEIGHT),
            stacked: false,
        };
        motion.show(1, Stage::Expanded, layout, 1_000, false, |a, b| a == b);

        // Initial verse mounts directly at its index without animating from 0.
        assert!(!motion.update_lyric_target(Some(4), true));
        assert!((motion.lyric_scroll(4) - 4.0).abs() < 1e-6);

        // Advancing one verse glides monotonically with zero overshoot (critically damped).
        assert!(motion.update_lyric_target(Some(5), true));
        let mut prev = 4.0;
        for _ in 0..80 {
            let moving = motion.advance(1.0 / 120.0, false);
            let cur = motion.lyric_scroll(5);
            assert!(cur >= prev - 1e-6 && cur <= 5.0 + 1e-6);
            prev = cur;
            if !moving {
                break;
            }
        }
        assert!((motion.lyric_scroll(5) - 5.0).abs() < 0.01);

        // Interrupting mid-flight retargets from live presentation value without jumping back.
        assert!(motion.update_lyric_target(Some(6), true));
        for _ in 0..8 {
            motion.advance(1.0 / 120.0, false);
        }
        let mid = motion.lyric_scroll(6);
        assert!(mid > 5.05 && mid < 5.95);
        assert!(motion.update_lyric_target(Some(7), true));
        assert!((motion.lyric_scroll(7) - mid).abs() < 1e-6);
        settle_without_wave(&mut motion);
        assert!((motion.lyric_scroll(7) - 7.0).abs() < 0.01);

        // Long seek clamps the entry distance to a gentle single-verse glide in the seek direction.
        assert!(motion.update_lyric_target(Some(20), true));
        let clamped_fwd = motion.lyric_scroll(20);
        assert!(clamped_fwd > 18.5 && clamped_fwd < 19.0);
        assert!(motion.update_lyric_target(Some(2), true));
        let clamped_back = motion.lyric_scroll(2);
        assert!(clamped_back > 3.0 && clamped_back < 3.5);

        // Reduced motion snaps immediately.
        assert!(!motion.update_lyric_target(Some(9), false));
        assert!((motion.lyric_scroll(9) - 9.0).abs() < 1e-6);
    }

    #[test]
    fn full_verse_width_resize_is_critically_damped_retargetable_and_keeps_content_visible() {
        let mut motion = Motion::<u32>::default();
        let short_layout = TargetLayout {
            pill_width: 240.0,
            expanded_size: (380.0, EXPANDED_LYRICS_HEIGHT),
            stacked: false,
        };
        motion.show(1, Stage::Compact, short_layout, 1_000, false, |a, b| a == b);

        // Widen smoothly for a long full verse: monotonic, zero overshoot, content stays opaque.
        let long_layout = TargetLayout {
            pill_width: 580.0,
            expanded_size: (620.0, EXPANDED_LYRICS_HEIGHT),
            stacked: false,
        };
        assert!(motion.update_layout(long_layout, true));
        let mut prev_w = motion.pose().width;
        for _ in 0..120 {
            let moving = motion.advance(1.0 / 120.0, false);
            let cur_w = motion.pose().width;
            assert!(cur_w >= prev_w - 1e-6 && cur_w <= 580.0 + 1e-4);
            assert!(
                (motion.right_content_alpha(long_layout.pill_width, long_layout.expanded_size.0)
                    - 1.0)
                    .abs()
                    < 1e-6,
                "right content must not fade out while widening for a long verse"
            );
            prev_w = cur_w;
            if !moving {
                break;
            }
        }
        assert!((motion.pose().width - 580.0).abs() < 0.05);

        // Interrupt mid-shrink back to a medium verse without jumping.
        assert!(motion.update_layout(short_layout, true));
        for _ in 0..8 {
            motion.advance(1.0 / 120.0, false);
        }
        let mid_w = motion.pose().width;
        assert!(mid_w > 260.0 && mid_w < 570.0);
        let medium_layout = TargetLayout {
            pill_width: 410.0,
            expanded_size: (450.0, EXPANDED_LYRICS_HEIGHT),
            stacked: false,
        };
        assert!(motion.update_layout(medium_layout, true));
        assert!((motion.pose().width - mid_w).abs() < 1e-6);
        settle_without_wave(&mut motion);
        assert!((motion.pose().width - 410.0).abs() < 0.05);

        // Expanded mode also resizes smoothly without overshoot, and snaps under reduced motion.
        motion.show(1, Stage::Expanded, short_layout, 2_000, false, |a, b| {
            a == b
        });
        assert!(motion.update_layout(long_layout, true));
        let mut prev_exp = motion.pose().width;
        for _ in 0..120 {
            let moving = motion.advance(1.0 / 120.0, false);
            let cur_w = motion.pose().width;
            assert!(cur_w >= prev_exp - 1e-6 && cur_w <= 620.0 + 1e-4);
            prev_exp = cur_w;
            if !moving {
                break;
            }
        }
        assert!((motion.pose().width - 620.0).abs() < 0.05);
        assert!(!motion.update_layout(short_layout, false));
        assert!((motion.pose().width - 380.0).abs() < 1e-4);
    }

    #[test]
    fn sits_below_the_lip_of_a_rolled_up_reisland() {
        let reisland = |minimized| {
            [PeerSlot {
                role: IslandRole::Reisland,
                state: IslandSlotState { visible: true, shown_at_us: 1, target_width: 108.0, minimized },
            }]
        };
        let layout = TargetLayout { pill_width: 220.0, expanded_size: (440.0, 170.0), stacked: false };
        let mut motion = Motion::<u32>::default();
        motion.show(1, Stage::Compact, layout, 1_000, false, |a, b| a == b);
        assert!(motion.set_peers(&reisland(true), true));
        settle_without_wave(&mut motion);
        assert!((motion.pose().top_y - UNDER_MINIMIZED_TOP).abs() < 0.05);
        motion.show(1, Stage::Expanded, layout, 1_100, true, |a, b| a == b);
        settle_without_wave(&mut motion);
        assert!((motion.pose().top_y - UNDER_MINIMIZED_TOP).abs() < 0.05);
        assert!(!motion.bridges_top(), "the lip keeps its own hover");

        assert!(motion.set_peers(&reisland(false), true));
        settle_without_wave(&mut motion);
        assert!((motion.pose().top_y - SURFACE_TOP).abs() < 0.05);
        assert!(motion.bridges_top());
    }

    #[test]
    fn minimized_beside_a_rolled_up_reisland_merges_into_its_lip() {
        let reisland = |minimized| {
            [PeerSlot {
                role: IslandRole::Reisland,
                state: IslandSlotState { visible: true, shown_at_us: 1, target_width: 108.0, minimized },
            }]
        };
        let layout = TargetLayout { pill_width: 220.0, expanded_size: (440.0, 170.0), stacked: false };
        let mut motion = Motion::<u32>::default();
        motion.set_peers(&reisland(true), false);
        motion.show(1, Stage::Compact, layout, 1_000, false, |a, b| a == b);
        assert_eq!(motion.pose().open, 1.0, "a pill below the lip stays visible");

        // Tucks in while still visible, then leaves the lip to ReIsland.
        motion.show(1, Stage::Minimized, layout, 1_100, true, |a, b| a == b);
        for _ in 0..10 {
            motion.advance(0.01, true);
        }
        assert!(motion.pose().open > 0.34, "still opaque on its way up");
        settle_without_wave(&mut motion);
        assert!(motion.pose().open <= 0.002);
        assert!((motion.pose().width - (MINIMIZED_WIDTH + 36.0)).abs() < 0.05);
        assert!(motion.slot_state().is_docked_top());

        // Alone in the lip again, it draws it itself.
        assert!(motion.set_peers(&[], true));
        settle_without_wave(&mut motion);
        assert_eq!(motion.pose().open, 1.0);
        assert!((motion.pose().width - MINIMIZED_WIDTH).abs() < 0.05);

        // Closing out of a shared lip never flashes its glass.
        motion.set_peers(&reisland(true), false);
        motion.show(1, Stage::Minimized, layout, 1_200, false, |a, b| a == b);
        assert!(motion.pose().open <= 0.002);
        motion.close(true);
        for _ in 0..200 {
            assert!(motion.pose().open <= 0.002);
            motion.advance(0.01, true);
        }
        motion.show(2, Stage::Compact, layout, 1_300, false, |a, b| a == b);
        assert_eq!(motion.pose().open, 1.0);
    }

    #[test]
    fn minimizing_and_unminimizing_beside_janodi_choreographs_tray_and_shared_x_axis() {
        let mut jamewi = Motion::<u32>::default();
        let layout = TargetLayout {
            pill_width: 244.0,
            expanded_size: (336.0, EXPANDED_HEIGHT),
            stacked: false,
        };
        let janodi_peer = IslandSlotState {
            visible: true,
            shown_at_us: 2_000,
            target_width: 280.0,
            minimized: false,
        };

        // Start side-by-side: JAMeWi on the left, JANODI on the right.
        jamewi.show(1, Stage::Expanded, layout, 1_000, false, |a, b| a == b);
        jamewi.set_peer(janodi_peer, false);
        let initial_x = jamewi.pose().x_offset;
        assert!(initial_x < -100.0);
        assert!((jamewi.pose().top_y - SURFACE_TOP).abs() < 0.05);

        // Minimize JAMeWi while JANODI is still showing: advertises docked-top tray state
        // immediately and smoothly arcs UP into the top center tray above JANODI.
        assert!(jamewi.show(1, Stage::Minimized, layout, 2_500, true, |a, b| a == b));
        assert!(jamewi.slot_state().is_docked_top());
        assert!(!jamewi.slot_state().occupies_horizontal_row());

        // Mid-flight: vertical tuck leads horizontal centering, zero overshoot past x = 0 or top bezel.
        let mut prev_x = initial_x;
        let mut prev_y = SURFACE_TOP;
        let mut saw_midflight = false;
        for step in 0..240 {
            let moving = jamewi.advance(1.0 / 120.0, false);
            let pose = jamewi.pose();
            assert!(pose.x_offset <= 0.3 && (pose.x_offset >= prev_x - 1e-4 || pose.x_offset > -0.1));
            assert!(pose.top_y <= prev_y + 1e-4 && pose.top_y >= MINIMIZED_TOP_Y - 0.05);
            if step == 10 {
                saw_midflight = true;
                let x_prog = (pose.x_offset - initial_x) / (0.0 - initial_x);
                let y_prog = (pose.top_y - SURFACE_TOP) / (MINIMIZED_TOP_Y - SURFACE_TOP);
                assert!(
                    y_prog > x_prog,
                    "vertical tuck ({y_prog:.3}) should lead horizontal centering ({x_prog:.3})"
                );
            }
            prev_x = pose.x_offset;
            prev_y = pose.top_y;
            if !moving {
                break;
            }
        }
        assert!(saw_midflight);
        assert!(jamewi.pose().x_offset.abs() < 0.05);
        assert!((jamewi.pose().top_y - MINIMIZED_TOP_Y).abs() < 0.05);

        // Unminimize while JANODI is still showing: joins the shared x-axis with a soft landing.
        assert!(jamewi.show(1, Stage::Expanded, layout, 3_000, true, |a, b| a == b));
        let slot = jamewi.slot_state();
        assert!(slot.occupies_horizontal_row());
        assert!(!slot.is_docked_top());
        assert_eq!(slot.shown_at_us, 3_000);

        let expected_x = (janodi_peer.target_width + ISLAND_GAP) * 0.5;
        for _ in 0..240 {
            let moving = jamewi.advance(1.0 / 120.0, false);
            let pose = jamewi.pose();
            // Like its neighbours it lands with a slight rebound, never a bounce.
            assert!(pose.x_offset >= -1e-4 && pose.x_offset <= expected_x * 1.045);
            assert!(pose.top_y <= SURFACE_TOP + 2.0);
            if !moving {
                break;
            }
        }
        assert!((jamewi.pose().x_offset - expected_x).abs() < 0.05);
        assert!((jamewi.pose().top_y - SURFACE_TOP).abs() < 0.05);

        // Closing while minimized beside JANODI slips quietly into the top bezel at x = 0.
        jamewi.show(1, Stage::Minimized, layout, 3_500, false, |a, b| a == b);
        assert!(jamewi.pose().x_offset.abs() < 1e-4);
        assert!(jamewi.close(true));
        for _ in 0..240 {
            let moving = jamewi.advance(1.0 / 120.0, false);
            assert!(
                jamewi.pose().x_offset.abs() < 1e-4,
                "closing while minimized must stay centered at x = 0"
            );
            if !moving {
                break;
            }
        }
        assert!(jamewi.is_hidden_at_rest());
    }

    #[test]
    fn switching_soundtracks_morphs_critically_damped_slides_directionally_and_rolls_counter() {
        let mut motion = Motion::<u32>::default();
        let no_lyrics = TargetLayout {
            pill_width: 248.0,
            expanded_size: (336.0, EXPANDED_HEIGHT),
            stacked: true,
        };
        let with_lyrics = TargetLayout {
            pill_width: 320.0,
            expanded_size: (380.0, EXPANDED_LYRICS_HEIGHT),
            stacked: true,
        };

        motion.show_with_dir(1, Stage::Expanded, no_lyrics, 1_000, false, 0, |a, b| a == b);
        assert!(!motion.update_counter_label(Some("1/3".into()), 0, false));
        assert!((motion.stack_chrome_alpha() - 1.0).abs() < 1e-4);
        assert_eq!(motion.pose().height, EXPANDED_HEIGHT);

        // Switch forward (`1/3 -> 2/3`, dir = +1): shell morphs height critically damped (no overshoot),
        // outgoing face fades out drifting left, incoming face enters from right, and counter rolls.
        assert!(motion.show_with_dir(2, Stage::Expanded, with_lyrics, 1_500, true, 1, |a, b| a == b));
        assert!(motion.update_counter_label(Some("2/3".into()), 1, true));
        assert!(motion.counter_roll().is_some());
        assert_eq!(motion.faces.len(), 2);

        let mut max_h = 0.0_f64;
        let mut saw_out_left = false;
        let mut saw_in_right = false;
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0, false);
            max_h = max_h.max(motion.pose().height);
            if motion.faces.len() > 1 {
                if motion.faces[0].slide_offset(true) < -0.5 {
                    saw_out_left = true;
                }
                assert_eq!(
                    motion.faces[1].opacity, 0.0,
                    "incoming track must wait for outgoing fade-out to avoid muddy overlap"
                );
            } else if motion.faces[0].opacity < 0.99 && motion.faces[0].slide_offset(true) > 0.5 {
                saw_in_right = true;
            }
            if !moving {
                break;
            }
        }
        assert!(saw_out_left, "forward switch outgoing face should drift left");
        assert!(saw_in_right, "forward switch incoming face should enter from right");
        assert!(
            max_h <= EXPANDED_LYRICS_HEIGHT + 0.05,
            "soundtrack height morph must be critically damped without overshoot (saw {max_h})"
        );
        assert!((motion.pose().height - EXPANDED_LYRICS_HEIGHT).abs() < 0.05);
        assert!(motion.counter_roll().is_none());

        // Rapid multi-click (`2/3 -> 3/3 -> 1/3`) drops unseen intermediate faces and reverses cleanly.
        assert!(motion.show_with_dir(3, Stage::Expanded, with_lyrics, 2_000, true, 1, |a, b| a == b));
        for _ in 0..4 {
            motion.advance(1.0 / 120.0, false);
        }
        assert!(motion.show_with_dir(1, Stage::Expanded, no_lyrics, 2_100, true, -1, |a, b| a == b));
        assert!(motion.update_counter_label(Some("1/3".into()), -1, true));
        assert_eq!(motion.faces.len(), 2);
        assert_eq!(motion.faces[1].card, 1);

        // Hover feedback on switcher chevrons settles under 200ms.
        assert!(motion.set_hovered(true, Some(ControlId::TrackNext), true));
        settle_without_wave(&mut motion);
        assert!((motion.control_focus(ControlId::TrackNext) - 1.0).abs() < 1e-4);

        // Transitioning back to single track (`stacked = false`) smoothly fades out stack_chrome
        // while keeping `last_counter_label` available for the exit animation.
        let single_layout = TargetLayout {
            stacked: false,
            ..no_lyrics
        };
        assert!(motion.update_layout(single_layout, true));
        assert_eq!(motion.last_counter_label(), Some("1/3"));
        motion.advance(0.03, false);
        let mid_chrome = motion.stack_chrome_alpha();
        assert!(mid_chrome > 0.1 && mid_chrome < 0.95);
        settle_without_wave(&mut motion);
        assert!(motion.stack_chrome_alpha() < 0.005);

        // Reduced motion keeps directional slide at zero and snaps immediately.
        assert!(!motion.show_with_dir(2, Stage::Expanded, with_lyrics, 3_000, false, 1, |a, b| a == b));
        assert_eq!(motion.faces[0].slide_offset(false), 0.0);
        assert!(!motion.update_counter_label(Some("2/3".into()), 1, false));
        assert!(motion.counter_roll().is_none());
    }
}
