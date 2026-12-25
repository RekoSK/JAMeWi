//! Shape each cue once. Playback moves a clip across glyph advances in reading
//! order, including right-to-left runs, ligatures and partially filled glyphs,
//! and drives both the compact lyric strip and the expanded 3-verse scrolling reel.
use std::cell::{OnceCell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gtk::cairo::{self, Context};
use gtk::pango::{EllipsizeMode, Layout, Weight, SCALE};

use super::{PRESSED,
    color, lerp, lerp_rgb, make_layout, rounded_rect, smoothstep, with_measure_context, Palette,
    Rect, Rgb, COMPACT_TITLE_SIZE,
};
use crate::captions::{Cue, Timeline};
use crate::motion::press_scale;

pub(super) const REEL_HEIGHT: f64 = 74.0;
pub(super) const REEL_ROW_PITCH: f64 = 24.0;
pub(super) const REEL_ROW_HIT_H: f64 = 22.0;
pub(super) const REEL_PAD_X: f64 = 10.0;

pub(super) const REEL_ACTIVE_SIZE: f64 = 14.5;
const REEL_NEIGHBOR_SIZE: f64 = 11.8;
const COMPACT_ROLL_SHIFT: f64 = 13.0;
const SHAPE_CACHE_CAPACITY: usize = 24;

#[derive(Clone, Copy, Default)]
pub(super) struct ReelInteraction {
    pub can_seek: bool,
    pub prev_hover: f64,
    pub prev_press: f64,
    pub next_hover: f64,
    pub next_press: f64,
}

#[derive(Clone, Copy)]
struct Advance {
    from: f64,
    to: f64,
}

struct Word {
    bytes: Range<usize>,
    runs: Vec<Advance>,
    width: f64,
}

impl Word {
    fn shape(layout: &Layout, text: &str, bytes: Range<usize>) -> Self {
        let mut runs: Vec<Advance> = Vec::new();
        let mut previous = None;
        for (i, _) in text[bytes.clone()].char_indices() {
            let rect = layout.index_to_pos((i + bytes.start) as i32);
            let pair = (rect.x(), rect.width());
            // Pango can return the same grapheme rectangle for combining marks.
            if rect.width() == 0 || previous == Some(pair) {
                continue;
            }
            previous = Some(pair);
            let from = f64::from(rect.x()) / f64::from(SCALE);
            let to = f64::from(rect.x() + rect.width()) / f64::from(SCALE);
            if let Some(last) = runs.last_mut() {
                if last.to == from && (last.to - last.from).signum() == (to - from).signum() {
                    last.to = to;
                    continue;
                }
            }
            runs.push(Advance { from, to });
        }
        let width = runs.iter().map(|r| (r.to - r.from).abs()).sum();
        Self { bytes, runs, width }
    }

    fn reveal(&self, fraction: f64, mut segment: impl FnMut(f64, f64)) -> Option<f64> {
        let mut remaining = self.width * fraction.clamp(0.0, 1.0);
        let mut cursor = None;
        for r in &self.runs {
            let advance = r.to - r.from;
            let distance = advance.abs();
            let used = remaining.min(distance);
            let x = r.from + advance.signum() * used;
            segment(r.from, x);
            cursor = Some(x);
            if remaining <= distance {
                break;
            }
            remaining -= distance;
        }
        cursor
    }
}

struct Shaped {
    text: String,
    family: String,
    size_bits: u64,
    ellipsize_w: i32,
    size: f64,
    layout: Layout,
    line_w: f64,
    line_h: f64,
    ellipsized: OnceCell<(Layout, f64, f64)>,
    words: Vec<Word>,
}

impl Shaped {
    fn ellipsized_layout(&self) -> (&Layout, f64, f64) {
        let (layout, w, h) = self.ellipsized.get_or_init(|| {
            with_measure_context(|cr| {
                let ellipsized = make_layout(cr, &self.family, self.size, Weight::Semibold, &self.text);
                ellipsized.set_single_paragraph_mode(true);
                ellipsized.set_width(self.ellipsize_w * SCALE);
                ellipsized.set_ellipsize(EllipsizeMode::End);
                let (w, h) = ellipsized.pixel_size();
                (ellipsized, f64::from(w), f64::from(h))
            })
        });
        (layout, *w, *h)
    }
}

thread_local! {
    static CACHE: RefCell<Vec<Rc<Shaped>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn clear_cache() {
    CACHE.with(|c| c.borrow_mut().clear());
}

fn shape(cue: &Cue, family: &str, size: f64, max_width: f64) -> Rc<Shaped> {
    let size_bits = size.to_bits();
    let ellipsize_w = max_width.round().max(1.0) as i32;
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(idx) = cache.iter().position(|c| {
            c.family == family
                && c.size_bits == size_bits
                && c.ellipsize_w == ellipsize_w
                && c.text == cue.text
                && c.words.len() == cue.spans.len()
                && c.words
                    .iter()
                    .zip(&cue.spans)
                    .all(|(w, s)| w.bytes == s.bytes)
        }) {
            let hit = cache.remove(idx);
            cache.push(hit.clone());
            return hit;
        }
        let shaped = with_measure_context(|cr| {
            let layout = make_layout(cr, family, size, Weight::Semibold, &cue.text);
            layout.set_single_paragraph_mode(true);
            let (pw, ph) = layout.pixel_size();
            let words = cue
                .spans
                .iter()
                .map(|s| Word::shape(&layout, &cue.text, s.bytes.clone()))
                .collect();
            Rc::new(Shaped {
                text: cue.text.clone(),
                family: family.into(),
                size_bits,
                ellipsize_w,
                size,
                layout,
                line_w: f64::from(pw),
                line_h: f64::from(ph),
                ellipsized: OnceCell::new(),
                words,
            })
        });
        if cache.len() >= SHAPE_CACHE_CAPACITY {
            cache.remove(0);
        }
        cache.push(shaped.clone());
        shaped
    })
}

