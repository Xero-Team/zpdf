//! Device-footprint minification of decoded images.
//!
//! The CPU backend box-filters an image to its device footprint before
//! sampling it whenever an axis is minified below 1.0x. The same rule and
//! filter can run earlier, while the page is interpreted for that backend, so
//! the image cache never retains the full-resolution source. Both callers use
//! these functions; a copy in either place would let the two drift apart.

use zpdf_core::Matrix;

use crate::DecodedImage;

/// The size the CPU backend box-filters an image of `width`×`height` samples to
/// before drawing it under `transform` (unit square → page space) at `scale`
/// device pixels per point. `None` when the backend samples the source
/// directly: no axis falls below 1.0x, or the target is the source size.
///
/// The arithmetic is f32 throughout, matching the backend bit for bit.
pub fn box_filter_size(
    transform: &Matrix,
    scale: f32,
    width: u32,
    height: u32,
) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let (a, b, c, d) = (
        transform.a as f32,
        transform.b as f32,
        transform.c as f32,
        transform.d as f32,
    );
    // Device pixels spanned by each image axis: the column lengths of the
    // scaled transform.
    let dev_w = (a * a + b * b).sqrt() * scale;
    let dev_h = (c * c + d * d).sqrt() * scale;
    let fx = dev_w / width as f32;
    let fy = dev_h / height as f32;
    // Below 1.0x per axis, area-average downscale to the device footprint first
    // so neither nearest-neighbour nor bilinear sampling drops source rows or
    // columns (thin strokes in downscaled scans stay continuous).
    if !(fx < 1.0 || fy < 1.0) {
        return None;
    }
    let target_width = if fx < 1.0 {
        (dev_w.ceil() as u32).clamp(1, width)
    } else {
        width
    };
    let target_height = if fy < 1.0 {
        (dev_h.ceil() as u32).clamp(1, height)
    } else {
        height
    };
    (target_width < width || target_height < height).then_some((target_width, target_height))
}

/// Box-filter `image` to `width`×`height`, keeping its alpha, stencil and
/// premultiplication flags.
pub fn box_downscale(image: &DecodedImage, width: u32, height: u32) -> DecodedImage {
    DecodedImage {
        width,
        height,
        data: box_downscale_rgba(&image.data, image.width, image.height, width, height),
        has_alpha: image.has_alpha,
        is_image_mask: image.is_image_mask,
        premultiplied: image.premultiplied,
    }
}

