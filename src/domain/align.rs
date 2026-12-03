//! Alignment of the visual photo with the thermal image.
//!
//! The camera stores one picture-in-picture geometry, calibrated for a
//! nominal subject distance. Closer or further subjects appear shifted
//! (parallax), so the stored geometry is corrected by an [`Adjust`]: a shift
//! and a scale, found automatically by [`fit`] and fine-tuned by the user.
//!
//! Images here are luminance on a 0–255 scale.

use image::{ImageBuffer, Luma, imageops};
use libblackbody::{PipGeometry, PipRect};

pub type LumaF = ImageBuffer<Luma<f32>, Vec<f32>>;

/// A correction to the stored geometry. The shift moves the photo relative
/// to the thermal image, in thermal pixels (positive: the photo content moves
/// right/down on the thermal image); the scale resizes the photo's footprint
/// about its centre (1 = as stored).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Adjust {
    pub dx: f64,
    pub dy: f64,
    pub scale: f64,
}

impl Default for Adjust {
    fn default() -> Self {
        Adjust { dx: 0.0, dy: 0.0, scale: 1.0 }
    }
}

impl Adjust {
    /// The combined correction: `self` followed by a further shift.
    pub fn shifted(self, dx: f64, dy: f64) -> Adjust {
        Adjust { dx: self.dx + dx, dy: self.dy + dy, ..self }
    }

    /// The stored geometry with this correction applied.
    pub fn apply(&self, geometry: &PipGeometry) -> PipGeometry {
        let (src, dst) = (geometry.source, geometry.destination);
        if src.width == 0 || src.height == 0 {
            return *geometry;
        }
        // Visual pixels per thermal pixel.
        let rx = f64::from(dst.width) / f64::from(src.width);
        let ry = f64::from(dst.height) / f64::from(src.height);
        let width = (f64::from(dst.width) * self.scale).round().max(1.0);
        let height = (f64::from(dst.height) * self.scale).round().max(1.0);
        // Moving the photo content right means each thermal pixel lands
        // further left on the photo.
        let cx = dst.x as f64 + f64::from(dst.width) / 2.0 - self.dx * rx;
        let cy = dst.y as f64 + f64::from(dst.height) / 2.0 - self.dy * ry;
        PipGeometry {
            source: src,
            destination: PipRect {
                x: (cx - width / 2.0).round() as i64,
                y: (cy - height / 2.0).round() as i64,
                width: width as u32,
                height: height as u32,
            },
        }
    }
}

/// Result of [`fit`]: the best correction and how well it and the stored
/// geometry match (edge direction agreement, 0 to 1).
#[derive(Clone, Copy, Debug)]
pub struct Fit {
    pub adjust: Adjust,
    pub score: f64,
    pub stored_score: f64,
}

impl Fit {
    /// Whether the fit is clearly better than the stored geometry. At normal
    /// distances the stored geometry is more precise than any fit from edges
    /// (on Edge Pro test shots it matched the camera's own MSX alignment to
    /// within 2 thermal pixels; fits scored at most 13 % better and landed up
    /// to 10 px away), so only a large improvement, as from real parallax on
    /// a close subject, replaces it.
    pub fn is_convincing(&self) -> bool {
        self.score >= MIN_SCORE && self.score >= MIN_RATIO * self.stored_score
    }
}

/// Below this score a fit is not trusted (scenes with little structure).
const MIN_SCORE: f64 = 0.05;
/// A fit must score this many times the stored geometry to replace it.
const MIN_RATIO: f64 = 1.3;
/// Widths of the working grids: a coarse search over the whole range, then
/// a refinement at the finer one.
const COARSE_WIDTH: f64 = 160.0;
const FINE_WIDTH: f64 = 320.0;
/// Search range for the shift, as a fraction of the thermal area's width.
const SHIFT_RANGE: f64 = 0.2;
/// Search range for the scale.
const SCALE_RANGE: (f64, f64) = (0.9, 1.1);
/// Score penalty at the edge of the shift range, growing quadratically from
/// zero at the stored position: big parallax is rarer than small, and on
/// ambiguous scenes this keeps the fit near the camera's own calibration.
const SHIFT_PENALTY: f64 = 0.05;
/// Upper bound on the photo's working grid, in pixels. Normal files need a
/// few hundred thousand; geometry with a tiny destination (corrupt or
/// unusual files) would otherwise blow the photo up without limit.
const MAX_GRID_PIXELS: f64 = 4.0e6;

