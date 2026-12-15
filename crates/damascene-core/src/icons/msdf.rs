//! MSDF generation for vector icons.
//!
//! Mirrors `text::msdf` for `VectorAsset`s: each icon is rasterized once
//! into a multi-channel signed-distance field covering its source view
//! box, then sampled at any logical size by the same MSDF shader the
//! text pipeline uses.
//!
//! ## What the field is measured to
//!
//! An icon is the union of its *layers*: each path's fill under that
//! path's own fill rule, and the outline of each stroked subpath (kurbo
//! expands a stroke to a closed outline, since fdsm works on closed
//! contours). fdsm has no notion of a union. It measures distance to
//! every contour it is handed, reads inside and outside from the
//! direction each one winds, and then signs each pixel by one winding
//! number summed over all of them. So the contours are prepared first
//! (`layer_boundaries`): each is wound with its own layer's paint on
//! the side fdsm calls inside, and one its layer's edge never follows
//! is left out. And the sign is settled last (`settle_sign`): each
//! pixel takes its side of the midpoint from the layers themselves,
//! which is what holds where the summed winding number does not.
//!
//! Layers still overlap, and the field is measured to all of them: a
//! filled icon's centre line and the inner edge of its stroke lie
//! inside the icon, and the field dips along each. Leaving those two
//! out as well was tried for issue #167 and is not done. kurbo's
//! outline loops back on itself wherever a stroke turns tighter than
//! its own half width, and fdsm extends an edge past the end of such a
//! loop as far as no other edge is nearer; the buried contours are what
//! keep that to a pixel or two.
//!
//! ## Output coordinate system
//!
//! The MSDF bitmap is **y-down** (row 0 at the top). The icon's source
//! view box `[vx, vy, vw, vh]` is mapped to atlas pixels with a fixed
//! `spread_px` margin on every side, so a destination quad placed at
//! logical rect `[dx, dy, dw, dh]` should be expanded to
//! `[dx - dw * spread_px / (vw * px_per_unit), dy - dh * spread_px /
//! (vh * px_per_unit), dw * width / (vw * px_per_unit), dh * height /
//! (vh * px_per_unit)]` to include the spread margin.

// Lock in full per-item documentation for this module (issue #73).
#![warn(missing_docs)]

use fdsm::{
    bezier::{Point, Segment, prepared::PreparedComponent, scanline::FillRule},
    correct_error::{ErrorCorrectionConfig, correct_error_mtsdf},
    generate::generate_mtsdf,
    render::correct_sign_mtsdf,
    shape::{Contour, Shape},
};
use kurbo::{
    Affine, BezPath, Circle, ParamCurve, ParamCurveArclen, PathEl, Shape as _, Stroke, StrokeOpts,
    Vec2, stroke,
};

use crate::vector::{
    VectorAsset, VectorColor, VectorFillRule, VectorLineCap, VectorLineJoin, VectorSegment,
    VectorStroke,
};

/// One rasterized icon in MTSDF form, plus the metrics needed to place
/// its quad. The bitmap covers the source view box plus a `spread_px`
/// margin on every side. RGB carries the standard MSDF; A carries a
/// true single-channel SDF that the shader uses as a fallback at
/// sharp corners (kurbo's stroke→fill expansion creates plenty of
/// these, e.g. at miter joins where the stem meets the crossbar of a
/// stroked T).
#[derive(Clone, Debug, PartialEq)]
pub struct IconMsdf {
    /// RGBA MTSDF bitmap, packed `[r,g,b,a, …]`, length `width * height * 4`.
    pub rgba: Vec<u8>,
    /// Bitmap width in atlas pixels (view-box width × `px_per_unit` + 2 × spread).
    pub width: u32,
    /// Bitmap height in atlas pixels (view-box height × `px_per_unit` + 2 × spread).
    pub height: u32,
    /// MSDF spread radius in atlas pixels. Pass this through to the
    /// shader's `params.x` slot.
    pub spread: f32,
    /// Atlas pixels per source view-box unit. The icon's view box
    /// (`vw × vh` units) occupies `vw*px_per_unit × vh*px_per_unit`
    /// pixels in the centre of the bitmap.
    pub px_per_unit: f32,
    /// Source view box `[vx, vy, vw, vh]`, copied from the `VectorAsset`.
    pub view_box: [f32; 4],
}

