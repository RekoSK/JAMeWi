//! Breathing lyrics for the pill and the open player. Letters rise as they are sung, held
//! syllables swell and glow, and lines that are not sung rest out of focus.
//!
//! This runs on every display frame, so nothing is drawn twice. Each line is split into letters
//! once and kept as coverage masks on the pixel grid of the screen. A frame adds up the masks,
//! draws the few letters that swell as outlines, and colours the result by where the voice is.
//! While only the sung line moves, only its band is painted again. Lines are prepared before they
//! are needed, one at a time in frames with little else to do. Every frame follows from the
//! playback position alone, so a seek needs no catching up.
use std::cell::{OnceCell, RefCell};
use std::rc::{Rc, Weak};

use gtk::cairo::{self, Context, Format, ImageSurface, Path};
use gtk::pango::{Direction, GlyphString, Weight, SCALE};

use super::{
    color, lerp, lerp_rgb, make_layout, paint_surface, raster_device_scale, rounded_rect,
    smoothstep, with_measure_context, Palette, Rect, Rgb, PRESSED,
};
use crate::captions::{Cue, Row, Timeline, LINE_LEAD_US};
use crate::motion::press_scale;

pub(super) const REEL_HEIGHT: f64 = 100.0;
pub(super) const REEL_ROW_PITCH: f64 = 33.0;
pub(super) const REEL_ROW_HIT_H: f64 = 28.0;
pub(super) const REEL_PAD_X: f64 = 10.0;
pub(super) const COMPACT_SIZE: f64 = 14.5;
/// A line in the open player shrinks to this size before it widens the player or pans.
pub(super) const REEL_MIN_SIZE: f64 = 15.0;
const REEL_SIZE: f64 = 21.0;

/// Text size the outlines are shaped at.
const EM: f64 = 128.0;
/// Height around which letters scale, in text sizes over the baseline.
const WAIST: f64 = 0.32;
/// Seconds a letter takes to rise and stop moving.
const RISE: f64 = 0.65;
/// Seconds a held syllable takes to let go once it ends.
const RELEASE: f64 = 0.55;
/// Swell of a held syllable at its largest.
const SWELL: f64 = 0.16;
const LINE_CACHE: usize = 32;
/// Cairo cannot create wider images.
const MAX_MASK: f64 = 32_000.0;

/// Playback and scroll state a frame of lyrics follows from.
pub(super) struct View<'a> {
    pub timeline: &'a Rc<Timeline>,
    pub font: &'a str,
    pub pos_us: u64,
    /// Row that is sung now.
    pub playing: usize,
    /// Row in the middle, and the same a moment later for the rows below it.
    pub scroll: f64,
    pub trail: f64,
    /// 1 while the reader scrolls through the lyrics.
    pub browse: f64,
    pub palette: &'a Palette,
    pub animate: bool,
    pub high_contrast: bool,
}

/// Hover and press of the rows around the middle one: above, middle, below.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct ReelTouch {
    pub hover: [f64; 3],
    pub press: [f64; 3],
}

/// Alpha mask in device pixels, placed relative to the start of a line on its baseline.
struct Mask {
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl Mask {
    fn empty() -> Self {
        Self { x: 0, y: 0, w: 0, h: 0, data: Vec::new() }
    }

    /// Rasterize the path `trace` leaves in the context.
    fn trace(trace: impl Fn(&Context)) -> Self {
        thread_local! {
            static SHEET: Option<Context> =
                ImageSurface::create(Format::A8, 1, 1).ok().and_then(|s| Context::new(&s).ok());
        }
        let bounds = SHEET.with(|cr| {
            let cr = cr.as_ref()?;
            cr.new_path();
            trace(cr);
            cr.path_extents().ok()
        });
        let Some((x0, y0, x1, y1)) = bounds.filter(|b| b.2 > b.0 && b.3 > b.1) else {
            return Self::empty();
        };
        let (x, y) = (x0.floor() - 1.0, y0.floor() - 1.0);
        let w = (x1.ceil() + 1.0 - x).min(MAX_MASK) as i32;
        let h = (y1.ceil() + 1.0 - y).min(MAX_MASK) as i32;
        let Ok(mut surface) = ImageSurface::create(Format::A8, w, h) else {
            return Self::empty();
        };
        if let Ok(cr) = Context::new(&surface) {
            cr.translate(-x, -y);
            trace(&cr);
            let _ = cr.fill();
        }
        let stride = surface.stride() as usize;
        let (w, h) = (w as usize, h as usize);
        let Ok(data) = surface.data() else {
            return Self::empty();
        };
        let rows = data.chunks(stride).take(h).flat_map(|row| &row[..w]).copied().collect();
        Self { x: x as i32, y: y as i32, w, h, data: rows }
    }

    /// The mask through a Gaussian of `sigma` pixels.
    fn soften(&self, sigma: f64) -> Self {
        if self.data.is_empty() || sigma <= 0.05 {
            return Self { data: self.data.clone(), ..*self };
        }
        let reach = (sigma * 3.0).ceil() as usize;
        let mut kernel: Vec<f32> = (0..=2 * reach)
            .map(|i| (-((i as f64 - reach as f64) / sigma).powi(2) * 0.5).exp() as f32)
            .collect();
        let sum: f32 = kernel.iter().sum();
        kernel.iter_mut().for_each(|k| *k /= sum);

        let (w, h) = (self.w + 2 * reach, self.h + 2 * reach);
        let mut across = vec![0f32; w * self.h];
        for (from, to) in self.data.chunks_exact(self.w).zip(across.chunks_exact_mut(w)) {
            for (i, &k) in kernel.iter().enumerate() {
                for (to, &from) in to[i..i + self.w].iter_mut().zip(from) {
                    *to += k * f32::from(from);
                }
            }
        }
        let mut both = vec![0f32; w * h];
        for (y, from) in across.chunks_exact(w).enumerate() {
            for (i, &k) in kernel.iter().enumerate() {
                for (to, &from) in both[(y + i) * w..][..w].iter_mut().zip(from) {
                    *to += k * from;
                }
            }
        }
        Self {
            x: self.x - reach as i32,
            y: self.y - reach as i32,
            w,
            h,
            data: both.iter().map(|&v| (v + 0.5) as u8).collect(),
        }
    }
}

/// A colour glyph, such as an emoji, which has no outline to tint.
struct Picture {
    surface: ImageSurface,
    x: f64,
    y: f64,
}

/// The smallest piece of text that moves by itself. Its positions are for a line at rest, in
/// device pixels.
struct Letter {
    x: f64,
    w: f64,
    outline: Option<Path>,
    ink: Mask,
    /// Light around the letter while it is held.
    glow: OnceCell<Mask>,
    picture: Option<Picture>,
    /// How long its syllable is held: 0 for a passing one, 1 for a long one.
    hold: f64,
    rise_at: f64,
    swell_at: f64,
    release_at: f64,
    /// Distance along the line in reading order.
    read: f64,
    rtl: bool,
}

impl Letter {
    /// Leave the outline in `cr`, scaled by `scale` around the waist of the letter.
    fn trace(&self, cr: &Context, px: f64, x: f64, y: f64, scale: f64) {
        let Some(outline) = &self.outline else { return };
        let matrix = cr.matrix();
        let waist = -WAIST * EM;
        let half = self.w * 0.5 * EM / px;
        cr.translate(x, y);
        cr.scale(px / EM, px / EM);
        cr.translate(half, waist);
        cr.scale(scale, scale);
        cr.translate(-half, -waist);
        cr.append_path(outline);
        cr.set_matrix(matrix);
    }