/// Find the correction that best lines up `reference`, an image covering
/// exactly the geometry's thermal source area (for example the thermal data
/// itself), with `photo`, the visual image. Compares edge directions, which
/// match across the thermal/visual difference even where contrast doesn't.
///
/// Gives up (returns `None`) as soon as `cancelled` returns true; it is
/// checked between steps of the search, so a fit for a file that is no
/// longer shown stops within a few milliseconds.
pub fn fit(
    reference: &LumaF,
    photo: &LumaF,
    geometry: &PipGeometry,
    cancelled: impl Fn() -> bool,
) -> Option<Fit> {
    let (src, dst) = (geometry.source, geometry.destination);
    if [src.width, src.height, dst.width, dst.height].contains(&0) {
        return None;
    }
    if cancelled() {
        return None;
    }
    let coarse = Level::new(reference, photo, geometry, COARSE_WIDTH)?;
    if cancelled() {
        return None;
    }
    let fine = Level::new(reference, photo, geometry, FINE_WIDTH)?;

    // Coarse: the whole range. Shifts are in coarse working pixels.
    let range = (SHIFT_RANGE * COARSE_WIDTH).round();
    let mut best = (f64::MIN, 0.0, 0.0, 1.0);
    for s in steps(SCALE_RANGE.0, SCALE_RANGE.1, 0.02) {
        if cancelled() {
            return None;
        }
        for oy in steps(-range, range, 2.0) {
            for ox in steps(-range, range, 2.0) {
                let r = coarse.score(ox, oy, s) - penalty(ox, oy, range);
                if r > best.0 {
                    best = (r, ox, oy, s);
                }
            }
        }
    }

    // Fine: around the coarse optimum, in fine working pixels.
    let k = FINE_WIDTH / COARSE_WIDTH;
    let (bx, by, bs) = (best.1 * k, best.2 * k, best.3);
    let fine_range = range * k;
    let mut best = (f64::MIN, bx, by, bs);
    for s in steps(bs - 0.02, bs + 0.02, 0.005) {
        if cancelled() {
            return None;
        }
        for oy in steps(by - 3.0, by + 3.0, 1.0) {
            for ox in steps(bx - 3.0, bx + 3.0, 1.0) {
                let r = fine.score(ox, oy, s) - penalty(ox, oy, fine_range);
                if r > best.0 {
                    best = (r, ox, oy, s);
                }
            }
        }
    }
    let (_, ox, oy, s) = best;
    Some(Fit {
        adjust: Adjust { dx: ox / fine.f, dy: oy / fine.f, scale: s },
        score: fine.score(ox, oy, s),
        stored_score: fine.score(0.0, 0.0, 1.0),
    })
}

fn penalty(ox: f64, oy: f64, range: f64) -> f64 {
    SHIFT_PENALTY * (ox * ox + oy * oy) / (range * range)
}

/// The reference and photo prepared for scoring at one working resolution.
struct Level {
    reference: Directions,
    photo: Directions,
    /// Working pixels per thermal pixel.
    f: f64,
    /// Centre of the stored destination on the working-scale photo.
    centre: (f64, f64),
}

impl Level {
    /// `None` if either working grid would exceed `MAX_GRID_PIXELS`.
    fn new(reference: &LumaF, photo: &LumaF, geometry: &PipGeometry, width: f64) -> Option<Level> {
        let (src, dst) = (geometry.source, geometry.destination);
        // Working grid: the source area at about `width` pixels wide.
        let f = width / f64::from(src.width);
        let (rw, rh) = (width.round(), (f64::from(src.height) * f).round().max(8.0));
        // Photo at the working scale: p working pixels per visual pixel.
        let p = f / (f64::from(dst.width) / f64::from(src.width));
        let pw = (f64::from(photo.width()) * p).round().max(1.0);
        let ph = (f64::from(photo.height()) * p).round().max(1.0);
        // Check the sizes actually allocated, before allocating either.
        if rw * rh > MAX_GRID_PIXELS || pw * ph > MAX_GRID_PIXELS {
            return None;
        }
        let reference = Directions::of(&resize(reference, rw as u32, rh as u32));
        let photo = Directions::of(&resize(photo, pw as u32, ph as u32));
        let centre = (
            (dst.x as f64 + f64::from(dst.width) / 2.0) * p,
            (dst.y as f64 + f64::from(dst.height) / 2.0) * p,
        );
        Some(Level { reference, photo, f, centre })
    }