/// Generate an MSDF for one vector asset.
///
/// `px_per_unit` is the atlas-pixel resolution per view-box unit;
/// `64.0 / 24.0` (≈2.67) gives roughly 64-pixel icons for lucide's
/// 24-unit view box. `spread_px` is the SDF half-range in atlas pixels;
/// 4–6 is typical. `default_stroke_width` is used when a path's stroke
/// is `currentColor` (lucide's default), so it inherits the runtime
/// stroke width instead of a baked-in value — this is baked into the
/// MSDF, so customising stroke width per render requires regenerating.
///
/// Returns `None` if the asset has no renderable paths or the resolved
/// bitmap dimensions would be zero.
pub fn build_icon_msdf(
    asset: &VectorAsset,
    px_per_unit: f64,
    spread_px: f64,
    default_stroke_width: f64,
    correct_error: bool,
) -> Option<IconMsdf> {
    let [vx, vy, vw, vh] = asset.view_box;
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }

    let width = ((vw as f64) * px_per_unit + 2.0 * spread_px).ceil() as u32;
    let height = ((vh as f64) * px_per_unit + 2.0 * spread_px).ceil() as u32;
    if width == 0 || height == 0 {
        return None;
    }

    // Map view box -> atlas: place (vx, vy) at (spread, spread).
    let s = px_per_unit;
    let to_atlas = Affine::new([
        s,
        0.0,
        0.0,
        s,
        spread_px - (vx as f64) * s,
        spread_px - (vy as f64) * s,
    ]);

    let layers = paint_layers(asset, default_stroke_width, to_atlas);
    let shape = layer_boundaries(&layers);
    if shape.contours.is_empty() {
        return None;
    }

    let colored = Shape::edge_coloring_simple(shape, 0.03, 0);
    let prepared = colored.prepare();
    let mut buf_f = image::Rgba32FImage::new(width, height);
    generate_mtsdf(&prepared, spread_px, &mut buf_f);
    if correct_error {
        correct_error_mtsdf(
            &mut buf_f,
            &colored,
            &prepared,
            spread_px,
            &ErrorCorrectionConfig::default(),
        );
    }
    correct_sign_mtsdf(&mut buf_f, &prepared, FillRule::Nonzero);
    settle_sign(&mut buf_f, &layers);
    let buf = rgba32f_to_rgba8(&buf_f);

    Some(IconMsdf {
        rgba: buf.into_raw(),
        width,
        height,
        spread: spread_px as f32,
        px_per_unit: px_per_unit as f32,
        view_box: asset.view_box,
    })
}

