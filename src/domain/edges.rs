//! Edge overlay: fine detail from the visual light photo blended onto the
//! thermal render, so outlines and text in the scene stay readable on the
//! thermal image.
//!
//! The detail is a high-pass of the photo's luminance (luminance minus a
//! blurred copy), added to every colour channel of the thermal render. Flat
//! areas are left untouched; edges get a light/dark rim. The photo is lined up
//! with the thermal image through the file's picture-in-picture geometry.

use image::{ImageBuffer, Luma, Rgb, RgbImage, imageops};
use imgref::{Img, ImgVec};
use libblackbody::PipGeometry;
use rgb::{ComponentBytes, FromSlice, RGB8};

type LumaF = ImageBuffer<Luma<f32>, Vec<f32>>;

/// Detail added per unit of opacity: a luminance step in the photo is
/// amplified this much on the thermal render.
const GAIN: f32 = 12.0;
/// Blur radius of the high-pass, in output pixels: smaller keeps only the
/// finest detail, larger also brings in broad shading.
const SIGMA: f32 = 1.5;
/// Cap on the thermal upscale, bounding memory and render time.
const MAX_UPSCALE: u32 = 4;
/// Cap on the rescaled photo, relative to the output. Normal files need
/// under 3× (the photo covers more than the thermal image).
const MAX_PHOTO_FACTOR: f64 = 16.0;

/// Output pixels per thermal pixel when edges are drawn on the thermal render:
/// roughly the photo's resolution over the thermal area, so the edges keep
/// their detail instead of being reduced to the thermal sensor's grid.
pub fn upscale_factor(geometry: &PipGeometry) -> u32 {
    if geometry.source.width == 0 {
        return 1;
    }
    let ratio = f64::from(geometry.destination.width) / f64::from(geometry.source.width);
    (ratio.round() as u32).clamp(1, MAX_UPSCALE)
}

/// Thermal mode: the thermal render, upscaled by `upscale_factor`, with the
/// photo's edges blended in at `opacity` (0–1). Every part of the thermal
/// image that the photo covers gets edges, not just the inset the camera
/// shows: the geometry's mapping extends linearly beyond it. `None` if the
/// geometry is invalid.
pub fn thermal_with_edges(
    render: &ImgVec<RGB8>,
    visual: &ImgVec<RGB8>,
    geometry: &PipGeometry,
    opacity: f32,
) -> Option<ImgVec<RGB8>> {
    let (src, dst) = (geometry.source, geometry.destination);
    if src.width == 0 || src.height == 0 || dst.width == 0 || dst.height == 0 {
        return None;
    }
    let k = upscale_factor(geometry);
    let (out_w, out_h) = (render.width() as u32 * k, render.height() as u32 * k);
    let base =
        imageops::resize(&to_rgb_image(render)?, out_w, out_h, imageops::FilterType::Triangle);

    // Scale the photo so one thermal pixel spans k photo pixels; the
    // mapping to the output grid is then a pure translation.
    let sx = f64::from(dst.width) / f64::from(src.width);
    let sy = f64::from(dst.height) / f64::from(src.height);
    let (kf, k_x, k_y) = (f64::from(k), f64::from(k) / sx, f64::from(k) / sy);
    // The photo at that scale. A tiny destination (corrupt or unusual
    // geometry) would make it huge: refuse rather than allocate it.
    // Checked on the rounded, at-least-one-pixel sizes that are allocated.
    let vis_wf = (visual.width() as f64 * k_x).round().max(1.0);
    let vis_hf = (visual.height() as f64 * k_y).round().max(1.0);
    if vis_wf * vis_hf > MAX_PHOTO_FACTOR * f64::from(out_w) * f64::from(out_h) {
        return None;
    }
    let (vis_w, vis_h) = (vis_wf as u32, vis_hf as u32);
    let photo = luma(&imageops::resize(
        &to_rgb_image(visual)?,
        vis_w,
        vis_h,
        imageops::FilterType::Triangle,
    ));
    let off_x = (dst.x as f64 * k_x - src.x as f64 * kf).round() as i64;
    let off_y = (dst.y as f64 * k_y - src.y as f64 * kf).round() as i64;

    // Sample with clamped coordinates: replicating the photo's border avoids
    // a false edge where it ends. The mask then drops detail outside it.
    let aligned = LumaF::from_fn(out_w, out_h, |u, v| {
        let x = (i64::from(u) + off_x).clamp(0, i64::from(vis_w) - 1) as u32;
        let y = (i64::from(v) + off_y).clamp(0, i64::from(vis_h) - 1) as u32;
        *photo.get_pixel(x, y)
    });
    let covered = |u: u32, v: u32| {
        let (x, y) = (i64::from(u) + off_x, i64::from(v) + off_y);
        x >= 0 && y >= 0 && x < i64::from(vis_w) && y < i64::from(vis_h)
    };
    let out = blend_detail(&base, &aligned, opacity, covered);
    Some(to_imgvec(out))
}