/// Exact fractional box-filter (area-average) downscale of a tight RGBA8 buffer.
///
/// Each target pixel `(tx, ty)` covers `[tx * sw / tw, (tx + 1) * sw / tw]` ×
/// `[ty * sh / th, (ty + 1) * sh / th]` in source-pixel space and weights every
/// overlapped source pixel by its exact fractional overlap area. Using integer
/// scaled coordinates (source pixel = `tw`×`th` units, target pixel = `sw`×`sh`
/// units) avoids floating-point drift and guarantees exact rounding with
/// constant total weight `sw * sh`. Channels are averaged independently, which
/// is correct for the premultiplied data tiny-skia consumes.
pub fn box_downscale_rgba(data: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<u8> {
    debug_assert!(tw >= 1 && th >= 1 && tw <= sw && th <= sh);
    let mut out = vec![0u8; tw as usize * th as usize * 4];
    let total_w = u128::from(sw) * u128::from(sh);
    for ty in 0..th {
        let ys = BoxSpan::new(ty, sh, th);
        for tx in 0..tw {
            let xs = BoxSpan::new(tx, sw, tw);
            let mut acc = [0u128; 4];
            for sy in ys.samples() {
                let wy = u128::from(ys.weight(sy));
                let row = sy as usize * sw as usize;
                let mut row_acc = [0u64; 4];
                for sx in xs.samples() {
                    let wx = xs.weight(sx);
                    let px = (row + sx as usize) * 4;
                    row_acc[0] += data[px] as u64 * wx;
                    row_acc[1] += data[px + 1] as u64 * wx;
                    row_acc[2] += data[px + 2] as u64 * wx;
                    row_acc[3] += data[px + 3] as u64 * wx;
                }
                acc[0] += row_acc[0] as u128 * wy;
                acc[1] += row_acc[1] as u128 * wy;
                acc[2] += row_acc[2] as u128 * wy;
                acc[3] += row_acc[3] as u128 * wy;
            }
            let o = (ty as usize * tw as usize + tx as usize) * 4;
            for ch in 0..4 {
                out[o + ch] = ((acc[ch] + total_w / 2) / total_w) as u8;
            }
        }
    }
    out
}

/// One destination sample in integer coordinates. A source pixel spans
/// `step` units and the total weight along this axis is the source size.
#[derive(Clone, Copy)]
struct BoxSpan {
    lo: u64,
    hi: u64,
    step: u64,
}

impl BoxSpan {
    fn new(index: u32, source: u32, target: u32) -> Self {
        let lo = u64::from(index) * u64::from(source);
        Self {
            lo,
            hi: lo + u64::from(source),
            step: target.into(),
        }
    }

    fn samples(self) -> std::ops::Range<u32> {
        (self.lo / self.step) as u32..self.hi.div_ceil(self.step) as u32
    }

    #[inline(always)]
    fn weight(self, index: u32) -> u64 {
        let start = u64::from(index) * self.step;
        self.hi.min(start + self.step) - self.lo.max(start)
    }
}

/// Use the same fractional coverage and final rounding as RGBA. Reading
/// samples on demand avoids expanding the whole packed stencil.
pub(super) fn box_downscale_alpha(
    sw: u32,
    sh: u32,
    tw: u32,
    th: u32,
    sample: impl Fn(usize, usize) -> u8,
) -> Vec<u8> {
    debug_assert!(tw >= 1 && th >= 1 && tw <= sw && th <= sh);
    let Some(len) = (tw as usize).checked_mul(th as usize) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(len);
    let total_w = u128::from(sw) * u128::from(sh);
    for ty in 0..th {
        let ys = BoxSpan::new(ty, sh, th);
        for tx in 0..tw {
            let xs = BoxSpan::new(tx, sw, tw);
            let mut sum = 0u128;
            for y in ys.samples() {
                let mut row = 0u64;
                for x in xs.samples() {
                    row += u64::from(sample(x as usize, y as usize)) * xs.weight(x);
                }
                sum += u128::from(row) * u128::from(ys.weight(y));
            }
            out.push(((sum + total_w / 2) / total_w) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_size_follows_the_unit_scale_threshold() {
        // A unit square placed at 100x100 points and rendered at scale 2 spans
        // 200 device pixels per axis.
        let placed = Matrix::new(100.0, 0.0, 0.0, 100.0, 0.0, 0.0);
        assert_eq!(box_filter_size(&placed, 2.0, 1000, 1000), Some((200, 200)));
        // 0.8x is now box-filtered down to the 200x200 device footprint.
        assert_eq!(box_filter_size(&placed, 2.0, 250, 250), Some((200, 200)));
        // 1.0x and magnification are sampled directly.
        assert_eq!(box_filter_size(&placed, 2.0, 200, 200), None);
        assert_eq!(box_filter_size(&placed, 2.0, 100, 100), None);
        // Only the minified axis shrinks; the other keeps its samples.
        assert_eq!(box_filter_size(&placed, 2.0, 1000, 150), Some((200, 150)));
        // Non-integer footprints are idempotent fixed points.
        let frac = Matrix::new(99.65, 0.0, 0.0, 99.65, 0.0, 0.0);
        assert_eq!(box_filter_size(&frac, 2.0, 250, 250), Some((200, 200)));
        assert_eq!(box_filter_size(&frac, 2.0, 200, 200), None);
        // Translation and rotation do not change the footprint.
        let rotated = Matrix::new(0.0, 100.0, -100.0, 0.0, 37.0, -5.0);
        assert_eq!(box_filter_size(&rotated, 2.0, 1000, 1000), Some((200, 200)));
        // Degenerate inputs never produce a target.
        assert_eq!(box_filter_size(&placed, 2.0, 0, 10), None);
        let nan = Matrix::new(f64::NAN, 0.0, 0.0, f64::NAN, 0.0, 0.0);
        assert_eq!(box_filter_size(&nan, 2.0, 1000, 1000), None);
        // A sub-pixel footprint still keeps one sample.
        let tiny = Matrix::new(0.01, 0.0, 0.0, 0.01, 0.0, 0.0);
        assert_eq!(box_filter_size(&tiny, 1.0, 1000, 1000), Some((1, 1)));
    }

    #[test]
    fn box_downscale_averages_blocks_and_keeps_flags() {
        // 4x2 → 2x1: each output pixel averages a 2x2 block.
        let image = DecodedImage {
            width: 4,
            height: 2,
            data: vec![
                0, 0, 0, 255, 255, 255, 255, 255, 100, 100, 100, 255, 200, 200, 200, 255, //
                0, 0, 0, 255, 255, 255, 255, 255, 100, 100, 100, 255, 200, 200, 200, 255,
            ],
            has_alpha: true,
            is_image_mask: true,
            premultiplied: true,
        };
        let out = box_downscale(&image, 2, 1);
        assert_eq!((out.width, out.height), (2, 1));
        assert_eq!(out.data, [128, 128, 128, 255, 150, 150, 150, 255]);
        assert!(out.has_alpha && out.is_image_mask && out.premultiplied);
        assert_eq!(out.data.capacity(), out.data.len());
    }

    #[test]
    fn box_downscale_uses_exact_fractional_area_weights() {
        // 3x1 -> 2x1: each output pixel covers 1.5 source pixels:
        // pixel 0 = (2*0 + 1*255) / 3 = 85; pixel 1 = (1*255 + 2*0) / 3 = 85.
        let data = vec![0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255];
        let out = box_downscale_rgba(&data, 3, 1, 2, 1);
        assert_eq!(out, [85, 85, 85, 255, 85, 85, 85, 255]);
    }
}