fn rgba32f_to_rgba8(src: &image::Rgba32FImage) -> image::RgbaImage {
    let mut dst = image::RgbaImage::new(src.width(), src.height());
    for (x, y, p) in src.enumerate_pixels() {
        let r = (p[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (p[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (p[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        let a = (p[3].clamp(0.0, 1.0) * 255.0).round() as u8;
        dst.put_pixel(x, y, image::Rgba([r, g, b, a]));
    }
    dst
}

/// One thing an icon paints: a path's fill under that path's fill
/// rule, or the outline of one stroked subpath. The icon is the union
/// of its layers.
struct Layer {
    /// The layer's contours in atlas pixels, closed, wound as authored.
    contours: Vec<BezPath>,
    /// The same contours in the form fdsm answers winding queries
    /// from, moved right by `shift`.
    winding: PreparedComponent,
    /// How far right `winding` sits of `contours`: enough to put all
    /// of it at positive x. fdsm orders a scanline's crossings by the
    /// bit pattern of their x, which is their order only when none is
    /// negative; a path reaching more than the spread left of its view
    /// box would otherwise be read with its crossings shuffled.
    shift: f64,
    /// Which winding numbers the layer paints.
    rule: FillRule,
    /// Atlas-pixel bounds; nothing outside them is painted.
    bounds: kurbo::Rect,
}

impl Layer {
    /// A layer of `contours`, each closed if it is not: a fill closes
    /// the subpaths its path leaves open, and kurbo's outline of an
    /// open stroke ends where it began without saying so. `None` when
    /// there is nothing to paint.
    fn new(mut contours: Vec<BezPath>, rule: FillRule) -> Option<Self> {
        for contour in &mut contours {
            if !matches!(contour.elements().last(), Some(PathEl::ClosePath)) {
                contour.close_path();
            }
        }
        let bounds = contours
            .iter()
            .map(|c| c.bounding_box())
            .reduce(|a, b| a.union(b))?;
        let shift = if bounds.x0 < 0.0 {
            1.0 - bounds.x0
        } else {
            0.0
        };
        let mut shape = Shape::default();
        for contour in &contours {
            push_bezpath_contours(&(Affine::translate((shift, 0.0)) * contour), &mut shape);
        }
        Some(Self {
            contours,
            winding: shape.prepare(),
            shift,
            rule,
            bounds,
        })
    }

    /// Whether the layer paints the point.
    fn covers(&self, p: kurbo::Point) -> bool {
        self.bounds.contains(p)
            && self
                .winding
                .scanline(p.y)
                .cursor()
                .filled(p.x + self.shift, self.rule)
    }
}

/// Everything the asset paints, in atlas pixels.
fn paint_layers(asset: &VectorAsset, default_stroke_width: f64, to_atlas: Affine) -> Vec<Layer> {
    let mut layers = Vec::new();
    for path in &asset.paths {
        let subpaths = subpaths(&vector_segments_to_kurbo(&path.segments));
        if let Some(fill) = path.fill {
            let rule = match fill.rule {
                VectorFillRule::NonZero => FillRule::Nonzero,
                VectorFillRule::EvenOdd => FillRule::Odd,
            };
            let contours = subpaths.iter().map(|subpath| to_atlas * subpath);
            layers.extend(Layer::new(contours.collect(), rule));
        }
        if let Some(stroke) = &path.stroke {
            // A layer per subpath: a stroke is the union of its
            // subpaths' strokes, and kurbo's outline of one is meant
            // for the non-zero rule on its own.
            for subpath in &subpaths {
                let outline = to_atlas * stroke_outline(subpath, stroke, default_stroke_width);
                layers.extend(Layer::new(self::subpaths(&outline), FillRule::Nonzero));
            }
        }
    }
    layers
}

/// How far off a contour, in atlas pixels, [`layer_boundaries`] looks
/// to either side of it: a small fraction of the one-pixel pitch the
/// field is sampled at.
const PROBE_PX: f64 = 1.0 / 32.0;

/// How far apart along a contour, in atlas pixels, [`layer_boundaries`]
/// looks. A stretch of edge shorter than this can fall between two
/// looks, and it is also too short for a field sampled every pixel to
/// hold.
const PROBE_SPACING_PX: f64 = 0.5;

/// The contours the distance field is measured to: each contour its
/// own layer's edge runs along, wound with that layer's paint on the
/// side fdsm measures as inside — the left of the direction of travel,
/// y down. Wound alike, the layers add up under fdsm's one winding
/// number instead of cancelling.
///
/// Whether a layer's edge runs along a contour is asked a little to
/// either side of it, every [`PROBE_SPACING_PX`] of its length: the
/// layer paints one side and not the other. Each answer counts for the
/// length it stands for. By length, because kurbo's outlines are full
/// of segments with next to none — the inside of a rounded corner as
/// tight as the stroke is wide comes out as four curves a hundredth of
/// a pixel long — and counted one apiece they outvote the sides of the
/// shape. All along, because subpaths that overlap are each buried in
/// the other for a stretch and each still carry part of the edge, be
/// it only at a tip.
///
/// A contour with no length of edge bounds nothing: a line its fill
/// closed back on itself, a subpath nested in another the same way
/// round under the non-zero rule, the inner outline of a dot. Measuring
/// to it would only draw a seam, and it is left out. One with any is
/// kept whole, wound the way most of its edge runs.
fn layer_boundaries(layers: &[Layer]) -> Shape<Contour> {
    let mut shape = Shape::default();
    for layer in layers {
        for contour in &layer.contours {
            // Length of edge with paint on its left, and on its right.
            // A contour that crosses itself or a neighbour has both.
            let (mut on_left, mut on_right) = (0.0, 0.0);
            for seg in contour.segments() {
                let length = seg.arclen(1e-3);
                let probes = (length / PROBE_SPACING_PX).ceil().max(1.0);
                for i in 0..probes as usize {
                    let t = (i as f64 + 0.5) / probes;
                    let along = seg.eval(t + 1e-3) - seg.eval(t - 1e-3);
                    let step = along.hypot();
                    if step == 0.0 {
                        continue;
                    }
                    let left = PROBE_PX / step * Vec2::new(along.y, -along.x);
                    let at = seg.eval(t);
                    match (layer.covers(at + left), layer.covers(at - left)) {
                        (true, false) => on_left += length / probes,
                        (false, true) => on_right += length / probes,
                        _ => {}
                    }
                }
            }
            if on_left + on_right <= PROBE_PX {
                continue;
            }
            if on_right > on_left {
                push_bezpath_contours(&contour.reverse_subpaths(), &mut shape);
            } else {
                push_bezpath_contours(contour, &mut shape);
            }
        }
    }
    shape
}

/// Give every pixel the side of the midpoint its layers say it is on.
///
/// fdsm's own sign pass reads one winding number per pixel, summed over
/// every contour of the field. Issue #167 was that sum cancelling: a
/// fill wound one way under a stroke outline wound the other read as a
/// hole. [`layer_boundaries`] winds the layers alike so the sum is the
/// icon nearly everywhere, and this pass makes it so everywhere — where
/// a contour crosses itself or another, and where a layer's fill rule
/// counts differently from the sum.
fn settle_sign(field: &mut image::Rgba32FImage, layers: &[Layer]) {
    let (width, height) = field.dimensions();
    let mut covered = vec![false; (width * height) as usize];
    for layer in layers {
        let cols =
            (layer.bounds.x0.floor().max(0.0) as u32)..(layer.bounds.x1.ceil() as u32).min(width);
        let rows =
            (layer.bounds.y0.floor().max(0.0) as u32)..(layer.bounds.y1.ceil() as u32).min(height);
        for y in rows {
            let scanline = layer.winding.scanline(y as f64 + 0.5);
            let mut cursor = scanline.cursor();
            for x in cols.clone() {
                if cursor.filled(x as f64 + 0.5 + layer.shift, layer.rule) {
                    covered[(y * width + x) as usize] = true;
                }
            }
        }
    }
    for (px, inside) in field.pixels_mut().zip(covered) {
        let [r, g, b, a] = &mut px.0;
        // A value exactly on the midpoint is on an edge and stays there
        // either way; fdsm's pass has already sided it with its
        // neighbours.
        let median = r.max(*g).min(r.min(*g).max(*b));
        if median != 0.5 && (median > 0.5) != inside {
            (*r, *g, *b) = (1.0 - *r, 1.0 - *g, 1.0 - *b);
        }
        if *a != 0.5 && (*a > 0.5) != inside {
            *a = 1.0 - *a;
        }
    }
}

fn vector_segments_to_kurbo(segments: &[VectorSegment]) -> BezPath {
    let point = |p: [f32; 2]| kurbo::Point::new(p[0] as f64, p[1] as f64);
    let mut path = BezPath::new();
    for seg in segments {
        match *seg {
            VectorSegment::MoveTo(p) => path.move_to(point(p)),
            // Nothing draws before the first `MoveTo`.
            _ if path.elements().is_empty() => {}
            VectorSegment::LineTo(p) => path.line_to(point(p)),
            VectorSegment::QuadTo(c, p) => path.quad_to(point(c), point(p)),
            VectorSegment::CubicTo(c1, c2, p) => path.curve_to(point(c1), point(c2), point(p)),
            VectorSegment::Close => path.close_path(),
        }
    }
    path
}

/// Split a path into its subpaths. One starts at each `MoveTo`, and —
/// as SVG has it — at the start point of a subpath that was closed and
/// then drawn on from. A `MoveTo` nothing follows draws nothing and is
/// dropped.
fn subpaths(path: &BezPath) -> Vec<BezPath> {
    let mut out: Vec<BezPath> = Vec::new();
    let mut start = kurbo::Point::ZERO;
    let mut closed = true;
    for &el in path.elements() {
        match el {
            PathEl::MoveTo(p) => {
                start = p;
                out.push(BezPath::new());
            }
            // Closing what is already closed draws nothing.
            PathEl::ClosePath if closed => continue,
            _ if closed => out.push(BezPath::from_vec(vec![PathEl::MoveTo(start)])),
            _ => {}
        }
        closed = matches!(el, PathEl::ClosePath);
        if let Some(subpath) = out.last_mut() {
            subpath.push(el);
        }
    }
    out.retain(|subpath| subpath.elements().len() > 1);
    out
}

/// The filled outline of one stroked subpath, in view-box units. fdsm
/// only operates on closed contours, so stroke-only icons (lucide's
/// default) need expanding before the MSDF can be generated.
fn stroke_outline(
    subpath: &BezPath,
    stroke_style: &VectorStroke,
    default_stroke_width: f64,
) -> BezPath {
    let width = if matches!(stroke_style.color, VectorColor::CurrentColor) {
        // lucide-style: width comes from the runtime stroke setting.
        default_stroke_width
    } else {
        stroke_style.width as f64
    }
    .max(0.001);
    // Tolerance in source view-box units. 0.05 matches the lyon
    // tessellation tolerance used elsewhere — small enough that the
    // outlined stroke tracks the centre line tightly.
    let tolerance = 0.05;

    // A subpath that goes nowhere (`<line>` with both ends on one
    // point, `M x y Z`) is still drawn by its caps: SVG puts a dot
    // there for round ones and a square for square ones. That is how
    // Lucide draws the dots of `circle-divide`. kurbo strokes it to
    // nothing, so the cap is built here.
    let extent = subpath
        .segments()
        .map(|seg| seg.bounding_box())
        .reduce(|a, b| a.union(b));
    if let Some(PathEl::MoveTo(at)) = subpath.elements().first()
        && extent.is_none_or(|extent| extent.width() == 0.0 && extent.height() == 0.0)
    {
        return match stroke_style.line_cap {
            VectorLineCap::Butt => BezPath::new(),
            VectorLineCap::Round => Circle::new(*at, width / 2.0).to_path(tolerance),
            VectorLineCap::Square => {
                kurbo::Rect::from_center_size(*at, (width, width)).to_path(tolerance)
            }
        };
    }

    let style = Stroke::new(width)
        .with_join(match stroke_style.line_join {
            VectorLineJoin::Miter | VectorLineJoin::MiterClip => kurbo::Join::Miter,
            VectorLineJoin::Round => kurbo::Join::Round,
            VectorLineJoin::Bevel => kurbo::Join::Bevel,
        })
        .with_miter_limit(stroke_style.miter_limit.max(1.0) as f64)
        .with_caps(match stroke_style.line_cap {
            VectorLineCap::Butt => kurbo::Cap::Butt,
            VectorLineCap::Round => kurbo::Cap::Round,
            VectorLineCap::Square => kurbo::Cap::Square,
        });
    stroke(subpath, &style, &StrokeOpts::default(), tolerance)
}

fn push_bezpath_contours(path: &BezPath, shape: &mut Shape<Contour>) {
    let mut start: Option<Point> = None;
    let mut last: Option<Point> = None;
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                close_open_contour(shape, &mut start, &mut last);
                let pt = Point::new(p.x, p.y);
                start = Some(pt);
                last = Some(pt);
                shape.contours.push(Contour::default());
            }
            PathEl::LineTo(p) => {
                let pt = Point::new(p.x, p.y);
                if let (Some(c), Some(prev)) = (shape.contours.last_mut(), last) {
                    c.segments.push(Segment::line(prev, pt));
                }
                last = Some(pt);
            }
            PathEl::QuadTo(c1, p) => {
                let cp1 = Point::new(c1.x, c1.y);
                let pt = Point::new(p.x, p.y);
                if let (Some(c), Some(prev)) = (shape.contours.last_mut(), last) {
                    c.segments.push(Segment::quad(prev, cp1, pt));
                }
                last = Some(pt);
            }
            PathEl::CurveTo(c1, c2, p) => {
                let cp1 = Point::new(c1.x, c1.y);
                let cp2 = Point::new(c2.x, c2.y);
                let pt = Point::new(p.x, p.y);
                if let (Some(c), Some(prev)) = (shape.contours.last_mut(), last) {
                    c.segments.push(Segment::cubic(prev, cp1, cp2, pt));
                }
                last = Some(pt);
            }
            PathEl::ClosePath => {
                if let (Some(c), Some(prev), Some(s)) = (shape.contours.last_mut(), last, start)
                    && (prev - s).norm() > 1e-6
                {
                    c.segments.push(Segment::line(prev, s));
                }
                last = start;
            }
        }
    }
    close_open_contour(shape, &mut start, &mut last);

    // Drop empty contours that never got any segments.
    shape.contours.retain(|c| !c.segments.is_empty());
}

fn close_open_contour(
    shape: &mut Shape<Contour>,
    start: &mut Option<Point>,
    last: &mut Option<Point>,
) {
    if let (Some(c), Some(prev), Some(s)) = (shape.contours.last_mut(), *last, *start)
        && (prev - s).norm() > 1e-6
    {
        c.segments.push(Segment::line(prev, s));
    }
    *start = None;
    *last = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icons::icon_vector_asset;
    use crate::tree::IconName;

    fn build(name: IconName, px_per_unit: f64, spread: f64) -> IconMsdf {
        let asset = icon_vector_asset(name);
        build_icon_msdf(asset, px_per_unit, spread, 2.0, false).unwrap_or_else(|| {
            panic!("icon {name:?} produced no MSDF");
        })
    }

    /// The MSDF's median channel at a bitmap pixel: above 127 inside
    /// the icon, rising with depth.
    fn median_at(m: &IconMsdf, x: usize, y: usize) -> u8 {
        let px = &m.rgba[(y * m.width as usize + x) * 4..];
        px[0].max(px[1]).min(px[0].min(px[1]).max(px[2]))
    }

    #[test]
    fn x_icon_produces_msdf() {
        let m = build(IconName::X, 64.0 / 24.0, 6.0);
        assert_eq!(m.spread, 6.0);
        assert!((m.px_per_unit - (64.0_f32 / 24.0_f32)).abs() < 1e-4);
        assert_eq!(m.rgba.len() as u32, m.width * m.height * 4);
        // 24×24 view box at 64/24 px/unit ≈ 64×64 plus 6 px spread → 76.
        assert!(m.width >= 64 && m.width <= 96, "{}", m.width);
        assert!(m.height >= 64 && m.height <= 96, "{}", m.height);
    }

    #[test]
    fn x_icon_has_inside_pixels_along_diagonal() {
        let m = build(IconName::X, 64.0 / 24.0, 6.0);
        let centre = median_at(&m, m.width as usize / 2, m.height as usize / 2);
        assert!(
            centre > 200,
            "expected centre to be inside the X stroke, got {centre}"
        );
    }

    #[test]
    fn x_icon_corners_are_outside() {
        let m = build(IconName::X, 64.0 / 24.0, 6.0);
        let top_left = median_at(&m, 0, 0);
        assert!(
            top_left < 60,
            "top-left corner should be outside, got {top_left}"
        );
        let bottom_right = median_at(&m, m.width as usize - 1, m.height as usize - 1);
        assert!(
            bottom_right < 60,
            "bottom-right corner should be outside, got {bottom_right}"
        );
    }

    #[test]
    fn check_icon_produces_msdf() {
        let m = build(IconName::Check, 64.0 / 24.0, 6.0);
        assert!(!m.rgba.is_empty());
    }

    #[test]
    fn info_icon_produces_msdf() {
        let m = build(IconName::Info, 64.0 / 24.0, 6.0);
        assert!(!m.rgba.is_empty());
    }

    #[test]
    fn settings_icon_produces_msdf() {
        let m = build(IconName::Settings, 64.0 / 24.0, 6.0);
        assert!(!m.rgba.is_empty());
    }

    /// Whether the painted glyph covers each bitmap pixel centre, taken
    /// from the asset's paths rather than from the layers the builder
    /// derives. A path's fill is its winding number under its own rule,
    /// open subpaths closed as SVG fills close them. Its stroke is every
    /// point within half the width of the centre line, which is the
    /// stroke exactly when caps and joins are round — so that is
    /// asserted, and Lucide's are.
    fn painted(asset: &VectorAsset, m: &IconMsdf, default_stroke_width: f64) -> Vec<bool> {
        use crate::vector::{VectorColor, VectorFillRule};
        use kurbo::{ParamCurveNearest, Shape as _};

        let [vx, vy, ..] = asset.view_box;
        let (w, h) = (m.width as usize, m.height as usize);
        let centre = |x: usize, y: usize| {
            kurbo::Point::new(
                (x as f64 + 0.5 - m.spread as f64) / m.px_per_unit as f64 + vx as f64,
                (y as f64 + 0.5 - m.spread as f64) / m.px_per_unit as f64 + vy as f64,
            )
        };
        let mut inside = vec![false; w * h];
        for path in &asset.paths {
            let authored = vector_segments_to_kurbo(&path.segments);
            if let Some(fill) = path.fill {
                let mut closed = BezPath::new();
                for el in authored.elements() {
                    if matches!(el, PathEl::MoveTo(_)) && !closed.is_empty() {
                        closed.close_path();
                    }
                    closed.push(*el);
                }
                closed.close_path();
                for (i, px) in inside.iter_mut().enumerate() {
                    let winding = closed.winding(centre(i % w, i / w));
                    *px |= match fill.rule {
                        VectorFillRule::NonZero => winding != 0,
                        VectorFillRule::EvenOdd => winding % 2 != 0,
                    };
                }
            }
            if let Some(stroke) = path.stroke {
                assert!(
                    stroke.line_cap == VectorLineCap::Round
                        && stroke.line_join == VectorLineJoin::Round,
                    "the distance reference only describes round strokes"
                );
                let half = if matches!(stroke.color, VectorColor::CurrentColor) {
                    default_stroke_width
                } else {
                    stroke.width as f64
                } / 2.0;
                for seg in authored.segments() {
                    let reach = seg.bounding_box().inflate(half, half);
                    for (i, px) in inside.iter_mut().enumerate() {
                        let p = centre(i % w, i / w);
                        *px |= reach.contains(p) && seg.nearest(p, 1e-6).distance_sq <= half * half;
                    }
                }
            }
        }
        inside
    }

    /// Bitmap pixels whose inside/outside (MSDF median against the
    /// midpoint) disagrees with [`painted`]. Only pixels whose eight
    /// neighbours are painted the same way count: on an edge the median
    /// sits at the midpoint and either answer is right.
    fn pixels_off(asset: &VectorAsset, stroke_width: f64) -> usize {
        let m =
            build_icon_msdf(asset, 64.0 / 24.0, 6.0, stroke_width, false).expect("icon rasterises");
        let (w, h) = (m.width as usize, m.height as usize);
        let truth = painted(asset, &m, stroke_width);
        let mut off = 0;
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let here = truth[y * w + x];
                let settled =
                    (y - 1..=y + 1).all(|ny| (x - 1..=x + 1).all(|nx| truth[ny * w + nx] == here));
                if settled && (median_at(&m, x, y) > 127) != here {
                    off += 1;
                }
            }
        }
        off
    }

    /// Issue #167: `icon(..).filled()` drew a ring in the background
    /// colour on every icon whose path winds counter-clockwise. The fill
    /// contour and the stroke outline went into one shape under one
    /// non-zero rule, the stroke's inner half wound against the fill
    /// there, and the two cancelled. The first four names are the ones
    /// the issue saw hollow; the rest wind the other way and were solid.
    #[test]
    fn a_filled_icon_is_solid_whichever_way_its_path_winds() {
        use crate::icons::icon_vector_asset_filled;
        for name in [
            IconName::Zap,
            IconName::ArrowBigLeft,
            IconName::ArrowBigUp,
            IconName::Apple,
            IconName::Star,
            IconName::Heart,
            IconName::Bookmark,
            IconName::ArrowBigRight,
            IconName::ArrowBigDown,
        ] {
            let off = pixels_off(icon_vector_asset_filled(name), 2.0);
            assert_eq!(off, 0, "{}: {off} pixels on the wrong side", name.name());
        }
    }

    /// A fill-only asset over Lucide's 24-unit box: one path whose
    /// subpaths are the given closed polygons.
    fn filled(rule: crate::vector::VectorFillRule, polygons: &[Vec<[f32; 2]>]) -> VectorAsset {
        use crate::vector::{VectorFill, VectorPath};
        let mut segments = Vec::new();
        for corners in polygons {
            segments.push(VectorSegment::MoveTo(corners[0]));
            segments.extend(corners[1..].iter().map(|c| VectorSegment::LineTo(*c)));
            segments.push(VectorSegment::Close);
        }
        let path = VectorPath {
            segments,
            fill: Some(VectorFill {
                color: VectorColor::CurrentColor,
                opacity: 1.0,
                rule,
            }),
            stroke: None,
            clip: None,
        };
        VectorAsset::from_paths([0.0, 0.0, 24.0, 24.0], vec![path])
    }

    /// An axis-aligned square for [`filled`], wound either way.
    fn square(min: f32, max: f32, clockwise: bool) -> Vec<[f32; 2]> {
        let mut corners = vec![[min, min], [max, min], [max, max], [min, max]];
        if !clockwise {
            corners.reverse();
        }
        corners
    }

    /// The bitmap pixel holding a view-box point, at the density every
    /// test here builds at.
    fn pixel(x: f64, y: f64) -> (usize, usize) {
        let at = |v: f64| (v * 64.0 / 24.0 + 6.0) as usize;
        (at(x), at(y))
    }

    /// A path's `fill-rule` decides its own fill. The builder used to
    /// sign every icon by the non-zero rule, so a square nested in
    /// another the same way round could not be a hole. Under non-zero
    /// it is no edge at all, and nothing is measured to it: just inside
    /// it the field is as deep as the outer square makes it.
    #[test]
    fn a_fill_follows_its_own_rule() {
        use crate::vector::VectorFillRule;
        let nested = [square(4.0, 20.0, true), square(9.0, 15.0, true)];
        let (cx, cy) = pixel(12.0, 12.0);
        let (ix, iy) = pixel(9.3, 12.0);
        for (rule, hole) in [
            (VectorFillRule::EvenOdd, true),
            (VectorFillRule::NonZero, false),
        ] {
            let asset = filled(rule, &nested);
            let m = build_icon_msdf(&asset, 64.0 / 24.0, 6.0, 2.0, false).unwrap();
            assert_eq!(median_at(&m, cx, cy) < 128, hole, "{rule:?} at the centre");
            assert_eq!(
                median_at(&m, ix, iy) < 200,
                hole,
                "{rule:?}: the inner square is an edge only where it bounds a hole"
            );
            assert_eq!(pixels_off(&asset, 2.0), 0, "{rule:?}");
        }
    }

    /// A subpath is left out of the field only when its fill's edge
    /// runs along none of it. Two squares that overlap each have a
    /// stretch inside the other, and each still carries part of the
    /// edge: asking at one point of a subpath would drop whichever
    /// had that point buried, and its exposed side would have no edge
    /// to measure to.
    #[test]
    fn overlapping_subpaths_keep_the_edge_they_share_out() {
        use crate::vector::VectorFillRule;
        for second_clockwise in [true, false] {
            let asset = filled(
                VectorFillRule::NonZero,
                &[
                    square(4.0, 14.0, true),
                    square(10.0, 20.0, second_clockwise),
                ],
            );
            let m = build_icon_msdf(&asset, 64.0 / 24.0, 6.0, 2.0, false).unwrap();
            // Wound against each other the overlap is a hole, and
            // either way both squares' outer sides are edges: just
            // inside one the field reads shallow, not solid.
            for (x, y) in [pixel(4.3, 7.0), pixel(19.7, 17.0), pixel(7.0, 4.3)] {
                let near_edge = median_at(&m, x, y);
                assert!(
                    (128..200).contains(&near_edge),
                    "second square clockwise={second_clockwise}: {near_edge} at ({x}, {y})"
                );
            }
            assert_eq!(pixels_off(&asset, 2.0), 0, "clockwise={second_clockwise}");
        }
    }

    /// The same, down to a tip. A diamond over a square shows only its
    /// four corners: each of its sides is inside the square for the
    /// middle seven ninths of its length, and looked at in three places
    /// it is buried in all three. The corners are still the icon's
    /// edge, and the pixel at the top one sits on it — neither deep
    /// inside, as it would be measured to the square alone, nor far
    /// out.
    #[test]
    fn a_subpath_that_shows_only_at_its_tips_keeps_its_edge() {
        use crate::vector::VectorFillRule;
        let diamond = vec![[12.0, 3.0], [21.0, 12.0], [12.0, 21.0], [3.0, 12.0]];
        let asset = filled(VectorFillRule::NonZero, &[square(4.0, 20.0, true), diamond]);
        let m = build_icon_msdf(&asset, 64.0 / 24.0, 6.0, 2.0, false).unwrap();
        let (x, y) = pixel(12.1, 3.2);
        let tip = median_at(&m, x, y);
        assert!((100..160).contains(&tip), "the top tip reads {tip}");
        assert_eq!(pixels_off(&asset, 2.0), 0);
    }

    /// A path may reach left of its bitmap — more than the spread left
    /// of the view box. fdsm sorts a scanline's crossings by the bit
    /// pattern of their x, which puts a negative one last, and every
    /// row the shape crossed there was signed as if it began at the
    /// bitmap's edge: outside.
    #[test]
    fn a_shape_reaching_left_of_the_bitmap_is_signed_like_any_other() {
        use crate::vector::VectorFillRule;
        let asset = filled(VectorFillRule::NonZero, &[square(-6.0, 10.0, true)]);
        let m = build_icon_msdf(&asset, 64.0 / 24.0, 6.0, 2.0, false).unwrap();
        let (x, y) = pixel(5.0, 5.0);
        let inside = median_at(&m, x, y);
        assert!(inside > 200, "well inside the square reads {inside}");
        assert_eq!(pixels_off(&asset, 2.0), 0);
    }

    /// A line a fill closes back on itself encloses nothing, and is not
    /// measured to: `minus` filled is its stroke, solid across, where
    /// the degenerate contour used to run a seam down the middle.
    #[test]
    fn a_fill_that_encloses_nothing_leaves_no_seam() {
        use crate::icons::icon_vector_asset_filled;
        let asset = icon_vector_asset_filled(IconName::Minus);
        let m = build_icon_msdf(asset, 64.0 / 24.0, 6.0, 2.0, false).unwrap();
        let (x, y) = pixel(12.0, 12.0);
        let middle = median_at(&m, x, y);
        assert!(middle > 200, "the stroke's centre line reads {middle}");
    }

    /// The contours fdsm is handed are wound alike, so its own winding
    /// number, summed over all of them, is the icon — with nothing left
    /// for the last sign pass to put right on an outline icon. Each of
    /// these has a rounded corner as tight as its stroke is wide, whose
    /// inside kurbo outlines as curves of next to no length; counted one
    /// vote a segment they outnumbered the four sides of the shape, the
    /// inner outline was wound against the outer, and the hole read as
    /// painted.
    #[test]
    fn the_contours_fdsm_is_handed_add_up_to_the_icon() {
        use crate::icons::icon_vector_asset_filled;
        let outline = [
            IconName::LayoutPanelLeft,
            IconName::ToyBrick,
            IconName::Usb,
            IconName::X,
        ];
        // Issue #167's own case, before the last sign pass has had a
        // say: a fill and the stroke over it, wound alike.
        let filled = [
            IconName::Zap,
            IconName::ArrowBigLeft,
            IconName::ArrowBigUp,
            IconName::Star,
            IconName::Bookmark,
        ];
        let assets = outline
            .map(|name| (name, icon_vector_asset(name)))
            .into_iter()
            .chain(filled.map(|name| (name, icon_vector_asset_filled(name))));
        for (name, asset) in assets {
            let scale = 64.0 / 24.0;
            let layers = paint_layers(asset, 2.0, Affine::new([scale, 0.0, 0.0, scale, 6.0, 6.0]));
            let summed = layer_boundaries(&layers).prepare();
            let mut wrong = 0;
            for y in 0..76 {
                let scanline = summed.scanline(y as f64 + 0.5);
                let mut cursor = scanline.cursor();
                for x in 0..76 {
                    let centre = kurbo::Point::new(x as f64 + 0.5, y as f64 + 0.5);
                    let painted = layers.iter().any(|layer| layer.covers(centre));
                    if cursor.filled(centre.x, FillRule::Nonzero) != painted {
                        wrong += 1;
                    }
                }
            }
            assert_eq!(wrong, 0, "{}: {wrong} pixels", name.name());
        }
    }

    /// A subpath with no length is drawn by its caps. Lucide draws the
    /// two dots of `circle-divide` as `<line>`s whose ends coincide,
    /// which kurbo strokes to nothing: the icon was a circled minus.
    #[test]
    fn a_subpath_with_no_length_is_a_dot() {
        let asset = icon_vector_asset(IconName::CircleDivide);
        let m = build_icon_msdf(asset, 64.0 / 24.0, 6.0, 2.0, false).unwrap();
        for (x, y) in [pixel(12.0, 8.0), pixel(12.0, 16.0)] {
            let dot = median_at(&m, x, y);
            assert!(dot > 127, "no dot at ({x}, {y}): {dot}");
        }
        assert_eq!(pixels_off(asset, 2.0), 0);
    }

    /// The whole built-in set, outline and filled, against [`painted`].
    /// A few minutes unoptimised, so not part of the default run:
    /// `cargo test -p damascene-core --lib every_builtin_icon_matches -- --ignored`.
    #[test]
    #[ignore = "sweeps all 1,890 icons twice; run by name when the builder changes"]
    fn every_builtin_icon_matches_what_its_markup_paints() {
        use crate::icons::{all_icon_names, icon_vector_asset_filled};
        let mut wrong = Vec::new();
        for name in all_icon_names() {
            for (style, asset) in [
                ("outline", icon_vector_asset(*name)),
                ("filled", icon_vector_asset_filled(*name)),
            ] {
                let off = pixels_off(asset, 2.0);
                if off > 0 {
                    wrong.push(format!("{} {style}: {off}", name.name()));
                }
            }
        }
        let outline = wrong.iter().filter(|w| w.contains(" outline: ")).count();
        assert!(
            wrong.is_empty(),
            "{} icons off ({outline} outline, {} filled): {wrong:?}",
            wrong.len(),
            wrong.len() - outline
        );
    }
}