    /// A wide halo at 95% with a tight one at 55% in it.
    fn glow(&self, px: f64) -> &Mask {
        self.glow.get_or_init(|| {
            let ink = Mask::trace(|cr| self.trace(cr, px, self.x, 0.0, 1.0 + SWELL * 0.6));
            let mut wide = ink.soften(0.40 * px);
            wide.data.iter_mut().for_each(|v| *v = part(u16::from(*v), 242) as u8);
            let clip = Clip { w: wide.w, stride: wide.w, y0: 0, y1: wide.h };
            let (x, y) = (-wide.x, -wide.y);
            add(&mut wide.data, clip, &ink.soften(0.13 * px), x, y, 140);
            wide
        })
    }
}

struct Syllable {
    from: f64,
    to: f64,
    r0: f64,
    r1: f64,
}

/// What a cached line was made from.
#[derive(Clone, PartialEq)]
struct Setting {
    font: String,
    scale: u64,
    largest: u64,
    smallest: u64,
    width: u64,
    rest: u64,
}

impl Setting {
    fn new(style: &Style, font: &str, scale: f64, fit: f64) -> Self {
        Self {
            font: font.to_owned(),
            scale: scale.to_bits(),
            largest: style.size.to_bits(),
            smallest: style.min_size.to_bits(),
            width: fit.to_bits(),
            rest: style.rest.to_bits(),
        }
    }
}

struct Line {
    cue: Cue,
    setting: Setting,
    /// Text size in device pixels.
    px: f64,
    width: f64,
    rtl: bool,
    letters: Vec<Letter>,
    syllables: Vec<Syllable>,
    /// The first letter moves, and the last one is done.
    from: f64,
    until: f64,
    /// Device pixels a sung letter stands above the baseline.
    lift: i32,
    /// The whole line at full size, and at its resting size sharp and out of focus.
    whole: OnceCell<Mask>,
    rest: OnceCell<Mask>,
    haze: OnceCell<Mask>,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Ahead,
    Sung,
    Singing,
}

fn seconds(us: u64) -> f64 {
    us as f64 / 1e6
}

/// When a line begins to light up. One without word timing is lit as a whole by the time it
/// takes the middle, so it arrives that way.
fn lit_from(cue: &Cue) -> u64 {
    if cue.spans.is_empty() { cue.start_us.saturating_sub(LINE_LEAD_US) } else { cue.start_us }
}

/// Unit step response of the spring that lifts a letter.
fn rise(t: f64) -> f64 {
    const OMEGA: f64 = 13.0;
    const ZETA: f64 = 0.62;
    if t <= 0.0 {
        return 0.0;
    }
    if t >= RISE {
        return 1.0;
    }
    let wd = OMEGA * (1.0 - ZETA * ZETA).sqrt();
    let (sin, cos) = (wd * t).sin_cos();
    1.0 - (-ZETA * OMEGA * t).exp() * (cos + ZETA * OMEGA / wd * sin)
}

impl Line {
    fn shape(cue: &Cue, setting: Setting) -> Self {
        let scale = f64::from_bits(setting.scale);
        let (largest, smallest) = (f64::from_bits(setting.largest), f64::from_bits(setting.smallest));
        with_measure_context(|cr| {
            let layout = make_layout(cr, &setting.font, EM, Weight::Semibold, &cue.text);
            layout.set_single_paragraph_mode(true);
            let unit = f64::from(SCALE);
            let natural = f64::from(layout.size().0) / unit / EM;
            let size = (f64::from_bits(setting.width) / natural.max(1e-6)).clamp(smallest, largest);
            let px = size * scale;
            let per = px / EM;

            // Clusters, from left to right.
            struct Cluster {
                byte: usize,
                x: f64,
                w: f64,
                rtl: bool,
                outline: Option<Path>,
                picture: Option<Picture>,
            }
            let mut clusters = Vec::new();
            let mut pen = 0.0;
            let line = layout.line_readonly(0);
            for run in line.iter().flat_map(|line| line.runs()) {
                let font = run.item().analysis().font();
                let rtl = run.item().analysis().level() % 2 == 1;
                let glyphs = run.glyph_string();
                let infos = glyphs.glyph_info();
                let mut edges = Vec::with_capacity(infos.len() + 1);
                edges.push(pen);
                for info in infos {
                    pen += f64::from(info.geometry().width()) / unit;
                    edges.push(pen);
                }
                // Glyphs of one cluster are neighbours that share the byte they start at.
                let starts = glyphs.log_clusters();
                let mut first = 0;
                while first < infos.len() {
                    let same = starts[first..].iter().take_while(|&&s| s == starts[first]).count();
                    let last = (first + same.max(1)).min(infos.len());
                    let byte = (run.item().offset() + starts[first]).max(0) as usize;
                    let mut part = GlyphString::new();
                    part.set_size((last - first) as i32);
                    part.glyph_info_mut().copy_from_slice(&infos[first..last]);
                    cr.new_path();
                    cr.move_to(0.0, 0.0);
                    pangocairo::functions::glyph_string_path(cr, &font, &mut part);
                    let drawn = cr.path_extents().is_ok_and(|(x0, _, x1, _)| x1 > x0);
                    let outline = drawn.then(|| cr.copy_path().ok()).flatten();
                    cr.new_path();
                    let blank = cue.text.get(byte..).is_none_or(|t| t.starts_with(char::is_whitespace));
                    let picture =
                        (!drawn && !blank).then(|| picture(&font, &mut part, per)).flatten();
                    clusters.push(Cluster {
                        byte,
                        x: edges[first] * per,
                        w: (edges[last] - edges[first]) * per,
                        rtl,
                        outline,
                        picture,
                    });
                    first = last;
                }
            }

            // Reading order decides when a letter is sung.
            let mut order: Vec<usize> = (0..clusters.len()).collect();
            order.sort_by_key(|&i| clusters[i].byte);
            let mut read = vec![0.0; clusters.len()];
            let mut distance = 0.0;
            for &i in &order {
                read[i] = distance;
                distance += clusters[i].w;
            }
            let of_span = |byte: usize| cue.spans.partition_point(|s| s.bytes.start <= byte).saturating_sub(1);
            let covered = |i: usize| cue.spans[of_span(clusters[i].byte)].bytes.contains(&clusters[i].byte);
            let syllables: Vec<Syllable> = if cue.spans.is_empty() {
                let at = seconds(lit_from(cue));
                vec![Syllable { from: at, to: at, r0: 0.0, r1: distance }]
            } else {
                let mut ranges = vec![(f64::MAX, 0.0f64); cue.spans.len()];
                for &i in order.iter().filter(|&&i| covered(i)) {
                    let range = &mut ranges[of_span(clusters[i].byte)];
                    *range = (range.0.min(read[i]), range.1.max(read[i] + clusters[i].w));
                }
                let mut last = 0.0;
                cue.spans
                    .iter()
                    .zip(ranges)
                    .map(|(s, (r0, r1))| {
                        // A span inside a ligature has no letter of its own.
                        let (r0, r1) = if r0 <= r1 { (r0, r1) } else { (last, last) };
                        last = r1;
                        Syllable { from: seconds(s.start_us), to: seconds(s.end_us), r0, r1 }
                    })
                    .collect()
            };
            let mut place = vec![(0usize, 0usize); clusters.len()];
            let mut counts = vec![0usize; syllables.len()];
            for &i in &order {
                if clusters[i].outline.is_some() || clusters[i].picture.is_some() {
                    let syllable = if cue.spans.is_empty() { 0 } else { of_span(clusters[i].byte) };
                    place[i] = (syllable, counts[syllable]);
                    counts[syllable] += 1;
                }
            }

            let mut until = f64::MIN;
            let mut from = syllables.first().map_or(0.0, |s| s.from);
            let letters: Vec<Letter> = clusters
                .into_iter()
                .enumerate()
                .map(|(i, c)| {
                    let (syllable, nth) = place[i];
                    let s = &syllables[syllable];
                    let length = s.to - s.from;
                    let hold = if cue.spans.is_empty() { 0.0 } else { smoothstep(0.5, 1.4, length) };
                    let along = ((read[i] - s.r0) / (s.r1 - s.r0).max(1e-6)).clamp(0.0, 1.0);
                    // Letters of a held syllable follow each other well before it is over.
                    let late = nth as f64 / counts[syllable].max(1) as f64 * length * 0.38;
                    let mut letter = Letter {
                        x: c.x,
                        w: c.w,
                        outline: c.outline,
                        ink: Mask::empty(),
                        glow: OnceCell::new(),
                        picture: c.picture,
                        hold,
                        rise_at: s.from + (along * length).min(late) - 0.04,
                        swell_at: s.from + late,
                        release_at: s.to - 0.10,
                        read: read[i],
                        rtl: c.rtl,
                    };
                    if letter.outline.is_some() {
                        letter.ink = Mask::trace(|cr| letter.trace(cr, px, letter.x, 0.0, 1.0));
                    }
                    from = from.min(letter.rise_at);
                    until = until.max(letter.rise_at + RISE);
                    if hold > 0.0 {
                        until = until.max(letter.release_at + RELEASE);
                    }
                    letter
                })
                .collect();
            if let Some(last) = syllables.last() {
                until = until.max(last.to);
            }
            if cue.spans.is_empty() {
                // Without word timing the whole line is sung at once, and no letter moves.
                from = seconds(lit_from(cue));
                until = from;
            }
            Self {
                cue: cue.clone(),
                setting,
                px,
                width: distance,
                rtl: gtk::pango::find_base_dir(&cue.text) == Direction::Rtl,
                letters,
                syllables,
                from,
                until,
                lift: (0.062 * px).round().max(1.0) as i32,
                whole: OnceCell::new(),
                rest: OnceCell::new(),
                haze: OnceCell::new(),
            }
        })
    }

    /// The whole line as one mask, at a fraction of its size.
    fn mask(&self, k: f64) -> Mask {
        Mask::trace(|cr| {
            for letter in &self.letters {
                letter.trace(cr, self.px * k, letter.x * k, 0.0, 1.0);
            }
        })
    }

    fn whole(&self) -> &Mask {
        self.whole.get_or_init(|| {
            let inked = || self.letters.iter().map(|l| &l.ink).filter(|m| !m.data.is_empty());
            let left = inked().map(|m| m.x).min().unwrap_or(0);
            let top = inked().map(|m| m.y).min().unwrap_or(0);
            let w = inked().map(|m| m.x + m.w as i32).max().map_or(0, |right| (right - left) as usize);
            let h = inked().map(|m| m.y + m.h as i32).max().map_or(0, |bottom| (bottom - top) as usize);
            let mut whole = Mask { x: left, y: top, w, h, data: vec![0; w * h] };
            let clip = Clip { w, stride: w, y0: 0, y1: h };
            inked().for_each(|m| add(&mut whole.data, clip, m, -left, -top, 255));
            whole
        })
    }