    /// How well the edge directions agree with the photo shifted by (ox, oy)
    /// working pixels and scaled by `s`: the mean squared cosine between
    /// them, 0 (unrelated) to 1. Squaring ignores the sign, since an edge
    /// that is darker-to-lighter in the photo may be colder-to-warmer or the
    /// reverse. Sampled on every other pixel; very low when too little of the
    /// thermal area lands on the photo.
    fn score(&self, ox: f64, oy: f64, s: f64) -> f64 {
        let (a, b) = (&self.reference, &self.photo);
        let (half_w, half_h) = (a.width as f64 / 2.0, a.height as f64 / 2.0);
        let (mut sum, mut n, mut total) = (0.0, 0usize, 0usize);
        for v in (0..a.height).step_by(2) {
            for u in (0..a.width).step_by(2) {
                total += 1;
                let x = self.centre.0 + (u as f64 - half_w) * s - ox;
                let y = self.centre.1 + (v as f64 - half_h) * s - oy;
                if x < 0.0 || y < 0.0 || x >= b.width as f64 || y >= b.height as f64 {
                    continue;
                }
                let (ax, ay) = a.at(u, v);
                let (bx, by) = b.at(x as usize, y as usize);
                let dot = f64::from(ax * bx + ay * by);
                sum += dot * dot;
                n += 1;
            }
        }
        if (n as f64) < 0.6 * total as f64 {
            return -1.0;
        }
        sum / n as f64
    }
}

/// Edge directions of an image: the gradient at each pixel, normalised so
/// strong edges have length near 1 and flat areas near 0 (a normalised
/// gradient field). The noise floor is the image's mean gradient strength.
struct Directions {
    width: usize,
    height: usize,
    field: Vec<(f32, f32)>,
}

impl Directions {
    fn of(img: &LumaF) -> Directions {
        let img = blur3(img);
        let (w, h) = (img.width() as i64, img.height() as i64);
        let at =
            |x: i64, y: i64| img.get_pixel(x.clamp(0, w - 1) as u32, y.clamp(0, h - 1) as u32).0[0];
        let gradients: Vec<(f32, f32)> = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| (at(x + 1, y) - at(x - 1, y), at(x, y + 1) - at(x, y - 1)))
            .collect();
        let mean = gradients.iter().map(|(gx, gy)| gx.hypot(*gy)).sum::<f32>()
            / gradients.len().max(1) as f32;
        let eps2 = mean.max(1e-3).powi(2);
        let field = gradients
            .into_iter()
            .map(|(gx, gy)| {
                let norm = (gx * gx + gy * gy + eps2).sqrt();
                (gx / norm, gy / norm)
            })
            .collect();
        Directions { width: w as usize, height: h as usize, field }
    }

    fn at(&self, x: usize, y: usize) -> (f32, f32) {
        self.field[y * self.width + x]
    }
}

/// Thermal data as an image for [`fit`]: the geometry's source area,
/// stretched between the 1st and 99th percentile so a few hot or cold
/// outliers don't flatten the rest.
pub fn thermal_reference(kelvin: &[f32], width: usize, geometry: &PipGeometry) -> Option<LumaF> {
    let src = geometry.source;
    let height = kelvin.len().checked_div(width)?;
    let (x0, y0) = (usize::try_from(src.x).ok()?, usize::try_from(src.y).ok()?);
    let (w, h) = (src.width as usize, src.height as usize);
    if w == 0 || h == 0 || x0 + w > width || y0 + h > height {
        return None;
    }
    let mut sorted: Vec<f32> = (y0..y0 + h)
        .flat_map(|y| kelvin[y * width + x0..y * width + x0 + w].iter().copied())
        .filter(|v| v.is_finite())
        .collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f32::total_cmp);
    let lo = sorted[sorted.len() / 100];
    let hi = sorted[sorted.len() * 99 / 100];
    let span = (hi - lo).max(f32::EPSILON);
    Some(LumaF::from_fn(w as u32, h as u32, |x, y| {
        let v = kelvin[(y0 + y as usize) * width + x0 + x as usize];
        Luma([((v - lo) / span).clamp(0.0, 1.0) * 255.0])
    }))
}