fn paint(cr: &Context, layout: &Layout, line_h: f64, x: f64, cy: f64, rgb: Rgb, alpha: f64) {
    cr.move_to(x, cy - line_h * 0.5);
    color(cr, rgb, alpha);
    pangocairo::functions::show_layout(cr, layout);
}

#[allow(clippy::too_many_arguments)]
fn draw_timed_line(
    cr: &Context,
    shaped: &Shaped,
    cue: &Cue,
    pos: u64,
    clip_x: f64,
    cy: f64,
    viewport_w: f64,
    clip_h: f64,
    scale: f64,
    centered: bool,
    pan_strength: f64,
    base_rgb: Rgb,
    sung_rgb: Rgb,
    alpha: f64,
    animate: bool,
) -> Result<(), cairo::Error> {
    let viewport = (viewport_w / scale).max(1.0);
    let line_width = shaped.line_w;
    let active = cue.sweep(pos).and_then(|(span, fraction)| {
        let i = shaped
            .words
            .binary_search_by_key(&span.bytes.start, |w| w.bytes.start)
            .ok()?;
        Some((i, if animate { fraction } else { 1.0 }))
    });
    let draw_x = if centered && line_width <= viewport {
        clip_x + (viewport_w - line_width * scale) * 0.5
    } else {
        let start = shaped.layout.index_to_pos(0);
        let focus = active
            .and_then(|(i, f)| shaped.words[i].reveal(f, |_, _| {}))
            .unwrap_or(f64::from(start.x()) / f64::from(SCALE));
        let anchor = if start.width() < 0 { 0.4 } else { 0.6 };
        let offset = (focus - viewport * anchor).clamp(0.0, (line_width - viewport).max(0.0))
            * pan_strength.clamp(0.0, 1.0);
        clip_x - offset * scale
    };

    cr.save()?;
    cr.rectangle(clip_x, cy - clip_h * 0.5, viewport_w, clip_h);
    cr.clip();
    cr.translate(draw_x, cy);
    cr.scale(scale, scale);
    paint(cr, &shaped.layout, shaped.line_h, 0.0, 0.0, base_rgb, alpha);
    if let Some((i, fraction)) = active {
        let half_h = clip_h / scale;
        let mut pending: Option<(f64, f64)> = None;
        let mut add_clip = |a: f64, b: f64| {
            let x0 = a.min(b);
            let x1 = a.max(b);
            if x1 <= x0 {
                return;
            }
            match &mut pending {
                Some((p0, p1)) if x0 <= *p1 + 1e-4 && x1 >= *p0 - 1e-4 => {
                    *p0 = (*p0).min(x0);
                    *p1 = (*p1).max(x1);
                }
                Some((p0, p1)) => {
                    cr.rectangle(*p0, -half_h, *p1 - *p0, half_h * 2.0);
                    *p0 = x0;
                    *p1 = x1;
                }
                None => pending = Some((x0, x1)),
            }
        };
        cr.new_path();
        for word in &shaped.words[..i] {
            word.reveal(1.0, &mut add_clip);
        }
        shaped.words[i].reveal(fraction, &mut add_clip);
        if let Some((p0, p1)) = pending {
            cr.rectangle(p0, -half_h, p1 - p0, half_h * 2.0);
        }
        cr.clip();
        paint(cr, &shaped.layout, shaped.line_h, 0.0, 0.0, sung_rgb, alpha);
    }
    cr.restore()
}