    fn rest(&self) -> &Mask {
        self.rest.get_or_init(|| self.mask(f64::from_bits(self.setting.rest)))
    }

    fn haze(&self) -> &Mask {
        self.haze.get_or_init(|| self.rest().soften(0.77 * f64::from_bits(self.setting.scale)))
    }

    fn phase(&self, pos: f64) -> Phase {
        if pos >= self.until {
            Phase::Sung
        } else if pos <= self.from {
            Phase::Ahead
        } else {
            Phase::Singing
        }
    }

    /// How far the voice is, in reading order.
    fn front(&self, pos: f64) -> f64 {
        let next = self.syllables.partition_point(|s| s.from <= pos);
        let Some(s) = next.checked_sub(1).map(|i| &self.syllables[i]) else {
            return 0.0;
        };
        if pos < s.to {
            return lerp(s.r0, s.r1, (pos - s.from) / (s.to - s.from));
        }
        match self.syllables.get(next) {
            Some(n) => lerp(s.r1, n.r0, (pos - s.to) / (n.from - s.to).max(1e-6)),
            None => self.width,
        }
    }

    /// The same with whole syllables, for reduced motion.
    fn stepped_front(&self, pos: f64) -> f64 {
        match self.syllables.partition_point(|s| s.from <= pos) {
            0 => 0.0,
            n if n == self.syllables.len() => self.width,
            n => self.syllables[n - 1].r1,
        }
    }

    /// Physical place of a point given in reading order.
    fn place(&self, read: f64) -> f64 {
        let inside = |l: &&Letter| read >= l.read && read < l.read + l.w;
        match self.letters.iter().find(inside) {
            Some(l) if l.rtl => l.x + l.w - (read - l.read),
            Some(l) => l.x + (read - l.read),
            None if (read > 0.0) == self.rtl => 0.0,
            None => self.width,
        }
    }
}

fn picture(font: &gtk::pango::Font, glyphs: &mut GlyphString, per: f64) -> Option<Picture> {
    let (ink, _) = glyphs.extents(font);
    let unit = per / f64::from(SCALE);
    let (x, y) = ((f64::from(ink.x()) * unit).floor(), (f64::from(ink.y()) * unit).floor());
    let (w, h) = (f64::from(ink.width()) * unit + 3.0, f64::from(ink.height()) * unit + 3.0);
    if w <= 3.0 || h <= 3.0 || w > 2048.0 || h > 2048.0 {
        return None;
    }
    let surface = ImageSurface::create(Format::ARgb32, w.ceil() as i32, h.ceil() as i32).ok()?;
    let cr = Context::new(&surface).ok()?;
    cr.translate(-x, -y);
    cr.scale(per, per);
    cr.set_source_rgb(1.0, 1.0, 1.0);
    cr.move_to(0.0, 0.0);
    pangocairo::functions::show_glyph_string(&cr, font, glyphs);
    drop(cr);
    Some(Picture { surface, x, y })
}

thread_local! {
    static LINES: RefCell<Vec<Rc<Line>>> = const { RefCell::new(Vec::new()) };
    static PAINTERS: RefCell<[Painter; 2]> = RefCell::default();
}

pub(super) fn clear_cache() {
    LINES.with(|c| c.borrow_mut().clear());
    PAINTERS.with(|p| *p.borrow_mut() = Default::default());
}

fn line(cue: &Cue, setting: &Setting) -> Rc<Line> {
    LINES.with(|cache| {
        let mut cache = cache.borrow_mut();
        // The lines on screen are at the end.
        if let Some(i) = cache.iter().rposition(|l| l.setting == *setting && l.cue == *cue) {
            if i + 8 < cache.len() {
                let hit = cache.remove(i);
                cache.push(hit);
                return cache[cache.len() - 1].clone();
            }
            return cache[i].clone();
        }
        let shaped = Rc::new(Line::shape(cue, setting.clone()));
        if cache.len() >= LINE_CACHE {
            cache.remove(0);
        }
        cache.push(shaped.clone());
        shaped
    })
}

/// Prepare one line that will be needed soon, in the pill or in the open player, unless all of
/// them are ready. Shaping a line takes longer than painting several frames.
pub(super) fn prepare_next(timeline: &Rc<Timeline>, playing: usize, font: &str, scale: f64, reel_text_w: f64) {
    /// Lyrics, row, scale and width for which everything is ready.
    type Ready = (Weak<Timeline>, usize, u64, u64);
    thread_local! {
        static READY: RefCell<Option<Ready>> = const { RefCell::new(None) };
    }
    let now = (Rc::downgrade(timeline), playing, scale.to_bits(), reel_text_w.to_bits());
    let ready = READY.with(|ready| {
        ready.borrow().as_ref().is_some_and(|r| {
            r.0.ptr_eq(&now.0) && (r.1, r.2, r.3) == (now.1, now.2, now.3)
        })
    });
    if ready {
        return;
    }
    for (style, fit) in [(&REEL, reel_text_w), (&COMPACT, 0.0)] {
        let setting = Setting::new(style, font, scale, fit);
        for row in timeline.rows().iter().skip(playing.saturating_sub(2)).take(6) {
            let Row::Cue(cue) = row else { continue };
            let Some(cue) = timeline.get(*cue) else { continue };
            let known = LINES.with(|lines| lines.borrow().iter().any(|l| l.setting == setting && l.cue == *cue));
            let line = line(cue, &setting);
            let mut held = line.letters.iter().filter(|l| l.hold > 0.0 && l.outline.is_some());
            if !known || line.haze.get().is_none() {
                line.whole();
                line.haze();
                return;
            }
            if let Some(dark) = held.find(|l| l.glow.get().is_none()) {
                dark.glow(line.px);
                return;
            }
        }
    }
    READY.with(|ready| *ready.borrow_mut() = Some(now));
}

/// Where rows stand and how they rest away from the middle.
#[derive(Clone, Copy)]
struct Style {
    /// Index of its painter, so that the pill and the player keep a picture each.
    painter: usize,
    size: f64,
    min_size: f64,
    /// Size of a resting row against the one in the middle.
    rest: f64,
    baseline: f64,
    pitch: f64,
    pad: f64,
    centered: bool,
    side_alpha: f64,
    /// Rows above and below the middle between which one fades, before it meets the edge.
    above: (f64, f64),
    below: (f64, f64),
}

const COMPACT: Style = Style {
    painter: 0,
    size: COMPACT_SIZE,
    min_size: COMPACT_SIZE,
    rest: 0.96,
    baseline: 21.0,
    pitch: 15.0,
    pad: 8.0,
    centered: false,
    side_alpha: 0.0,
    above: (0.5, 1.0),
    below: (0.5, 1.0),
};

const REEL: Style = Style {
    painter: 1,
    size: REEL_SIZE,
    min_size: REEL_MIN_SIZE,
    rest: 0.66,
    baseline: REEL_HEIGHT * 0.5 + 7.5,
    pitch: REEL_ROW_PITCH,
    pad: REEL_PAD_X,
    centered: true,
    side_alpha: 0.62,
    above: (1.1, 1.5),
    below: (1.0, 1.2),
};

/// Everything but the playback position. An equal look needs only the sung line painted.
#[derive(Clone, PartialEq)]
struct Look {
    timeline: *const Timeline,
    font: String,
    palette: Palette,
    playing: usize,
    /// Whether that row has begun, which a seek can change between two still frames.
    begun: bool,
    size: (usize, usize),
    numbers: [u64; 5],
    touch: ReelTouch,
    flags: (bool, bool),
}

/// How a letter differs from its place at rest, in device pixels.
#[derive(Clone, Copy)]
struct Pose {
    shift: f64,
    rise: f64,
    scale: f64,
    glow: f64,
}

impl Pose {
    const REST: Self = Self { shift: 0.0, rise: 0.0, scale: 1.0, glow: 0.0 };