/// Overlay mode: the picture-in-picture composite with the photo's edges
/// blended onto the inset thermal area at `opacity` (0–1).
pub fn overlay_with_edges(
    composite: &ImgVec<RGB8>,
    visual: &ImgVec<RGB8>,
    geometry: &PipGeometry,
    opacity: f32,
) -> Option<ImgVec<RGB8>> {
    if composite.width() != visual.width() || composite.height() != visual.height() {
        return None;
    }
    let dst = geometry.destination;
    let base = to_rgb_image(composite)?;
    let photo = luma(&to_rgb_image(visual)?);
    let inside = |u: u32, v: u32| {
        let (x, y) = (i64::from(u), i64::from(v));
        x >= dst.x
            && y >= dst.y
            && x < dst.x + i64::from(dst.width)
            && y < dst.y + i64::from(dst.height)
    };
    Some(to_imgvec(blend_detail(&base, &photo, opacity, inside)))
}

/// Add the high-pass detail of `photo` (same size as `base`) to every channel
/// of `base` where `mask` holds.
fn blend_detail(
    base: &RgbImage,
    photo: &LumaF,
    opacity: f32,
    mask: impl Fn(u32, u32) -> bool,
) -> RgbImage {
    let blurred = blur_replicating_border(photo, SIGMA);
    let strength = opacity.clamp(0.0, 1.0) * GAIN;
    RgbImage::from_fn(base.width(), base.height(), |u, v| {
        let px = *base.get_pixel(u, v);
        if !mask(u, v) {
            return px;
        }
        let detail = (photo.get_pixel(u, v).0[0] - blurred.get_pixel(u, v).0[0]) * strength;
        Rgb(px.0.map(|c| (f32::from(c) + detail).round().clamp(0.0, 255.0) as u8))
    })
}

