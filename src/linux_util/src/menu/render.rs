use iced_graphics::text::cosmic_text::{
    Attrs, Buffer, Color, Family, Metrics, Shaping, SwashCache,
};
use tiny_skia::{Color as SkColor, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

use jfn_platform_abi::{MenuItem, Scale, Unrepresentable};

// Logical (unscaled) metrics; multiplied by the display scale at layout time.
const FONT_PX: f32 = 13.0;
/// Row, separator and vertical-padding heights in logical pixels, whole
/// counts: their physical values are [`Scale::to_physical`] of these, with no
/// float round-trip.
const ROW_H: i32 = 28;
const SEP_H: i32 = 9;
const PAD_Y: i32 = 4;
const PAD_X: f32 = 12.0;
const PAD_RIGHT: f32 = 24.0;
const MIN_W: f32 = 160.0;
const RADIUS: f32 = 4.0;

fn bg() -> SkColor {
    SkColor::from_rgba8(0x2b, 0x2b, 0x2b, 0xff)
}
fn border() -> SkColor {
    SkColor::from_rgba8(0x55, 0x55, 0x55, 0xff)
}
fn hover() -> SkColor {
    SkColor::from_rgba8(0x3d, 0x3d, 0x3d, 0xff)
}
fn sep() -> SkColor {
    SkColor::from_rgba8(0x44, 0x44, 0x44, 0xff)
}
const TEXT: Color = Color::rgb(0xe0, 0xe0, 0xe0);
const TEXT_DISABLED: Color = Color::rgb(0x66, 0x66, 0x66);

/// Geometry in physical pixels relative to the menu's top-left.
#[derive(Clone)]
pub struct Row {
    pub item: usize,
    pub y: i32,
    pub h: i32,
    pub separator: bool,
    pub enabled: bool,
}

#[derive(Clone)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    pub rows: Vec<Row>,
    pub selectable: Vec<usize>,
    scale: Scale,
}

impl Layout {
    #[cfg(test)]
    pub const fn for_test(width: i32, height: i32, rows: Vec<Row>, selectable: Vec<usize>) -> Self {
        Self {
            width,
            height,
            rows,
            selectable,
            scale: Scale::ONE,
        }
    }

    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && x < self.width && y >= 0 && y < self.height
    }

    pub fn row_at(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || x >= self.width || y < 0 || y >= self.height {
            return None;
        }
        self.rows
            .iter()
            .find(|r| !r.separator && r.enabled && y >= r.y && y < r.y + r.h)
            .map(|r| r.item)
    }

    pub fn step(&self, active: i32, forward: bool) -> i32 {
        if self.selectable.is_empty() {
            return -1;
        }
        let active = usize::try_from(active).ok();
        let pos = self.selectable.iter().position(|&i| Some(i) == active);
        let next = match pos {
            Some(p) if forward => (p + 1) % self.selectable.len(),
            Some(p) => (p + self.selectable.len() - 1) % self.selectable.len(),
            None if forward => 0,
            None => self.selectable.len() - 1,
        };
        i32::try_from(self.selectable[next]).unwrap_or(-1)
    }
}

fn with_font_system<R>(
    f: impl FnOnce(&mut iced_graphics::text::cosmic_text::FontSystem) -> R,
) -> R {
    let mut guard = match iced_graphics::text::font_system().write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    f(guard.raw())
}

/// The menu's glyph cache. The font system it shapes through is the process's
/// one, so the menu thread never runs a font scan of its own.
pub struct Fonts {
    cache: SwashCache,
}

impl Fonts {
    pub fn new() -> Self {
        Self {
            cache: SwashCache::new(),
        }
    }

    fn shape(text: &str, font_px: f32) -> Buffer {
        with_font_system(|system| {
            let mut buf = Buffer::new(system, Metrics::new(font_px, font_px * 1.3));
            buf.set_size(None, None);
            buf.set_text(
                text,
                &Attrs::new().family(Family::SansSerif),
                Shaping::Advanced,
                None,
            );
            buf.shape_until_scroll(system, false);
            buf
        })
    }

    fn text_width(text: &str, font_px: f32) -> f32 {
        Self::shape(text, font_px)
            .layout_runs()
            .map(|r| r.line_w)
            .fold(0.0_f32, f32::max)
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Self::new()
    }
}