    /// Whether it needs its outline because its masks have another size.
    fn swells(&self) -> bool {
        self.scale > 1.0005
    }
}

/// A row as it stands in one frame, in device pixels.
struct Stand {
    row: usize,
    y: f64,
    k: f64,
    focus: f64,
    haze: f64,
    alpha: f64,
}

#[derive(Default)]
struct Painter {
    look: Option<Look>,
    /// Keeps the address in `look` from being used again.
    held: Option<Weak<Timeline>>,
    /// Whether the last frame caught a letter on its way.
    lively: bool,
    frame: Option<ImageSurface>,
    ink: Option<ImageSurface>,
    glow: Vec<u8>,
    /// Premultiplied colour of every column.
    tint: Vec<Tint>,
    /// Every letter of the line that is painted, if they stand apart from each other.
    poses: Vec<Pose>,
}

/// A premultiplied pixel with 16 bits for each channel, blue lowest and alpha highest. All four
/// are multiplied at once that way.
type Tint = u64;

const CHANNELS: Tint = 0x00FF_00FF_00FF_00FF;

/// `tint * share / 255` in every channel, rounded.
#[inline]
fn dim(tint: Tint, share: u64) -> Tint {
    let t = tint * share + 0x0080_0080_0080_0080;
    ((t + ((t >> 8) & CHANNELS)) >> 8) & CHANNELS
}

#[inline]
fn part(a: u16, b: u16) -> u16 {
    let t = a * b + 128;
    (t + (t >> 8)) >> 8
}

/// Rows and columns a frame may touch.
#[derive(Clone, Copy)]
struct Clip {
    w: usize,
    stride: usize,
    y0: usize,
    y1: usize,
}

/// Add a mask at whole pixels.
fn add(ink: &mut [u8], clip: Clip, mask: &Mask, x: i32, y: i32, weight: u16) {
    if mask.data.is_empty() || weight == 0 {
        return;
    }
    let (left, top) = (x + mask.x, y + mask.y);
    let (x0, x1) = (left.max(0), (left + mask.w as i32).min(clip.w as i32));
    let (y0, y1) = (top.max(clip.y0 as i32), (top + mask.h as i32).min(clip.y1 as i32));
    if x0 >= x1 {
        return;
    }
    for y in y0..y1 {
        let from = &mask.data[(y - top) as usize * mask.w + (x0 - left) as usize..][..(x1 - x0) as usize];
        let to = &mut ink[y as usize * clip.stride + x0 as usize..][..(x1 - x0) as usize];
        if weight >= 255 {
            to.iter_mut().zip(from).for_each(|(to, &from)| *to = to.saturating_add(from));
        } else {
            to.iter_mut()
                .zip(from)
                .for_each(|(to, &from)| *to = to.saturating_add(part(u16::from(from), weight) as u8));
        }
    }
}

/// Add a mask between pixels and at its own size. Four neighbours each way keep it sharp, so a
/// letter does not go soft while it moves.
fn add_between(ink: &mut [u8], clip: Clip, mask: &Mask, x: f64, y: f64) {
    let (across, down) = (x - x.floor(), y - y.floor());
    let (x, y) = (x.floor() as i32, y.floor() as i32);
    if mask.data.is_empty() {
        return;
    }
    if across < 0.004 && down < 0.004 {
        return add(ink, clip, mask, x, y, 255);
    }
    // Catmull-Rom weights of the pixels at -1, 0, 1 and 2 before a point `t` past 0.
    let weights = |t: f64| {
        let t = 1.0 - t;
        [
            ((-0.5 * t + 1.0) * t - 0.5) * t,
            (1.5 * t - 2.5) * t * t + 1.0,
            ((-1.5 * t + 2.0) * t + 0.5) * t,
            (0.5 * t - 0.5) * t * t,
        ]
        .map(|w| w as f32)
    };
    let (a, b) = (weights(across), weights(down));
    let (w, h) = (mask.w + 3, mask.h + 3);
    thread_local! {
        static SPARE: RefCell<(Vec<f32>, Vec<f32>)> = const { RefCell::new((Vec::new(), Vec::new())) };
    }
    SPARE.with(|spare| {
        let (wide, moved) = &mut *spare.borrow_mut();
        // The mask with an empty margin, moved across.
        moved.clear();
        moved.resize(w * mask.h, 0.0);
        for (from, to) in mask.data.chunks_exact(mask.w).zip(moved.chunks_exact_mut(w)) {
            wide.clear();
            wide.resize(mask.w + 6, 0.0);
            wide[3..3 + mask.w].iter_mut().zip(from).for_each(|(to, &from)| *to = f32::from(from));
            for (to, near) in to.iter_mut().zip(wide.windows(4)) {
                *to = near[0] * a[0] + near[1] * a[1] + near[2] * a[2] + near[3] * a[3];
            }
        }
        let (left, top) = (x + mask.x - 1, y + mask.y - 1);
        let (x0, x1) = (left.max(0), (left + w as i32).min(clip.w as i32));
        if x0 >= x1 {
            return;
        }
        let (skip, n) = ((x0 - left) as usize, (x1 - x0) as usize);
        wide.clear();
        wide.resize(n, 0.0);
        for row in 0..h {
            let to_y = top + row as i32;
            if to_y < clip.y0 as i32 || to_y >= clip.y1 as i32 {
                continue;
            }
            wide.fill(0.0);
            for (i, &k) in b.iter().enumerate() {
                if let Some(from) = (row + i).checked_sub(3).filter(|&r| r < mask.h) {
                    let from = &moved[from * w + skip..][..n];
                    wide.iter_mut().zip(from).for_each(|(to, &from)| *to += k * from);
                }
            }
            let to = &mut ink[to_y as usize * clip.stride + x0 as usize..][..n];
            to.iter_mut().zip(&*wide).for_each(|(to, &v)| *to = to.saturating_add((v + 0.5) as u8));
        }
    });
}

/// Add a mask between pixels or at another size.
fn add_scaled(ink: &mut [u8], clip: Clip, mask: &Mask, x: f64, y: f64, k: f64, weight: f64) {
    if mask.data.is_empty() || weight <= 0.004 {
        return;
    }
    let near = |v: f64| (v - v.round()).abs() < 0.02;
    if (k - 1.0).abs() < 5e-4 && near(x) && near(y) {
        let weight = (weight * 255.0).round() as u16;
        return add(ink, clip, mask, x.round() as i32, y.round() as i32, weight);
    }
    let (left, top) = (x + f64::from(mask.x) * k, y + f64::from(mask.y) * k);
    let x0 = (left - k * 0.5).floor().max(0.0) as usize;
    let x1 = (left + (mask.w as f64 + 0.5) * k).ceil().clamp(0.0, clip.w as f64) as usize;
    let y0 = (top - k * 0.5).floor().max(clip.y0 as f64) as usize;
    let y1 = (top + (mask.h as f64 + 0.5) * k).ceil().clamp(0.0, clip.y1 as f64) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    // Two rows are mixed once, then read at every column. Both ends stay empty.
    let mut mixed = vec![0f32; mask.w + 2];
    let step = (1.0 / k) as f32;
    let start = ((x0 as f64 + 0.5 - left) / k + 0.5) as f32;
    let row = |i: isize| {
        (i >= 0 && (i as usize) < mask.h).then(|| &mask.data[i as usize * mask.w..][..mask.w])
    };
    for y in y0..y1 {
        let v = (y as f64 + 0.5 - top) / k - 0.5;
        let part = (v - v.floor()) as f32 * weight as f32;
        let rest = weight as f32 - part;
        let (a, b) = (row(v.floor() as isize), row(v.floor() as isize + 1));
        match (a, b) {
            (Some(a), Some(b)) => {
                for ((to, &a), &b) in mixed[1..].iter_mut().zip(a).zip(b) {
                    *to = f32::from(a) * rest + f32::from(b) * part;
                }
            }
            (Some(one), None) | (None, Some(one)) => {
                let share = if a.is_some() { rest } else { part };
                mixed[1..].iter_mut().zip(one).for_each(|(to, &one)| *to = f32::from(one) * share);
            }
            (None, None) => continue,
        }
        let to = &mut ink[y * clip.stride + x0..][..x1 - x0];
        for (i, to) in to.iter_mut().enumerate() {
            let u = start + step * i as f32;
            if u < 0.0 {
                continue;
            }
            let at = u as usize;
            let Some(&[a, b]) = mixed.get(at..at + 2).and_then(|p| <&[f32; 2]>::try_from(p).ok()) else {
                break;
            };
            let v = a + (b - a) * (u - at as f32);
            *to = to.saturating_add((v + 0.5) as u8);
        }
    }
}

impl Painter {
    /// Bring the picture up to date.
    #[allow(clippy::too_many_arguments)]
    fn update(&mut self, view: &View, style: &Style, fit: f64, scale: f64, w: usize, h: usize, touch: ReelTouch) {
        let look = Look {
            timeline: Rc::as_ptr(view.timeline),
            font: view.font.to_owned(),
            palette: *view.palette,
            playing: view.playing,
            begun: match view.timeline.rows().get(view.playing) {
                Some(Row::Cue(cue)) => view.timeline.get(*cue).is_some_and(|c| view.pos_us >= lit_from(c)),
                _ => true,
            },
            size: (w, h),
            numbers: [scale, fit, view.scroll, view.trail, view.browse].map(f64::to_bits),
            touch,
            flags: (view.animate, view.high_contrast),
        };
        let pos = seconds(view.pos_us);
        let lively = busy(view.timeline, view.pos_us, view.playing) && view.animate;
        let same = self.look.as_ref() == Some(&look) && self.frame.is_some();
        if same && !lively && !self.lively && view.animate {
            return;
        }
        self.lively = lively;
        // A picture someone still holds on to cannot be painted over.
        let fits = |s: &mut Option<ImageSurface>| {
            s.as_mut().is_some_and(|s| {
                s.width() as usize >= w && s.height() as usize >= h && s.data().is_ok()
            })
        };
        let kept = fits(&mut self.frame) && fits(&mut self.ink);
        if !kept {
            // Room to spare, so that a growing player does not need a new one every frame.
            let (w, h) = ((w + 96).next_multiple_of(64) as i32, h.next_multiple_of(32) as i32);
            self.frame = ImageSurface::create(Format::ARgb32, w, h).ok();
            self.ink = ImageSurface::create(Format::A8, w, h).ok();
        }
        // A reader may have the sung line anywhere.
        let (y0, y1) = if same && kept && view.browse == 0.0 {
            band(style, scale, h)
        } else {
            (0, h)
        };
        self.look = Some(look);
        self.held = Some(Rc::downgrade(view.timeline));
        self.paint(view, style, fit, scale, pos, (w, h), (y0, y1), touch);
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        view: &View,
        style: &Style,
        fit: f64,
        scale: f64,
        pos: f64,
        (w, h): (usize, usize),
        (y0, y1): (usize, usize),
        touch: ReelTouch,
    ) {
        let (Some(mut frame), Some(mut ink)) = (self.frame.take(), self.ink.take()) else {
            return;
        };
        let stride = frame.stride() as usize;
        if let Ok(mut data) = frame.data() {
            data[y0 * stride..y1 * stride].fill(0);
        }
        let setting = Setting::new(style, view.font, scale, fit);
        let rows = view.timeline.rows();
        let middle = view.scroll.round().max(0.0) as usize;
        for row in middle.saturating_sub(3)..(middle + 4).min(rows.len()) {
            let stand = stand(view, style, scale, row, middle, touch);
            if stand.alpha <= 0.004 {
                continue;
            }
            match rows[row] {
                Row::Cue(cue) => {
                    let Some(cue) = view.timeline.get(cue) else { continue };
                    let line = line(cue, &setting);
                    let rows = (y0, y1);
                    self.draw_line(&mut frame, &mut ink, view, style, scale, pos, (w, h), rows, stand, &line);
                }
                Row::Pause { from_us, to_us } => {
                    let span = (seconds(from_us), seconds(to_us));
                    let _ = draw_pause(&frame, view, style, scale, pos, w, (y0, y1), &stand, span);
                }
            }
        }
        self.frame = Some(frame);
        self.ink = Some(ink);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_line(
        &mut self,
        frame: &mut ImageSurface,
        ink: &mut ImageSurface,
        view: &View,
        style: &Style,
        scale: f64,
        pos: f64,
        (w, h): (usize, usize),
        (y0, y1): (usize, usize),
        stand: Stand,
        line: &Line,
    ) {
        let sung_now = stand.row == view.playing;
        let mut phase = line.phase(pos);
        if !view.animate && phase == Phase::Singing {
            phase = Phase::Ahead;
        }
        // The line before may still let go of its last letters.
        let singing = phase == Phase::Singing && stand.focus > 0.0;
        // Rows the line can reach, with its light once it sings.
        let (up, down) = if singing { (1.9, 1.2) } else { (1.5, 0.7) };
        let top = (stand.y - line.px * up).floor().max(y0 as f64) as usize;
        let bottom = ((stand.y + line.px * down).ceil().max(0.0) as usize).min(y1);
        if top >= bottom {
            return;
        }

        // Horizontal place. A line that does not fit follows the voice.
        let pad = style.pad * scale;
        let room = w as f64 - 2.0 * pad;
        let over = line.width * stand.k - room;
        let front = if view.animate { line.front(pos) } else { line.stepped_front(pos) };
        let x = if over > 1.0 {
            let begin = if line.rtl { over } else { 0.0 };
            let anchor = if line.rtl { 0.4 } else { 0.6 };
            let voice = line.place(front) * stand.k;
            let pan = (voice - room * anchor).clamp(0.0, over);
            // A reader starts at the beginning, and so does a line that does not tell where the
            // voice is.
            let follow = match () {
                () if line.cue.spans.is_empty() => 0.0,
                () if sung_now => stand.focus,
                () => stand.focus * (1.0 - view.browse),
            };
            (pad - lerp(begin, pan, follow)).round()
        } else if style.centered {
            let at = |k: f64| ((w as f64 - line.width * k) * 0.5).round();
            lerp(at(style.rest), at(1.0), (stand.k - style.rest) / (1.0 - style.rest))
        } else {
            pad.round()
        };

        // Letters that change size are drawn as outlines, and the others from their masks.
        let still = (stand.k - 1.0).abs() < 1e-3 && (stand.y - stand.y.round()).abs() < 0.02;
        self.poses.clear();
        let mut glowing = false;
        if singing {
            let mut room = 0.0;
            for l in &line.letters {
                let swell = if l.hold > 0.0 {
                    l.hold
                        * smoothstep(0.0, 0.5, pos - l.swell_at)
                        * (1.0 - smoothstep(0.0, RELEASE, pos - l.release_at))
                        * stand.focus
                } else {
                    0.0
                };
                let grown = 1.0 + SWELL * swell;
                // Swelling letters make their own room.
                let extra = if swell > 0.0 { l.w * (grown - 1.0) + 0.012 * line.px * swell } else { 0.0 };
                let up = rise(pos - l.rise_at) * f64::from(line.lift) + 0.03 * line.px * swell;
                self.poses.push(Pose {
                    shift: room + extra * 0.5,
                    rise: up * stand.focus,
                    scale: grown,
                    glow: swell,
                });
                room += extra;
                glowing |= swell > 0.004;
            }
            if line.rtl {
                self.poses.iter_mut().for_each(|p| p.shift -= room);
            }
            if !still || self.poses.iter().any(Pose::swells) {
                let Ok(cr) = Context::new(&*ink) else { return };
                cr.rectangle(0.0, top as f64, w as f64, (bottom - top) as f64);
                cr.clip();
                cr.set_operator(cairo::Operator::Source);
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                let _ = cr.paint();
                cr.set_operator(cairo::Operator::Over);
                cr.set_source_rgba(0.0, 0.0, 0.0, 1.0);
                cr.new_path();
                for (l, p) in line.letters.iter().zip(&self.poses) {
                    if !still || p.swells() {
                        let x = x + (l.x + p.shift) * stand.k;
                        l.trace(&cr, line.px * stand.k, x, stand.y - p.rise, p.scale);
                    }
                }
                let _ = cr.fill();
            } else {
                clear(ink, top, bottom);
            }
        } else {
            clear(ink, top, bottom);
        }

        let ink_stride = ink.stride() as usize;
        let Ok(mut ink_data) = ink.data() else { return };
        let clip = Clip { w, stride: ink_stride, y0: top, y1: bottom };
        if singing {
            if still {
                for (l, p) in line.letters.iter().zip(&self.poses) {
                    if !p.swells() {
                        add_between(&mut ink_data, clip, &l.ink, x + p.shift, stand.y.round() - p.rise);
                    }
                }
            } else if stand.haze > 0.004 {
                let sharp = ((1.0 - stand.haze) * 255.0) as u16;
                for row in ink_data[top * ink_stride..bottom * ink_stride].chunks_exact_mut(ink_stride) {
                    row[..w].iter_mut().for_each(|v| *v = part(u16::from(*v), sharp) as u8);
                }
                let k = stand.k / style.rest;
                add_scaled(&mut ink_data, clip, line.haze(), x, stand.y, k, stand.haze);
            }
        } else {
            let y = stand.y - if phase == Phase::Sung && view.animate { f64::from(line.lift) * stand.focus } else { 0.0 };
            let sharp = 1.0 - stand.haze;
            // The masks of the two sizes meet halfway through a change of rows.
            let full = smoothstep(0.0, 1.0, stand.focus);
            add_scaled(&mut ink_data, clip, line.haze(), x, y, stand.k / style.rest, stand.haze);
            add_scaled(&mut ink_data, clip, line.whole(), x, y, stand.k, sharp * full);
            add_scaled(&mut ink_data, clip, line.rest(), x, y, stand.k / style.rest, sharp * (1.0 - full));
        }

        // Light around held letters.
        if glowing {
            self.glow.clear();
            self.glow.resize(ink_stride * h, 0);
            for (l, p) in line.letters.iter().zip(&self.poses) {
                if p.glow > 0.004 {
                    let x = (x + l.x * (stand.k - 1.0) + p.shift * stand.k).round() as i32;
                    let y = (stand.y - p.rise).round() as i32;
                    add(&mut self.glow, clip, l.glow(line.px), x, y, (p.glow * 255.0) as u16);
                }
            }
        }

        self.tint_columns(view, style, scale, pos, w, x, &stand, line, phase, front, over > 1.0);
        let stride = frame.stride() as usize;
        let Ok(mut data) = frame.data() else { return };
        let warm = lerp_rgb(view.palette.rim_top, view.palette.accent_action, 0.45);
        let warm = premultiply(warm, stand.alpha);
        for y in top..bottom {
            let to = &mut data[y * stride..][..w * 4];
            let ink = &ink_data[y * ink_stride..][..w];
            if glowing {
                // Keep the light from ending in a line at the edge of the picture.
                let edge = ((y + 1).min(h - y) as f64 / (4.0 * scale)).min(1.0);
                let warm = dim(warm, (edge * 255.0) as u64);
                blend(to, &self.glow[y * ink_stride..][..w], |_| warm);
            }
            blend(to, ink, |x| self.tint[x]);
        }
        drop(data);
        drop(ink_data);

        for (i, l) in line.letters.iter().enumerate() {
            let Some(picture) = &l.picture else { continue };
            let pose = self.poses.get(i).copied().unwrap_or(Pose::REST);
            let Ok(cr) = Context::new(&*frame) else { continue };
            cr.rectangle(0.0, y0 as f64, w as f64, (y1 - y0) as f64);
            cr.clip();
            cr.translate(x + (l.x + pose.shift) * stand.k, stand.y - pose.rise);
            cr.scale(stand.k * pose.scale, stand.k * pose.scale);
            if cr.set_source_surface(&picture.surface, picture.x, picture.y).is_ok() {
                let lit = self.tint.get((x + (l.x + l.w * 0.5) * stand.k).max(0.0) as usize);
                let _ = cr.paint_with_alpha(lit.map_or(stand.alpha, |t| (t >> 48) as f64 / 255.0));
            }
        }
    }

    /// Colour every column by how far the voice has come.
    #[allow(clippy::too_many_arguments)]
    fn tint_columns(
        &mut self,
        view: &View,
        style: &Style,
        scale: f64,
        pos: f64,
        w: usize,
        x: f64,
        stand: &Stand,
        line: &Line,
        phase: Phase,
        front: f64,
        faded: bool,
    ) {
        let shade = |k: f64| lerp_rgb(view.palette.capsule_fill(), view.palette.text_primary, k);
        let sung_now = stand.row == view.playing;
        let (side, middle, read) = if view.high_contrast { (0.86, 0.72, 0.90) } else { (0.62, 0.46, 0.74) };
        let ahead = lerp(side, middle, stand.focus);
        // While the reader looks around, only the sung line stands out.
        let ahead = if sung_now { ahead } else { lerp(ahead, read, view.browse) };
        let lit = if sung_now { stand.focus.max(view.browse) } else { stand.focus * (1.0 - view.browse) };
        let (ahead, sung) = (shade(ahead), lerp_rgb(shade(ahead), view.palette.text_primary, lit));

        self.tint.clear();
        if line.phase(pos) == Phase::Singing {
            let soft = 1.5 * line.px;
            let start = line.syllables.first().map_or(0.0, |s| s.from);
            let edge = if !view.animate {
                front
            } else if pos <= start {
                -soft
            } else {
                front * (1.0 + soft / line.width.max(1.0)) - soft * 0.5 * (1.0 - smoothstep(0.0, 0.12, pos - start))
            };
            let at = |read: f64| {
                if view.animate {
                    ((edge - read) / soft).clamp(0.0, 1.0)
                } else {
                    f64::from(read < edge)
                }
            };
            let mix = |t: f64| premultiply(lerp_rgb(ahead, sung, t), stand.alpha);
            for (i, l) in line.letters.iter().enumerate() {
                let pose = self.poses.get(i).copied().unwrap_or(Pose::REST);
                let width = (l.w * pose.scale * stand.k).max(1e-6);
                let left = x + (l.x + pose.shift + l.w * 0.5) * stand.k - width * 0.5;
                let end = if i + 1 == line.letters.len() { w } else { (left + width).round().clamp(0.0, w as f64) as usize };
                while self.tint.len() < end {
                    let along = ((self.tint.len() as f64 + 0.5 - left) / width).clamp(0.0, 1.0);
                    let along = if l.rtl { 1.0 - along } else { along };
                    self.tint.push(mix(at(l.read + along * l.w)));
                }
            }
        }
        let flat = premultiply(if phase == Phase::Sung { sung } else { ahead }, stand.alpha);
        self.tint.resize(w, flat);
        if faded {
            // Text that runs on past the edge fades out there.
            let pad = style.pad * scale;
            let (left, right) = (x < pad - 0.5, x + line.width * stand.k > w as f64 - pad + 0.5);
            let fade = 14.0 * scale;
            for (i, tint) in self.tint.iter_mut().enumerate() {
                let near = |from_edge: f64| smoothstep(0.0, fade, from_edge);
                let mut k = 1.0;
                if left {
                    k *= near(i as f64 - pad * 0.5);
                }
                if right {
                    k *= near(w as f64 - pad * 0.5 - i as f64);
                }
                if k < 1.0 {
                    *tint = dim(*tint, (k * 255.0) as u64);
                }
            }
        }
    }
}

fn clear(ink: &mut ImageSurface, top: usize, bottom: usize) {
    let stride = ink.stride() as usize;
    if let Ok(mut data) = ink.data() {
        data[top * stride..bottom * stride].fill(0);
    }
}

fn premultiply((r, g, b): Rgb, alpha: f64) -> Tint {
    let alpha = alpha.clamp(0.0, 1.0) * 255.0;
    [alpha, r * alpha, g * alpha, b * alpha].iter().fold(0, |t, v| t << 16 | (v + 0.5) as Tint)
}

/// Put a tint over every pixel of a row, as far as `cover` has inked it.
fn blend(row: &mut [u8], cover: &[u8], tint: impl Fn(usize) -> Tint) {
    for (block, (row, cover)) in row.chunks_mut(32).zip(cover.chunks(8)).enumerate() {
        // Most of a row is empty.
        if cover.iter().all(|&c| c == 0) {
            continue;
        }
        for (i, (pixel, &c)) in row.chunks_exact_mut(4).zip(cover).enumerate() {
            if c == 0 {
                continue;
            }
            let over = dim(tint(block * 8 + i), u64::from(c));
            let under = u64::from(u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]));
            let under = (under | under << 16) & 0x0000_FFFF_0000_FFFF;
            let under = (under | under << 8) & CHANNELS;
            let mixed = over + dim(under, 255 - (over >> 48));
            let mixed = (mixed | mixed >> 8) & 0x0000_FFFF_0000_FFFF;
            pixel.copy_from_slice(&((mixed | mixed >> 16) as u32).to_ne_bytes());
        }
    }
}