/// Luminance (Rec. 601) of the visual photo, as an image for [`fit`].
pub fn photo_luma(visual: &imgref::ImgVec<rgb::RGB8>) -> LumaF {
    let (w, h) = (visual.width(), visual.height());
    LumaF::from_fn(w as u32, h as u32, |x, y| {
        let p = visual[(x as usize, y as usize)];
        Luma([0.299 * f32::from(p.r) + 0.587 * f32::from(p.g) + 0.114 * f32::from(p.b)])
    })
}

/// Resize a 0–255 image. `imageops::resize` clamps f32 pixels to 0–1, so
/// scale down around it.
fn resize(img: &LumaF, width: u32, height: u32) -> LumaF {
    let unit =
        LumaF::from_fn(img.width(), img.height(), |x, y| Luma([img.get_pixel(x, y).0[0] / 255.0]));
    let mut out = imageops::resize(&unit, width, height, imageops::FilterType::Triangle);
    out.pixels_mut().for_each(|p| p.0[0] *= 255.0);
    out
}

/// 3×3 binomial blur with replicated borders.
fn blur3(img: &LumaF) -> LumaF {
    let (w, h) = (i64::from(img.width()), i64::from(img.height()));
    let at =
        |x: i64, y: i64| img.get_pixel(x.clamp(0, w - 1) as u32, y.clamp(0, h - 1) as u32).0[0];
    LumaF::from_fn(img.width(), img.height(), |x, y| {
        let (x, y) = (i64::from(x), i64::from(y));
        let mut sum = 0.0;
        for (dy, ky) in [(-1, 1.0), (0, 2.0), (1, 1.0)] {
            for (dx, kx) in [(-1, 1.0), (0, 2.0), (1, 1.0)] {
                sum += kx * ky * at(x + dx, y + dy);
            }
        }
        Luma([sum / 16.0])
    })
}