pub fn layout(items: &[MenuItem], scale: Scale) -> Result<Layout, Unrepresentable> {
    let s = scale.as_f32();
    let font_px = FONT_PX * s;
    let row_h = scale.to_physical(ROW_H)?;
    let sep_h = scale.to_physical(SEP_H)?;
    let pad_y = scale.to_physical(PAD_Y)?;
    let text_w_budget = (PAD_X + PAD_RIGHT) * s;

    let mut max_text = MIN_W.mul_add(s, -text_w_budget);
    for it in items {
        if !it.separator {
            max_text = max_text.max(Fonts::text_width(&it.label, font_px));
        }
    }
    let width = (max_text + text_w_budget).ceil() as i32;

    let mut rows = Vec::with_capacity(items.len());
    let mut selectable = Vec::new();
    let mut y = pad_y;
    for (i, it) in items.iter().enumerate() {
        let h = if it.separator { sep_h } else { row_h };
        rows.push(Row {
            item: i,
            y,
            h,
            separator: it.separator,
            enabled: it.enabled,
        });
        if !it.separator && it.enabled {
            selectable.push(i);
        }
        y += h;
    }
    let height = y + pad_y;

    Ok(Layout {
        width,
        height,
        rows,
        selectable,
        scale,
    })
}

pub fn paint(
    fonts: &mut Fonts,
    layout: &Layout,
    items: &[MenuItem],
    active: i32,
) -> Option<Pixmap> {
    let s = layout.scale.as_f32();
    let mut pm = Pixmap::new(layout.width as u32, layout.height as u32)?;

    let w = layout.width as f32;
    let h = layout.height as f32;
    let radius = RADIUS * s;

    if let Some(path) = rounded_rect(0.5, 0.5, w - 1.0, h - 1.0, radius) {
        let mut bgp = Paint::default();
        bgp.set_color(bg());
        bgp.anti_alias = true;
        pm.fill_path(&path, &bgp, FillRule::Winding, Transform::identity(), None);

        let stroke = tiny_skia::Stroke {
            width: 1.0,
            ..Default::default()
        };
        let mut bp = Paint::default();
        bp.set_color(border());
        bp.anti_alias = true;
        pm.stroke_path(&path, &bp, &stroke, Transform::identity(), None);
    }

    let pad_x = PAD_X * s;
    let font_px = FONT_PX * s;
    for row in &layout.rows {
        let it = &items[row.item];
        if row.separator {
            if let Some(rect) = Rect::from_xywh(
                pad_x,
                row.y as f32 + row.h as f32 / 2.0,
                2.0f32.mul_add(-pad_x, w),
                (1.0 * s).max(1.0),
            ) {
                let mut p = Paint::default();
                p.set_color(sep());
                pm.fill_rect(rect, &p, Transform::identity(), None);
            }
            continue;
        }

        if usize::try_from(active).is_ok_and(|active| active == row.item)
            && let Some(rect) = Rect::from_xywh(1.0, row.y as f32, w - 2.0, row.h as f32)
        {
            let mut p = Paint::default();
            p.set_color(hover());
            pm.fill_rect(rect, &p, Transform::identity(), None);
        }

        let color = if it.enabled { TEXT } else { TEXT_DISABLED };
        let baseline_y = row.y as f32 + (row.h as f32 - font_px) / 2.0;
        draw_text(fonts, &mut pm, &it.label, font_px, pad_x, baseline_y, color);
    }

    Some(pm)
}

fn draw_text(
    fonts: &mut Fonts,
    pm: &mut Pixmap,
    text: &str,
    font_px: f32,
    ox: f32,
    oy: f32,
    color: Color,
) {
    let mut buf = Fonts::shape(text, font_px);
    let mut paint = Paint::default();
    with_font_system(|system| {
        buf.draw(system, &mut fonts.cache, color, |x, y, w, h, c| {
            let Some(rect) = Rect::from_xywh(x as f32 + ox, y as f32 + oy, w as f32, h as f32)
            else {
                return;
            };
            paint.set_color_rgba8(c.r(), c.g(), c.b(), c.a());
            pm.fill_rect(rect, &paint, Transform::identity(), None);
        });
    });
}

fn rounded_rect(
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> Option<tiny_skia::Path> {
    let radius = radius.min(width / 2.0).min(height / 2.0).max(0.0);
    let (right, bottom) = (left + width, top + height);
    let mut pb = PathBuilder::new();
    pb.move_to(left + radius, top);
    pb.line_to(right - radius, top);
    pb.quad_to(right, top, right, top + radius);
    pb.line_to(right, bottom - radius);
    pb.quad_to(right, bottom, right - radius, bottom);
    pb.line_to(left + radius, bottom);
    pb.quad_to(left, bottom, left, bottom - radius);
    pb.line_to(left, top + radius);
    pb.quad_to(left, top, left + radius, top);
    pb.close();
    pb.finish()
}

/// Writes premultiplied BGRA (`wl_shm` ARGB8888 little-endian, X11 ARGB32), and
/// copies `min(dst.len(), pm.width() * pm.height() * 4)` bytes.
pub fn blit_bgra(pm: &Pixmap, dst: &mut [u8]) {
    let (out, _) = dst.as_chunks_mut::<4>();
    let (src, _) = pm.data().as_chunks::<4>();
    for (out, src) in out.iter_mut().zip(src) {
        *out = [src[2], src[1], src[0], src[3]];
    }
}