fn stand(view: &View, style: &Style, scale: f64, row: usize, middle: usize, touch: ReelTouch) -> Stand {
    // Rows below the middle follow a moment later, so that a change runs through them.
    let near = row as f64 - view.scroll;
    let delta = row as f64 - lerp(view.scroll, view.trail, smoothstep(0.0, 1.2, near));
    let delta = if delta.abs() < 0.002 { 0.0 } else { delta };
    let away = delta.abs();
    let focus = 1.0 - smoothstep(0.0, 1.0, away);
    let touched = (row + 1).checked_sub(middle).filter(|&i| i < 3);
    let (hover, press) = touched.map_or((0.0, 0.0), |i| (touch.hover[i], touch.press[i]));
    let hover = if press > PRESSED { 1.0 } else { hover };
    let open = view.browse.max(hover);
    let side = match style.side_alpha {
        0.0 => 0.0,
        _ if view.high_contrast => 0.9,
        side => lerp(side, 0.9, open),
    };
    let (from, gone) = if delta > 0.0 { style.below } else { style.above };
    let alpha = lerp(side, 1.0, focus) * (1.0 - smoothstep(from, gone, away));
    let pitch = (style.pitch * scale).round();
    let k = lerp(style.rest, 1.0, focus) * press_scale(0.975, press);
    Stand {
        row,
        y: (style.baseline * scale).round() + delta * pitch,
        k,
        focus,
        haze: if view.high_contrast { 0.0 } else { smoothstep(0.05, 1.0, away) * (1.0 - open) },
        alpha,
    }
}