/// Draws the compact Dynamic Island pill lyric strip (strictly lyrics, never the song title).
/// Scrolls smoothly across verse boundaries using the shared `scroll_pos` spring.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_compact(
    cr: &Context,
    family: &str,
    timeline: &Timeline,
    focus_idx: usize,
    scroll_pos: f64,
    pos: u64,
    rect: Rect,
    target_w: f64,
    palette: &Palette,
    alpha: f64,
    animate: bool,
    high_contrast: bool,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 || rect.w <= 1.0 || timeline.len() == 0 {
        return Ok(());
    }
    let upcoming = lerp_rgb(
        palette.capsule_fill(),
        palette.text_primary,
        if high_contrast { 0.78 } else { 0.62 },
    );
    let base_cy = rect.y + rect.h * 0.5;
    let clip_h = rect.h + 4.0;
    let shape_w = target_w.max(rect.w);
    let first = (scroll_pos.floor() as isize - 1).max(0) as usize;
    let last =
        ((scroll_pos.ceil() as isize) + 1).min(timeline.len().saturating_sub(1) as isize) as usize;

    cr.save()?;
    cr.rectangle(rect.x, base_cy - clip_h * 0.5, rect.w, clip_h);
    cr.clip();

    for idx in first..=last {
        let delta = idx as f64 - scroll_pos;
        if delta.abs() >= 0.96 {
            continue;
        }
        let Some(cue) = timeline.get(idx) else {
            continue;
        };
        let line_alpha = alpha * (1.0 - smoothstep(0.0, 0.88, delta.abs()));
        if line_alpha <= 0.004 {
            continue;
        }
        let cy = base_cy + delta * COMPACT_ROLL_SHIFT;
        let shaped = shape(cue, family, COMPACT_TITLE_SIZE, shape_w);
        if cue.spans.is_empty() {
            let rgb = if pos < cue.start_us {
                upcoming
            } else {
                palette.text_primary
            };
            let (layout, line_h) = if idx != focus_idx || shaped.line_w <= shape_w + 0.5 {
                (&shaped.layout, shaped.line_h)
            } else {
                let (l, _, h) = shaped.ellipsized_layout();
                (l, h)
            };
            paint(cr, layout, line_h, rect.x, cy, rgb, line_alpha);
        } else {
            draw_timed_line(
                cr,
                &shaped,
                cue,
                pos,
                rect.x,
                cy,
                rect.w,
                clip_h,
                1.0,
                false,
                1.0,
                upcoming,
                palette.text_primary,
                line_alpha,
                animate,
            )?;
        }
    }

    cr.restore()
}