/// `from..=to` in steps of `step`, robust to float rounding.
fn steps(from: f64, to: f64, step: f64) -> impl Iterator<Item = f64> {
    let n = ((to - from) / step + 1e-9).floor() as i64;
    (0..=n.max(0)).map(move |i| from + i as f64 * step)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i64, y: i64, width: u32, height: u32) -> PipRect {
        PipRect { x, y, width, height }
    }

    /// A non-repeating test scene: overlapping rectangles at pseudo-random
    /// positions (a repeating pattern would let the search lock onto the
    /// wrong period).
    fn scene(w: u32, h: u32) -> LumaF {
        let mut seed = 12345u64;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) % u64::from(n)) as i64
        };
        let rects: Vec<_> =
            (0..25).map(|_| (next(w), next(h), 8 + next(40), 8 + next(30))).collect();
        LumaF::from_fn(w, h, |x, y| {
            let (x, y) = (i64::from(x), i64::from(y));
            let hits = rects
                .iter()
                .filter(|&&(rx, ry, rw, rh)| x >= rx && x < rx + rw && y >= ry && y < ry + rh)
                .count();
            Luma([40.0 + 50.0 * hits.min(4) as f32])
        })
    }

    #[test]
    fn identity_adjust_keeps_geometry() {
        let g = PipGeometry { source: rect(0, 0, 100, 80), destination: rect(10, 20, 300, 240) };
        assert_eq!(Adjust::default().apply(&g), g);
    }

    #[test]
    fn adjust_moves_and_scales_destination() {
        let g = PipGeometry { source: rect(0, 0, 100, 80), destination: rect(10, 20, 300, 240) };
        // Photo moves right by 2 thermal px = 6 visual px: destination moves left.
        let moved = Adjust { dx: 2.0, dy: 0.0, scale: 1.0 }.apply(&g);
        assert_eq!(moved.destination, rect(4, 20, 300, 240));
        // Scale about the centre (160, 140).
        let scaled = Adjust { dx: 0.0, dy: 0.0, scale: 1.1 }.apply(&g);
        assert_eq!(scaled.destination, rect(-5, 8, 330, 264));
    }

    #[test]
    fn finds_a_known_shift() {
        // Photo at 2× the thermal resolution. Its content sits 14 visual px
        // right of and 10 px above where the stored geometry puts it: thermal
        // pixel t shows at visual 2t + (14, -10).
        let geometry =
            PipGeometry { source: rect(0, 0, 200, 150), destination: rect(0, 0, 400, 300) };
        let reference = scene(200, 150);
        let photo = LumaF::from_fn(400, 300, |x, y| {
            let (sx, sy) = (i64::from(x) - 14, i64::from(y) + 10);
            let (tx, ty) = (sx.div_euclid(2).clamp(0, 199), sy.div_euclid(2).clamp(0, 149));
            *reference.get_pixel(tx as u32, ty as u32)
        });
        let fit = fit(&reference, &photo, &geometry, || false).unwrap();
        assert!(fit.is_convincing(), "{fit:?}");
        assert!((fit.adjust.scale - 1.0).abs() <= 0.02, "{fit:?}");
        // The corrected destination starts at (14, -10).
        let aligned = fit.adjust.apply(&geometry);
        assert!((aligned.destination.x - 14).abs() <= 2, "{aligned:?}");
        assert!((aligned.destination.y + 10).abs() <= 2, "{aligned:?}");
    }

    /// A destination far narrower than the photo would need a huge working
    /// grid; the fit must refuse instead of allocating it.
    #[test]
    fn tiny_destination_is_refused() {
        let geometry = PipGeometry { source: rect(0, 0, 100, 80), destination: rect(0, 0, 1, 1) };
        let reference = scene(100, 80);
        let photo = LumaF::from_pixel(2000, 1500, Luma([100.0]));
        assert!(fit(&reference, &photo, &geometry, || false).is_none());
    }

    /// A one-column source would make the reference grid huge.
    #[test]
    fn thin_source_is_refused() {
        let geometry =
            PipGeometry { source: rect(0, 0, 1, 480), destination: rect(0, 0, 400, 300) };
        let reference = LumaF::from_pixel(1, 480, Luma([100.0]));
        let photo = LumaF::from_pixel(400, 300, Luma([100.0]));
        assert!(fit(&reference, &photo, &geometry, || false).is_none());
    }

    #[test]
    fn cancelled_fit_returns_none() {
        let geometry =
            PipGeometry { source: rect(0, 0, 200, 150), destination: rect(0, 0, 400, 300) };
        let reference = scene(200, 150);
        let photo = LumaF::from_pixel(400, 300, Luma([100.0]));
        assert!(fit(&reference, &photo, &geometry, || true).is_none());
    }

    #[test]
    fn featureless_scene_is_not_convincing() {
        let geometry =
            PipGeometry { source: rect(0, 0, 100, 80), destination: rect(0, 0, 200, 160) };
        let flat = LumaF::from_pixel(100, 80, Luma([100.0]));
        let photo = LumaF::from_pixel(200, 160, Luma([100.0]));
        assert!(fit(&flat, &photo, &geometry, || false).is_none_or(|f| !f.is_convincing()));
    }

    /// The E5 sample is a close-up: the plants are nearer than the camera's
    /// calibration distance, so the photo sits about 10 thermal px too high
    /// (found by hand: 42 visual px, scale ~1.05). The fit must find and
    /// accept that.
    #[test]
    fn corrects_parallax_on_close_up_sample() {
        use libblackbody::{Thermogram, ThermogramTrait};
        use uom::si::thermodynamic_temperature::kelvin;
        let path =
            concat!(env!("CARGO_MANIFEST_DIR"), "/libblackbody/thermograms/flir_e5_2-pip.jpg");
        let t = Thermogram::from_file(std::path::Path::new(path)).unwrap();
        let geometry = t.pip_geometry().unwrap();
        let thermal = t.thermal();
        let k: Vec<f32> = thermal.pixels().map(|v| v.get::<kelvin>()).collect();
        let reference = thermal_reference(&k, thermal.width(), &geometry).unwrap();
        let fit = fit(&reference, &photo_luma(&t.visual().unwrap()), &geometry, || false).unwrap();
        assert!(fit.is_convincing(), "{fit:?}");
        assert!(fit.adjust.dx.abs() <= 2.0, "{fit:?}");
        assert!((fit.adjust.dy + 10.0).abs() <= 2.0, "{fit:?}");
    }

    #[test]
    fn thermal_reference_crops_and_stretches() {
        let width = 4;
        let kelvin: Vec<f32> = (0..16).map(|i| 280.0 + i as f32).collect();
        let g = PipGeometry { source: rect(1, 1, 2, 2), destination: rect(0, 0, 4, 4) };
        let r = thermal_reference(&kelvin, width, &g).unwrap();
        assert_eq!((r.width(), r.height()), (2, 2));
        assert_eq!(r.get_pixel(0, 0).0[0], 0.0); // coldest in the crop
        assert_eq!(r.get_pixel(1, 1).0[0], 255.0); // hottest
    }
}
