use std::cell::{Cell, RefCell};
use std::sync::Arc;

use gtk::cairo::{self, Context, Format, ImageSurface};
use gtk::pango::{Layout, Weight, WrapMode, SCALE};

use super::{
    color, configure_crisp_context, make_layout, raster_device_scale, rgb_bits,
    surface_device_scale, with_measure_context, Palette, Rect,
};

const TEXT_SIZE: f64 = 12.0;
const SIDE_PADDING: f64 = 8.0;
const SCROLL_STEP: f64 = 36.0;

pub(super) struct PlainLyrics {
    text: Arc<str>,
    offset: Cell<f64>,
    layout: RefCell<Option<WrappedLayout>>,
}

struct CachedPlainSurface {
    fg: [u64; 3],
    sx_bits: u64,
    sy_bits: u64,
    sub_x_bits: u64,
    sub_y_bits: u64,
    surface: ImageSurface,
    draw_x: f64,
    draw_y: f64,
}

struct WrappedLayout {
    width: i32,
    font: String,
    layout: Layout,
    height: f64,
    cached_surface: RefCell<Option<CachedPlainSurface>>,
}

impl PlainLyrics {
    pub(super) fn new(text: Arc<str>) -> Self {
        Self {
            text,
            offset: Cell::new(0.0),
            layout: RefCell::new(None),
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    fn with_layout<T>(
        &self,
        font: &str,
        reel: Rect,
        use_layout: impl FnOnce(&WrappedLayout) -> T,
    ) -> T {
        let width = ((reel.w - 2.0 * SIDE_PADDING).floor() as i32).max(1);
        let mut cached = self.layout.borrow_mut();
        if !cached
            .as_ref()
            .is_some_and(|item| item.width == width && item.font == font)
        {
            let layout = with_measure_context(|cr| {
                let layout = make_layout(cr, font, TEXT_SIZE, Weight::Normal, &self.text);
                layout.set_width(width * SCALE);
                layout.set_wrap(WrapMode::WordChar);
                layout.set_spacing(3 * SCALE);
                layout
            });
            let height = f64::from(layout.pixel_size().1);
            *cached = Some(WrappedLayout {
                width,
                font: font.to_owned(),
                layout,
                height,
                cached_surface: RefCell::new(None),
            });
        }
        use_layout(cached.as_ref().expect("wrapped lyrics layout"))
    }

    pub(super) fn scroll(&self, font: &str, reel: Rect, delta: f64) -> bool {
        self.with_layout(font, reel, |item| {
            let max_offset = (item.height - reel.h).max(0.0);
            let next =
                (self.offset.get().min(max_offset) + delta * SCROLL_STEP).clamp(0.0, max_offset);
            self.offset.replace(next) != next
        })
    }

    pub(super) fn draw(
        &self,
        cr: &Context,
        font: &str,
        reel: Rect,
        palette: &Palette,
        alpha: f64,
    ) -> Result<(), cairo::Error> {
        if alpha <= 0.004 {
            return Ok(());
        }
        self.with_layout(font, reel, |item| {
            let max_offset = (item.height - reel.h).max(0.0);
            let offset = self.offset.get().min(max_offset);

            cr.save()?;
            cr.rectangle(reel.x, reel.y, reel.w, reel.h);
            cr.clip();

            let mat = cr.matrix();
            let (sx, sy) = raster_device_scale(cr);
            let (dst_sx, dst_sy) = surface_device_scale(cr);
            let axis_aligned = mat.xy().abs() < 1e-6
                && mat.yx().abs() < 1e-6
                && mat.xx() > 0.0
                && mat.yy() > 0.0;
            let unit_device_ratio = axis_aligned
                && (mat.xx() * dst_sx - sx).abs() < 1e-3
                && (mat.yy() * dst_sy - sy).abs() < 1e-3;
            let px_raw = reel.x + SIDE_PADDING;
            let py_raw = reel.y - offset;
            let dev_px = (mat.xx() * px_raw + mat.x0()) * dst_sx;
            let dev_py = (mat.yy() * py_raw + mat.y0()) * dst_sy;
            let exact_pixels = unit_device_ratio
                && (dev_px - dev_px.round()).abs() < 1e-3
                && (dev_py - dev_py.round()).abs() < 1e-3;

            if exact_pixels {
                let snap_px = (dev_px.round() / dst_sx - mat.x0()) / mat.xx();
                let snap_py = (dev_py.round() / dst_sy - mat.y0()) / mat.yy();
                let fg_bits = rgb_bits(palette.text_primary);
                let sx_bits = sx.to_bits();
                let sy_bits = sy.to_bits();
                let cached_hit = {
                    let slot = item.cached_surface.borrow();
                    slot.as_ref()
                        .filter(|c| {
                            c.fg == fg_bits
                                && c.sx_bits == sx_bits
                                && c.sy_bits == sy_bits
                                && c.sub_x_bits == 0
                                && c.sub_y_bits == 0
                        })
                        .map(|c| (c.surface.clone(), c.draw_x, c.draw_y))
                };
                let rendered = if let Some(hit) = cached_hit {
                    Some(hit)
                } else {
                    let (ink, logical) = item.layout.pixel_extents();
                    let x0 = ink.x().min(logical.x()) - 2;
                    let y0 = ink.y().min(logical.y()) - 2;
                    let x1 = (ink.x() + ink.width()).max(logical.x() + logical.width()) + 2;
                    let y1 = (ink.y() + ink.height()).max(logical.y() + logical.height()) + 2;
                    let lw = x1 - x0;
                    let lh = y1 - y0;
                    if lw > 0 && lh > 0 {
                        let surf = ImageSurface::create(
                            Format::ARgb32,
                            (f64::from(lw) * sx).ceil() as i32 + 1,
                            (f64::from(lh) * sy).ceil() as i32 + 1,
                        )?;
                        surf.set_device_scale(sx, sy);
                        let base_x = (f64::from(-x0) * sx).round() / sx;
                        let base_y = (f64::from(-y0) * sy).round() / sy;
                        {
                            let ctx = Context::new(&surf)?;
                            configure_crisp_context(&ctx);
                            pangocairo::functions::update_layout(&ctx, &item.layout);
                            ctx.move_to(base_x, base_y);
                            color(&ctx, palette.text_primary, 1.0);
                            pangocairo::functions::show_layout(&ctx, &item.layout);
                        }
                        *item.cached_surface.borrow_mut() = Some(CachedPlainSurface {
                            fg: fg_bits,
                            sx_bits,
                            sy_bits,
                            sub_x_bits: 0,
                            sub_y_bits: 0,
                            surface: surf.clone(),
                            draw_x: base_x,
                            draw_y: base_y,
                        });
                        Some((surf, base_x, base_y))
                    } else {
                        None
                    }
                };
                if let Some((surf, draw_x, draw_y)) = rendered {
                    cr.set_source_surface(&surf, snap_px - draw_x, snap_py - draw_y)?;
                    cr.source().set_filter(cairo::Filter::Nearest);
                    if alpha >= 0.996 {
                        cr.paint()?;
                    } else {
                        cr.paint_with_alpha(alpha)?;
                    }
                }
            } else {
                cr.move_to(px_raw, py_raw);
                color(cr, palette.text_primary, alpha);
                pangocairo::functions::show_layout(cr, &item.layout);
            }

            if max_offset > 0.0 {
                let thumb_height = (reel.h * reel.h / item.height).max(8.0).min(reel.h);
                let thumb_y = reel.y + (reel.h - thumb_height) * offset / max_offset;
                cr.rectangle(reel.x + reel.w - 2.0, thumb_y, 2.0, thumb_height);
                color(cr, palette.text_primary, alpha * 0.45);
                cr.fill()?;
            }
            cr.restore()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_lyrics_wrap_and_scroll_to_both_ends() {
        let lyrics = PlainLyrics::new(
            "A long verse that wraps across multiple rows.\n\n"
                .repeat(4)
                .into(),
        );
        let reel = Rect {
            x: 0.0,
            y: 0.0,
            w: 105.0,
            h: 74.0,
        };

        assert!(!lyrics.scroll("Sans", reel, -1.0));
        assert!(lyrics.scroll("Sans", reel, 0.5));
        assert_eq!(lyrics.offset.get(), SCROLL_STEP / 2.0);
        assert!(lyrics.scroll("Sans", reel, 100.0));
        assert!(!lyrics.scroll("Sans", reel, 1.0));
        assert!(lyrics.scroll("Sans", reel, -100.0));
        assert_eq!(lyrics.offset.get(), 0.0);

        let short = PlainLyrics::new("One line".into());
        assert!(!short.scroll("Sans", reel, 1.0));
    }
}