/// Three dots that breathe and fill up until the next line.
#[allow(clippy::too_many_arguments)]
fn draw_pause(
    frame: &ImageSurface,
    view: &View,
    style: &Style,
    scale: f64,
    pos: f64,
    w: usize,
    (y0, y1): (usize, usize),
    stand: &Stand,
    (from, to): (f64, f64),
) -> Result<(), cairo::Error> {
    let away = 1.0 - stand.focus;
    // A pause is only there while it lasts, or for a reader who passes it.
    let alpha = smoothstep(0.55, 0.0, away).max(view.browse * 0.6) * stand.alpha;
    if alpha <= 0.004 {
        return Ok(());
    }
    let size = style.size * scale * stand.k;
    let done = ((pos - from) / (to - from).max(1e-6)).clamp(0.0, 1.0);
    let breath = if view.animate { 1.0 + 0.12 * ((pos - from) * 2.6).sin() } else { 1.0 };
    let x = if style.centered { w as f64 * 0.5 } else { style.pad * scale + size };
    let cr = Context::new(frame)?;
    cr.rectangle(0.0, y0 as f64, w as f64, (y1 - y0) as f64);
    cr.clip();
    for i in 0..3 {
        let i = f64::from(i);
        let lit = smoothstep(i / 3.0, (i + 1.0) / 3.0, done);
        cr.new_path();
        cr.arc(
            x + (i - 1.0) * size * 0.78,
            stand.y - size * 0.34,
            size * 0.17 * breath * lerp(0.85, 1.1, lit),
            0.0,
            std::f64::consts::TAU,
        );
        let ahead = lerp_rgb(view.palette.capsule_fill(), view.palette.text_primary, 0.4);
        color(&cr, lerp_rgb(ahead, view.palette.text_primary, lit), alpha);
        cr.fill()?;
    }
    Ok(())
}

/// Device rows the sung line and its light can reach.
fn band(style: &Style, scale: f64, h: usize) -> (usize, usize) {
    let (up, down) = (style.size * 1.9 + 1.0, style.size * 1.2 + 1.0);
    let top = ((style.baseline - up) * scale).floor().max(0.0) as usize;
    let bottom = ((style.baseline + down) * scale).ceil() as usize;
    (top.min(h), bottom.min(h))
}