/// Separable Gaussian blur that treats the area beyond the border as a copy
/// of the border pixels, so the border itself doesn't read as an edge.
/// (`imageops::fast_blur` clamps f32 pixels to 0–1 and pads with black.)
fn blur_replicating_border(img: &LumaF, sigma: f32) -> LumaF {
    let radius = (3.0 * sigma).ceil() as i64;
    let kernel: Vec<f32> =
        (-radius..=radius).map(|d| (-(d * d) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let total: f32 = kernel.iter().sum();
    let (w, h) = (i64::from(img.width()), i64::from(img.height()));
    let pass = |src: &LumaF, horizontal: bool| {
        LumaF::from_fn(img.width(), img.height(), |x, y| {
            let (x, y) = (i64::from(x), i64::from(y));
            let sum: f32 = kernel
                .iter()
                .zip(-radius..=radius)
                .map(|(k, d)| {
                    let (sx, sy) = if horizontal {
                        ((x + d).clamp(0, w - 1), y)
                    } else {
                        (x, (y + d).clamp(0, h - 1))
                    };
                    k * src.get_pixel(sx as u32, sy as u32).0[0]
                })
                .sum();
            Luma([sum / total])
        })
    };
    pass(&pass(img, true), false)
}

/// Rec. 601 luminance, 0–255.
fn luma(img: &RgbImage) -> LumaF {
    LumaF::from_fn(img.width(), img.height(), |x, y| {
        let [r, g, b] = img.get_pixel(x, y).0.map(f32::from);
        Luma([0.299 * r + 0.587 * g + 0.114 * b])
    })
}

fn to_rgb_image(img: &ImgVec<RGB8>) -> Option<RgbImage> {
    let (buf, w, h) = img.as_ref().to_contiguous_buf();
    RgbImage::from_raw(w as u32, h as u32, buf.as_bytes().to_vec())
}

fn to_imgvec(img: RgbImage) -> ImgVec<RGB8> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    Img::new(img.into_raw().as_rgb().to_vec(), w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libblackbody::PipRect;

    const GREY: RGB8 = RGB8::new(128, 128, 128);

    fn solid(c: RGB8, w: usize, h: usize) -> ImgVec<RGB8> {
        Img::new(vec![c; w * h], w, h)
    }

    /// A photo whose left half is black and right half white.
    fn split_photo(w: usize, h: usize) -> ImgVec<RGB8> {
        let px = (0..w * h)
            .map(|i| if i % w < w / 2 { RGB8::new(0, 0, 0) } else { RGB8::new(255, 255, 255) })
            .collect();
        Img::new(px, w, h)
    }

    fn rect(x: i64, y: i64, width: u32, height: u32) -> PipRect {
        PipRect { x, y, width, height }
    }

    fn geometry(src: PipRect, dst: PipRect) -> PipGeometry {
        PipGeometry { source: src, destination: dst }
    }

    #[test]
    fn upscale_follows_photo_resolution_and_is_capped() {
        let g = |dw| geometry(rect(0, 0, 100, 75), rect(0, 0, dw, 150));
        assert_eq!(upscale_factor(&g(100)), 1);
        assert_eq!(upscale_factor(&g(310)), 3);
        assert_eq!(upscale_factor(&g(2000)), MAX_UPSCALE);
        assert_eq!(upscale_factor(&g(10)), 1);
    }

    #[test]
    fn zero_opacity_leaves_upscaled_render_unchanged() {
        let render = solid(GREY, 20, 10);
        let visual = split_photo(40, 20);
        let g = geometry(rect(0, 0, 20, 10), rect(0, 0, 40, 20));
        let out = thermal_with_edges(&render, &visual, &g, 0.0).unwrap();
        assert_eq!([out.width(), out.height()], [40, 20]);
        assert!(out.pixels().all(|p| p == GREY));
    }

    #[test]
    fn edge_gets_dark_and_light_rim_flat_areas_untouched() {
        let render = solid(GREY, 20, 10);
        let visual = split_photo(40, 20);
        let g = geometry(rect(0, 0, 20, 10), rect(0, 0, 40, 20));
        let out = thermal_with_edges(&render, &visual, &g, 1.0).unwrap();
        let row = 10usize;
        // Dark side of the edge darkens, bright side brightens.
        assert!(out[(19usize, row)].r < GREY.r);
        assert!(out[(20usize, row)].r > GREY.r);
        // Far from the edge nothing changes.
        assert_eq!(out[(2usize, row)], GREY);
        assert_eq!(out[(37usize, row)], GREY);
    }

    #[test]
    fn no_edges_outside_the_photo() {
        // The photo covers only the right half of the thermal image.
        let render = solid(GREY, 20, 10);
        let visual = split_photo(20, 20);
        let g = geometry(rect(10, 0, 10, 10), rect(0, 0, 20, 20));
        let out = thermal_with_edges(&render, &visual, &g, 1.0).unwrap();
        for x in 0..20usize {
            assert_eq!(out[(x, 10usize)], GREY, "x = {x}");
        }
        assert_ne!(out[(29usize, 10usize)], GREY);
    }

    /// The camera's inset is only the middle of the thermal image, but the
    /// photo covers all of it: edges outside the inset must show too.
    #[test]
    fn edges_extend_beyond_the_inset() {
        let render = solid(GREY, 20, 10);
        // Photo with a vertical black/white edge at x = 6, which maps to
        // thermal x = 3, left of the inset starting at thermal x = 5.
        let px = (0..40 * 20)
            .map(|i| if i % 40 < 6 { RGB8::new(0, 0, 0) } else { RGB8::new(255, 255, 255) })
            .collect();
        let visual = Img::new(px, 40, 20);
        let g = geometry(rect(5, 0, 10, 10), rect(10, 0, 20, 20));
        let out = thermal_with_edges(&render, &visual, &g, 1.0).unwrap();
        // Upscale 2: the edge lies at output x = 6, inset starts at 10.
        assert!(out[(5usize, 10usize)].r < GREY.r);
        assert!(out[(6usize, 10usize)].r > GREY.r);
    }

    #[test]
    fn overlay_edges_only_inside_inset() {
        let visual = split_photo(40, 20);
        let composite = solid(GREY, 40, 20);
        let g = geometry(rect(0, 0, 10, 5), rect(10, 0, 20, 10));
        let out = overlay_with_edges(&composite, &visual, &g, 1.0).unwrap();
        assert_ne!(out[(19usize, 5usize)], GREY); // inside the inset, at the edge
        assert_eq!(out[(19usize, 15usize)], GREY); // below the inset
    }

    #[test]
    fn uniform_photo_adds_nothing_even_at_borders() {
        let render = solid(GREY, 10, 10);
        let visual = solid(RGB8::new(250, 250, 250), 20, 20);
        let g = geometry(rect(0, 0, 10, 10), rect(0, 0, 20, 20));
        let out = thermal_with_edges(&render, &visual, &g, 1.0).unwrap();
        assert!(out.pixels().all(|p| p == GREY));
    }

    #[test]
    fn tiny_destination_is_refused() {
        let render = solid(GREY, 20, 10);
        let visual = split_photo(2000, 1000);
        let g = geometry(rect(0, 0, 20, 10), rect(0, 0, 1, 1));
        assert!(thermal_with_edges(&render, &visual, &g, 1.0).is_none());
    }

    #[test]
    fn invalid_geometry_yields_none() {
        let img = solid(GREY, 4, 4);
        let g = geometry(rect(0, 0, 0, 4), rect(0, 0, 4, 4));
        assert!(thermal_with_edges(&img, &img, &g, 1.0).is_none());
        let other = solid(GREY, 5, 4);
        assert!(overlay_with_edges(&other, &img, &g, 1.0).is_none());
    }
}