/// Draws the expanded 3-verse scrolling lyrics reel between the progress bar and transport
/// buttons, with peripheral de-emphasis, smooth scale/opacity focus, and clickable prev/next rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_reel(
    cr: &Context,
    family: &str,
    timeline: &Timeline,
    focus_idx: usize,
    scroll_pos: f64,
    pos: u64,
    reel: Rect,
    target_text_w: f64,
    interaction: ReelInteraction,
    palette: &Palette,
    alpha: f64,
    animate: bool,
    high_contrast: bool,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 || reel.w <= 8.0 || reel.h <= 8.0 || timeline.len() == 0 {
        return Ok(());
    }

    let reel_cy = reel.y + reel.h * 0.5;
    let text_x = reel.x + REEL_PAD_X;
    let text_w = (reel.w - REEL_PAD_X * 2.0).max(24.0);
    let shape_w = target_text_w.max(text_w);
    let upcoming = lerp_rgb(
        palette.capsule_fill(),
        palette.text_primary,
        if high_contrast { 0.78 } else { 0.60 },
    );

    cr.save()?;
    cr.rectangle(reel.x, reel.y, reel.w, reel.h);
    cr.clip();

    // 1. Anchored hover/press pills behind the clickable previous and next verse rows.
    if interaction.can_seek {
        if focus_idx > 0 {
            draw_neighbor_pill(
                cr,
                Rect {
                    x: reel.x,
                    y: reel_cy - REEL_ROW_PITCH - REEL_ROW_HIT_H * 0.5,
                    w: reel.w,
                    h: REEL_ROW_HIT_H,
                },
                interaction.prev_hover,
                interaction.prev_press,
                palette,
                high_contrast,
                alpha,
            )?;
        }
        if focus_idx + 1 < timeline.len() {
            draw_neighbor_pill(
                cr,
                Rect {
                    x: reel.x,
                    y: reel_cy + REEL_ROW_PITCH - REEL_ROW_HIT_H * 0.5,
                    w: reel.w,
                    h: REEL_ROW_HIT_H,
                },
                interaction.next_hover,
                interaction.next_press,
                palette,
                high_contrast,
                alpha,
            )?;
        }
    }

    // 2. Verses around `scroll_pos`: previous (above), active (center), next (below), plus
    //    entering/exiting lines dissolving smoothly past `|delta| = 1.0..1.48`.
    let first = (scroll_pos.floor() as isize - 2).max(0) as usize;
    let last =
        ((scroll_pos.ceil() as isize) + 2).min(timeline.len().saturating_sub(1) as isize) as usize;
    let neighbor_scale = REEL_NEIGHBOR_SIZE / REEL_ACTIVE_SIZE;
    let dim_base = if high_contrast { 0.68 } else { 0.44 };

    for idx in first..=last {
        let delta = idx as f64 - scroll_pos;
        let edge_alpha = 1.0 - smoothstep(1.0, 1.48, delta.abs());
        if edge_alpha <= 0.004 {
            continue;
        }
        let Some(cue) = timeline.get(idx) else {
            continue;
        };

        let focus = 1.0 - smoothstep(0.0, 1.0, delta.abs());
        let is_prev = interaction.can_seek && focus_idx > 0 && idx == focus_idx - 1;
        let is_next = interaction.can_seek && idx == focus_idx + 1;
        let row_hover = if is_prev {
            interaction.prev_hover
        } else if is_next {
            interaction.next_hover
        } else {
            0.0
        };
        let row_press = if is_prev {
            interaction.prev_press
        } else if is_next {
            interaction.next_press
        } else {
            0.0
        };
        let row_pressed = row_press > PRESSED;

        let size_scale = lerp(neighbor_scale, 1.0, focus);
        let interact_scale = press_scale(0.975, row_press)
            * (1.0 + 0.015 * row_hover * (1.0 - focus) * (1.0 - row_press.clamp(0.0, 1.0)));
        let scale = size_scale * interact_scale;

        let neighbor_alpha = lerp(dim_base, 0.92, if row_pressed { 1.0 } else { row_hover });
        let line_alpha = alpha * edge_alpha * lerp(neighbor_alpha, 1.0, focus);
        if line_alpha <= 0.004 {
            continue;
        }

        let neighbor_rgb = lerp_rgb(
            palette.text_suggestion,
            palette.text_primary,
            if high_contrast {
                0.65
            } else {
                0.45 + 0.45 * if row_pressed { 1.0 } else { row_hover }
            },
        );
        let cy = reel_cy + delta * REEL_ROW_PITCH;
        let shaped = shape(cue, family, REEL_ACTIVE_SIZE, shape_w);
        let line_width = shaped.line_w;
        let fits_unclipped = line_width * scale <= shape_w + 0.5;

        if !cue.spans.is_empty() && focus > 0.01 {
            let base_rgb = lerp_rgb(neighbor_rgb, upcoming, focus);
            let sung_rgb = lerp_rgb(neighbor_rgb, palette.text_primary, focus);
            draw_timed_line(
                cr,
                &shaped,
                cue,
                pos,
                text_x,
                cy,
                text_w,
                REEL_ROW_PITCH + 6.0,
                scale,
                true,
                focus,
                base_rgb,
                sung_rgb,
                line_alpha,
                animate,
            )?;
        } else {
            let active_rgb = if pos < cue.start_us {
                upcoming
            } else {
                palette.text_primary
            };
            let rgb = lerp_rgb(neighbor_rgb, active_rgb, focus);
            let (layout, layout_w, layout_h) = if fits_unclipped {
                (&shaped.layout, line_width, shaped.line_h)
            } else {
                shaped.ellipsized_layout()
            };
            let draw_x = if fits_unclipped {
                text_x + (text_w - layout_w * scale) * 0.5
            } else {
                text_x + ((text_w - layout_w * scale) * 0.5).max(0.0)
            };
            cr.save()?;
            cr.rectangle(
                text_x,
                cy - (REEL_ROW_PITCH + 6.0) * 0.5,
                text_w,
                REEL_ROW_PITCH + 6.0,
            );
            cr.clip();
            cr.translate(draw_x, cy);
            cr.scale(scale, scale);
            paint(cr, layout, layout_h, 0.0, 0.0, rgb, line_alpha);
            cr.restore()?;
        }
    }

    cr.restore()
}