/// Whether the row that is sung moves at `pos`, without any scrolling.
pub(super) fn busy(timeline: &Timeline, pos_us: u64, playing: usize) -> bool {
    match timeline.rows().get(playing) {
        Some(Row::Cue(cue)) => timeline.get(*cue).is_some_and(|cue| {
            let (Some(first), Some(last)) = (cue.spans.first(), cue.spans.last()) else {
                // Just long enough to paint the line once it is lit.
                let at = lit_from(cue);
                return pos_us + 60_000 >= at && pos_us <= at + 100_000;
            };
            pos_us + 60_000 >= first.start_us && pos_us <= last.end_us + 700_000
        }),
        Some(Row::Pause { .. }) => true,
        None => false,
    }
}

/// Place of the pill's lyric around the text area `rect`, with room for its light.
pub(super) fn compact_area(rect: Rect) -> Rect {
    Rect {
        x: rect.x - COMPACT.pad,
        y: rect.y - 7.0,
        w: rect.w + 2.0 * COMPACT.pad,
        h: 32.0,
    }
}

/// The part of the reel that changes while a line is sung.
pub(super) fn reel_band(reel: Rect) -> Rect {
    let top = (REEL.baseline - REEL.size * 1.9 - 1.0).max(0.0);
    let bottom = (REEL.baseline + REEL.size * 1.2 + 1.0).min(reel.h);
    Rect { y: reel.y + top, h: bottom - top, ..reel }
}

fn draw(
    cr: &Context,
    view: &View,
    style: &Style,
    area: Rect,
    text_w: f64,
    touch: ReelTouch,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let scale = raster_device_scale(cr).0;
    let (w, h) = ((area.w * scale).ceil() as usize, (area.h * scale).ceil() as usize);
    PAINTERS.with(|painters| {
        let painter = &mut painters.borrow_mut()[style.painter];
        painter.update(view, style, text_w, scale, w, h, touch);
        let Some(frame) = &painter.frame else { return Ok(()) };
        frame.set_device_scale(scale, scale);
        cr.save()?;
        cr.rectangle(area.x, area.y, area.w, area.h);
        cr.clip();
        let painted = paint_surface(cr, frame, area.x, area.y, alpha);
        frame.set_device_scale(1.0, 1.0);
        cr.restore()?;
        painted
    })
}

/// The lyric in the pill: one line, from the left.
pub(super) fn draw_compact(
    cr: &Context,
    view: &View,
    rect: Rect,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 || rect.w <= 1.0 {
        return Ok(());
    }
    draw(cr, view, &COMPACT, compact_area(rect), 0.0, ReelTouch::default(), alpha)
}

/// The lyrics in the open player: the sung line between its neighbours, all of them clickable.
/// Lines are fitted to `target_text_w`, the width they have once the player is open, so that they
/// keep their size while it opens.
pub(super) fn draw_reel(
    cr: &Context,
    view: &View,
    reel: Rect,
    target_text_w: f64,
    touch: ReelTouch,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 || reel.w <= 8.0 || reel.h <= 8.0 {
        return Ok(());
    }
    for (i, (&hover, &press)) in touch.hover.iter().zip(&touch.press).enumerate() {
        let row = reel_row(reel, i as f64 - 1.0);
        draw_row_pill(cr, row, hover, press, view.palette, view.high_contrast, alpha)?;
    }
    // A reel that is still opening shows its middle.
    let shown = Rect { y: reel.y + (reel.h - REEL_HEIGHT) * 0.5, h: REEL_HEIGHT, ..reel };
    cr.save()?;
    cr.rectangle(reel.x, reel.y, reel.w, reel.h);
    cr.clip();
    draw(cr, view, &REEL, shown, target_text_w, touch, alpha)?;
    cr.restore()
}

/// Where the pointer finds the row `offset` rows from the middle.
pub(super) fn reel_row(reel: Rect, offset: f64) -> Rect {
    let middle = reel.y + reel.h * 0.5;
    Rect {
        y: middle + offset * REEL_ROW_PITCH - REEL_ROW_HIT_H * 0.5,
        h: REEL_ROW_HIT_H,
        ..reel
    }
}

fn draw_row_pill(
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
    rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 9.0);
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

    const W: i32 = 380;
    const REEL_RECT: Rect = Rect { x: 14.0, y: 4.0, w: 352.0, h: REEL_HEIGHT };

    /// A cue whose words are sung one after another, each for as many milliseconds as given.
    fn sung(start_ms: u64, text: &str, words: &[u64]) -> Cue {
        let mut at = start_ms * 1000;
        let mut byte = 0;
        let spans: Vec<_> = text
            .split(' ')
            .zip(words)
            .map(|(word, ms)| {
                let span = TimedSpan { start_us: at, end_us: at + ms * 1000, bytes: byte..byte + word.len() };
                at = span.end_us;
                byte += word.len() + 1;
                span
            })
            .collect();
        Cue { start_us: start_ms * 1000, end_us: at, text: text.into(), spans }
    }

    fn unsung(start_ms: u64, end_ms: u64, text: &str) -> Cue {
        Cue { start_us: start_ms * 1000, end_us: end_ms * 1000, text: text.into(), spans: vec![] }
    }

    fn song(cues: Vec<Cue>) -> Rc<Timeline> {
        Rc::new(Timeline::new(cues).unwrap().with_pauses())
    }

    fn palette() -> Palette {
        Palette { text_suggestion: (0.5, 0.5, 0.5), text_primary: (1.0, 1.0, 1.0), ..Palette::default() }
    }

    /// A view that rests on the row sung at `ms`.
    fn at<'a>(timeline: &'a Rc<Timeline>, palette: &'a Palette, ms: u64) -> View<'a> {
        let playing = timeline.row_at(ms * 1000, 0);
        View {
            timeline,
            font: "Sans",
            pos_us: ms * 1000,
            playing,
            scroll: playing as f64,
            trail: playing as f64,
            browse: 0.0,
            palette,
            animate: true,
            high_contrast: false,
        }
    }

    fn reel_on(surface: &ImageSurface, view: &View, clip: Option<Rect>) {
        let cr = Context::new(surface).unwrap();
        if let Some(r) = clip {
            cr.rectangle(r.x.floor(), r.y.floor(), r.w.ceil(), r.h.ceil());
            cr.clip();
        }
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.set_operator(cairo::Operator::Over);
        draw_reel(&cr, view, REEL_RECT, 332.0, ReelTouch::default(), 1.0).unwrap();
    }

    fn reel(view: &View) -> Vec<u8> {
        clear_cache();
        let mut surface = ImageSurface::create(Format::ARgb32, W, 112).unwrap();
        reel_on(&surface, view, None);
        let data = surface.data().unwrap().to_vec();
        data
    }

    fn pill(view: &View) -> Vec<u8> {
        clear_cache();
        let mut surface = ImageSurface::create(Format::ARgb32, W, 40).unwrap();
        {
            let cr = Context::new(&surface).unwrap();
            let rect = Rect { x: 10.0, y: 8.0, w: 360.0, h: 18.5 };
            draw_compact(&cr, view, rect, 1.0).unwrap();
        }
        let data = surface.data().unwrap().to_vec();
        data
    }

    /// Columns and rows in which two pictures differ.
    fn changes(a: &[u8], b: &[u8]) -> (Vec<usize>, Vec<usize>) {
        let (mut columns, mut rows) = (Vec::new(), Vec::new());
        for (i, (a, b)) in a.chunks_exact(4).zip(b.chunks_exact(4)).enumerate() {
            if a != b {
                columns.push(i % W as usize);
                rows.push(i / W as usize);
            }
        }
        columns.sort_unstable();
        rows.sort_unstable();
        (columns, rows)
    }

    fn light(picture: &[u8], rows: std::ops::Range<usize>) -> u64 {
        picture[rows.start * W as usize * 4..rows.end * W as usize * 4].iter().map(|&v| u64::from(v)).sum()
    }

    #[test]
    fn the_voice_moves_through_a_line_in_reading_order_and_returns_on_a_seek() {
        let palette = palette();
        for (text, rtl) in [("Wide open water", false), ("שלום לך עולם", true)] {
            let song = song(vec![sung(1000, text, &[300, 300, 300])]);
            let [early, middle, late, again] = [1200, 1500, 1800, 1200].map(|ms| pill(&at(&song, &palette, ms)));
            let left = |a: &[u8], b: &[u8]| {
                let columns = changes(a, b).0;
                columns[columns.len() / 2]
            };
            assert_eq!(left(&early, &middle) < left(&middle, &late), !rtl, "{text}");
            assert!(early == again, "a seek back shows the same picture");
        }
    }

    #[test]
    fn letters_rise_and_held_ones_glow() {
        let palette = palette();
        let song = song(vec![sung(0, "one", &[300]), sung(5000, "one", &[3000])]);
        let line = |cue: usize| {
            line(song.get(cue).unwrap(), &Setting::new(&REEL, "Sans", 1.0, 332.0))
        };
        assert!(line(0).letters.iter().all(|l| l.hold == 0.0));
        assert!(line(1).letters.iter().all(|l| l.hold == 1.0));

        // Sung letters end exactly one step above the baseline, on the pixel grid.
        let first = |picture: &[u8]| picture.chunks_exact(W as usize * 4).position(|r| r.iter().any(|&v| v > 60)).unwrap();
        let on_first = |ms| reel(&View { playing: 0, scroll: 0.0, trail: 0.0, ..at(&song, &palette, ms) });
        let (before, after) = (on_first(0), on_first(1500));
        assert_eq!(first(&before) - first(&after), line(0).lift as usize);

        // The halo reaches past the letters and is gone once they let go.
        let (glowing, over) = (reel(&at(&song, &palette, 7000)), reel(&at(&song, &palette, 9500)));
        assert!(light(&glowing, 20..36) > light(&over, 20..36) + 1000);
    }

    #[test]
    fn a_line_at_rest_is_the_same_whether_its_letters_moved_or_not() {
        // Letters in motion are outlines, and resting ones are masks. They have to meet exactly.
        let palette = palette();
        let song = song(vec![sung(0, "Quiet before the morning", &[200, 200, 200, 200])]);
        let line_end = 800 + (RISE * 1000.0) as u64;
        let step = |a: u64, b: u64| {
            let (a, b) = (reel(&at(&song, &palette, a)), reel(&at(&song, &palette, b)));
            a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b)).max().unwrap()
        };
        assert_eq!(step(line_end + 100, line_end + 900), 0);
        for ms in (700..line_end + 60).step_by(4) {
            assert!(step(ms, ms + 1) <= 40, "jump of {} at {ms} ms", step(ms, ms + 1));
        }
    }

    #[test]
    fn painting_only_the_sung_line_gives_the_same_picture() {
        let palette = palette();
        let song = song(vec![
            sung(0, "Over the water", &[300, 300, 900]),
            sung(2000, "Drift with the tide tonight", &[400, 200, 200, 700, 1600]),
            sung(5600, "Stars on the glow", &[300, 200, 200, 900]),
        ]);
        clear_cache();
        let mut kept = ImageSurface::create(Format::ARgb32, W, 112).unwrap();
        reel_on(&kept, &at(&song, &palette, 2100), None);
        for ms in (2100..5500).step_by(37) {
            let view = at(&song, &palette, ms);
            reel_on(&kept, &view, Some(reel_band(REEL_RECT)));
            let partial = kept.data().unwrap().to_vec();
            let (columns, rows) = changes(&partial, &reel(&view));
            assert!(rows.is_empty(), "{ms} ms: columns {columns:?}, rows {rows:?}");
            // `reel` forgot what was painted, so start from the whole picture again.
            reel_on(&kept, &view, None);
        }
    }

    #[test]
    fn nothing_moves_without_word_timing_or_with_reduced_motion() {
        let palette = palette();
        let lines = song(vec![unsung(0, 4000, "Steady line")]);
        assert!(!busy(&lines, 2_000_000, 0));
        assert!(reel(&at(&lines, &palette, 1200)) == reel(&at(&lines, &palette, 3800)));

        let words = song(vec![sung(0, "Steady words here", &[1000, 1000, 1000])]);
        let still = |ms| reel(&View { animate: false, ..at(&words, &palette, ms) });
        assert!(still(200) == still(900), "a word is lit as a whole");
        assert!(still(900) != still(1100));
        assert!(busy(&words, 1_500_000, 0) && !busy(&words, 4_000_000, 0));
    }

    #[test]
    fn a_line_without_word_timing_lights_up_at_once() {
        let palette = palette();
        let song = song(vec![unsung(1000, 5000, "Steady line"), unsung(5000, 9000, "Another one")]);
        let lit = 1000 - LINE_LEAD_US / 1000;
        for picture in [reel, pill] {
            let [before, ahead, first, later] =
                [0, lit - 1, lit, 4000].map(|ms| picture(&at(&song, &palette, ms)));
            assert!(before == ahead && ahead != first);
            assert!(first == later, "it is complete in its first frame");
        }
        assert!(busy(&song, lit * 1000, 0) && !busy(&song, 1_000_000, 0));

        // The next line looks the same on its way to the middle as it does once it starts.
        let arriving = |ms| reel(&View { playing: 1, scroll: 0.6, trail: 0.6, ..at(&song, &palette, ms) });
        assert!(arriving(4800) == arriving(5200));
    }

    #[test]
    fn neighbours_rest_out_of_focus_until_the_reader_looks_at_them() {
        let palette = palette();
        let song = song(vec![
            unsung(0, 2000, "First line"),
            unsung(2000, 4000, "Second line"),
            unsung(4000, 6000, "Third line"),
        ]);
        let resting = reel(&at(&song, &palette, 3500));
        let reading = reel(&View { browse: 1.0, ..at(&song, &palette, 3500) });
        let sharpest = |picture: &[u8], rows: std::ops::Range<usize>| {
            rows.flat_map(|y| (0..W as usize - 1).map(move |x| (y * W as usize + x) * 4 + 3))
                .map(|i| picture[i].abs_diff(picture[i + 4]))
                .max()
                .unwrap()
        };
        // Middle row at 54 + 7.5, its neighbours 33 above and below.
        for rows in [16..32, 82..98] {
            assert!(light(&resting, rows.clone()) > 0);
            assert!(sharpest(&resting, rows.clone()) * 2 < sharpest(&reading, rows));
        }

        // No row is cut off at an edge on its way out.
        for tenth in 0..10 {
            let scroll = 1.0 + f64::from(tenth) / 10.0;
            let moving = reel(&View { browse: 1.0, scroll, trail: scroll, ..at(&song, &palette, 3500) });
            assert!(light(&moving, 4..5) + light(&moving, 103..104) < 6000, "at {scroll}");
        }

        // Scrolling moves every row, and the sung line stays the brightest wherever it is.
        let away = reel(&View { browse: 1.0, scroll: 2.0, trail: 2.0, ..at(&song, &palette, 3500) });
        let brightest = |rows: std::ops::Range<usize>| {
            away[rows.start * W as usize * 4..rows.end * W as usize * 4].iter().step_by(4).max().copied()
        };
        assert!(brightest(16..32) > brightest(42..68));
    }

    #[test]
    fn a_seek_between_two_still_moments_is_painted() {
        let palette = palette();
        let song = song(vec![unsung(1000, 9000, "A line held for long")]);
        clear_cache();
        let mut kept = ImageSurface::create(Format::ARgb32, W, 112).unwrap();
        for ms in [5000, 700, 8000, 650] {
            assert!(!busy(&song, ms * 1000, 0));
            reel_on(&kept, &at(&song, &palette, ms), None);
            let kept = kept.data().unwrap().to_vec();
            PAINTERS.with(|p| std::mem::take(&mut *p.borrow_mut()));
            let mut fresh = ImageSurface::create(Format::ARgb32, W, 112).unwrap();
            reel_on(&fresh, &at(&song, &palette, ms), None);
            assert!(kept == fresh.data().unwrap().to_vec(), "{ms} ms");
        }
    }

    #[test]
    fn long_lines_shrink_first_and_then_follow_the_voice() {
        let palette = palette();
        let long = "A line that goes on and on past every edge of the player until it has to move along";
        let words = vec![200; long.split(' ').count()];
        let song = song(vec![sung(0, "Short", &[300]), sung(1000, long, &words)]);
        let setting = Setting::new(&REEL, "Sans", 1.0, 332.0);
        assert_eq!(line(song.get(0).unwrap(), &setting).px, REEL_SIZE);
        assert_eq!(line(song.get(1).unwrap(), &setting).px, REEL_MIN_SIZE);
        let columns = |ms| {
            let picture = reel(&at(&song, &palette, ms));
            let ink: Vec<_> = (0..W as usize)
                .filter(|x| (42..68).any(|y| picture[(y * W as usize + x) * 4 + 3] > 60))
                .collect();
            (ink[0], ink[ink.len() - 1])
        };
        let ((left, right), (end_left, end_right)) = (columns(1000), columns(9000));
        // It runs off the right edge at first and off the left one in the end.
        assert!(left < end_left.max(30) && right > 330, "{left}..{right}");
        assert!(end_right <= 360 && end_left >= 14, "{end_left}..{end_right}");

        // Without word timing nobody knows where the voice is, so the beginning stays.
        let untimed = self::song(vec![unsung(0, 9000, long)]);
        assert!(reel(&at(&untimed, &palette, 1000)) == reel(&at(&untimed, &palette, 8000)));
        let start = reel(&at(&untimed, &palette, 8000));
        assert!((24..34).any(|x| (42..68).any(|y| start[(y * W as usize + x) * 4 + 3] > 60)));
    }

    #[test]
    fn letters_come_from_the_shaped_text() {
        let setting = Setting::new(&REEL, "Sans", 1.2, 332.0);
        for text in ["office waffle", "سلام عليكم", "e\u{301}te\u{301} 한국어", "नमस्ते दुनिया", "🌊 waves"] {
            let cue = unsung(0, 2000, text);
            let line = line(&cue, &setting);
            let width = with_measure_context(|cr| {
                let layout = make_layout(cr, "Sans", EM, Weight::Semibold, text);
                f64::from(layout.size().0) / f64::from(SCALE) * line.px / EM
            });
            assert!((line.width - width).abs() < 0.5, "{text}: {} against {width}", line.width);
            assert!(line.letters.len() <= text.chars().count(), "{text}");
            // Side by side from left to right, and each place in the reading order taken once.
            assert!(line.letters.windows(2).all(|l| (l[0].x + l[0].w - l[1].x).abs() < 0.5), "{text}");
            let read: f64 = line.letters.iter().map(|l| l.w).sum();
            assert!((read - line.width).abs() < 0.5, "{text}");
        }
    }
}