fn draw_neighbor_pill(
    cr: &Context,
    rect: Rect,
    hover: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let pressed = press > PRESSED;
    if !pressed && hover <= 0.005 {
        return Ok(());
    }
    let (cx, cy) = rect.center();
    let zoom = press_scale(0.985, press);
    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }
    rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 8.0);
    let bg_alpha = if pressed { 0.72 } else { 0.46 * hover } * alpha;
    color(cr, palette.recessed_fill(), bg_alpha);
    cr.fill_preserve()?;
    cr.set_line_width(if high_contrast { 1.3 } else { 0.85 });
    let border_tint = lerp_rgb(palette.capsule_border, palette.text_primary, 0.22 * hover);
    let border_alpha = if high_contrast {
        0.85 * hover.max(f64::from(pressed))
    } else if pressed {
        0.52
    } else {
        0.28 * hover
    } * alpha;
    color(cr, border_tint, border_alpha);
    cr.stroke()?;
    cr.restore()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::captions::TimedSpan;

    fn pixels(text: &str, timed: bool, pos: u64, animate: bool) -> Vec<u8> {
        let cue = Cue {
            text: text.into(),
            start_us: 0,
            end_us: 1_000_000,
            spans: if timed {
                vec![TimedSpan {
                    start_us: 0,
                    end_us: 1_000_000,
                    bytes: 0..text.len(),
                }]
            } else {
                vec![]
            },
        };
        let timeline = Timeline::new(vec![cue]).unwrap();
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 96, 38).unwrap();
        {
            let cr = Context::new(&surface).unwrap();
            let rect = Rect {
                x: 4.0,
                y: 4.0,
                w: 84.0,
                h: 28.0,
            };
            let palette = Palette {
                text_suggestion: (0.1, 0.1, 0.1),
                text_primary: (1.0, 1.0, 1.0),
                ..Palette::default()
            };
            draw_compact(
                &cr, "Sans", &timeline, 0, 0.0, pos, rect, rect.w, &palette, 1.0, animate, false,
            )
            .unwrap();
        }
        let data = surface.data().unwrap().to_vec();
        data
    }

    #[test]
    fn sweep_moves_inside_one_glyph_and_reverses_on_seek() {
        let frames: Vec<_> = [200_000, 500_000, 800_000, 200_000]
            .into_iter()
            .map(|p| pixels("W", true, p, true))
            .collect();
        let changes = |a: &[u8], b: &[u8]| {
            (0..96)
                .filter(|x| {
                    (0..38).any(|y| {
                        let i = (y * 96 + x) * 4;
                        a[i..i + 4] != b[i..i + 4]
                    })
                })
                .collect::<Vec<_>>()
        };
        let left = changes(&frames[0], &frames[1]);
        let right = changes(&frames[1], &frames[2]);
        assert!(!left.is_empty() && !right.is_empty());
        assert!(left[0] < right[0]);
        assert_eq!(frames[0], frames[3]);
        let rtl = [200_000, 500_000, 800_000].map(|p| pixels("שלום", true, p, true));
        assert!(changes(&rtl[0], &rtl[1])[0] > changes(&rtl[1], &rtl[2])[0]);
    }

    #[test]
    fn reduced_motion_and_line_only_cues_hold_steady() {
        for (timed, animated) in [(false, true), (true, false)] {
            assert_eq!(
                pixels("Steady", timed, 200_000, animated),
                pixels("Steady", timed, 800_000, animated)
            );
        }
    }

    #[test]
    fn reel_renders_prev_current_and_next_verses_and_scrolls_vertically() {
        let cues = vec![
            Cue {
                start_us: 0,
                end_us: 2_000_000,
                text: "First verse line".into(),
                spans: vec![],
            },
            Cue {
                start_us: 2_500_000,
                end_us: 5_000_000,
                text: "Second active verse".into(),
                spans: vec![TimedSpan {
                    start_us: 2_500_000,
                    end_us: 5_000_000,
                    bytes: 0..19,
                }],
            },
            Cue {
                start_us: 5_500_000,
                end_us: 8_000_000,
                text: "Third upcoming verse".into(),
                spans: vec![],
            },
        ];
        let timeline = Timeline::new(cues).unwrap();
        let palette = Palette {
            text_suggestion: (0.5, 0.5, 0.5),
            text_primary: (1.0, 1.0, 1.0),
            ..Palette::default()
        };
        let reel = Rect {
            x: 14.0,
            y: 4.0,
            w: 352.0,
            h: REEL_HEIGHT,
        };
        let render = |scroll_pos: f64, pos: u64| {
            let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 380, 84).unwrap();
            {
                let cr = Context::new(&surface).unwrap();
                draw_reel(
                    &cr,
                    "Sans",
                    &timeline,
                    1,
                    scroll_pos,
                    pos,
                    reel,
                    reel.w - REEL_PAD_X * 2.0,
                    ReelInteraction::default(),
                    &palette,
                    1.0,
                    true,
                    false,
                )
                .unwrap();
            }
            let data = surface.data().unwrap().to_vec();
            data
        };
        let settled = render(1.0, 3_500_000);
        let scrolling = render(1.45, 3_500_000);
        assert_ne!(settled, scrolling);

        let band_has_ink = |buf: &[u8], y0: usize, y1: usize| {
            (y0..y1).any(|y| (20..360).any(|x| buf[(y * 380 + x) * 4 + 3] > 20))
        };
        // Center is y = 41; prev at 17, active at 41, next at 65.
        assert!(
            band_has_ink(&settled, 8, 26),
            "previous verse visible above"
        );
        assert!(
            band_has_ink(&settled, 32, 50),
            "active verse visible in center"
        );
        assert!(band_has_ink(&settled, 56, 74), "next verse visible below");
    }
}
