//! Regression tests for Issue #170: capping finer `/SMask` and `/Mask`
//! colour-layer upsampling at the draw's device-pixel size.

#![cfg(feature = "cpu-render")]

use std::io::Write;

use zpdf::cpu::CpuRenderer;
use zpdf::display_list::RenderCommand;
use zpdf::{
    DecodedImage, InterpretedPage, PageInterpretOptions, ParseLimits, PdfDocument, RenderBackend,
};

fn assemble(objs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for (i, body) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = out.len();
    let n = objs.len() + 1;
    out.extend_from_slice(format!("xref\n0 {n}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {n} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes(),
    );
    out
}

fn stream_obj(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

fn flate(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(data).expect("compress");
    enc.finish().expect("finish")
}

/// MRC-style PDF: a 1/4-resolution (200×300) colour layer under an 800×1200
/// 1-bpc stencil `/Mask` (mirroring PDFBOX-3948-0).
fn mrc_stencil_pdf(content: &[u8]) -> Vec<u8> {
    let (cw, ch) = (200usize, 300usize);
    let mut rgb = Vec::with_capacity(cw * ch * 3);
    for y in 0..ch {
        for x in 0..cw {
            rgb.push(((x * 255) / cw) as u8);
            rgb.push(((y * 255) / ch) as u8);
            rgb.push(40);
        }
    }
    let (mw, mh) = (800usize, 1200usize);
    let row_bytes = mw.div_ceil(8);
    // Start masked out (1 = transparent), paint a grid of 4-px-wide bars (0 = painted).
    let mut stencil = vec![0xFFu8; mh * row_bytes];
    for y in 0..mh {
        let hbar = (y % 40) < 4;
        for x in 0..mw {
            let vbar = (x % 40) < 4;
            if hbar || vbar {
                stencil[y * row_bytes + x / 8] &= !(1 << (7 - (x % 8)));
            }
        }
    }
    let color_obj = stream_obj(
        "/Type /XObject /Subtype /Image /Width 200 /Height 300 /ColorSpace /DeviceRGB \
         /BitsPerComponent 8 /Mask 6 0 R /Filter /FlateDecode",
        &flate(&rgb),
    );
    let mask_obj = stream_obj(
        "/Type /XObject /Subtype /Image /Width 800 /Height 1200 /ImageMask true \
         /BitsPerComponent 1 /Filter /FlateDecode",
        &flate(&stencil),
    );
    masked_pdf(content, color_obj, mask_obj)
}

fn masked_pdf(content: &[u8], color_obj: Vec<u8>, mask_obj: Vec<u8>) -> Vec<u8> {
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Contents 4 0 R \
          /Resources << /XObject << /Im1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        color_obj,
        mask_obj,
    ])
}

fn stencil_pdf(content: &[u8], rgb: &[u8], mask_size: (u32, u32), bits: &[u8]) -> Vec<u8> {
    let color = stream_obj(
        &format!(
            "/Type /XObject /Subtype /Image /Width {} /Height 1 /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Mask 6 0 R",
            rgb.len() / 3
        ),
        rgb,
    );
    let mask = stream_obj(
        &format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ImageMask true /BitsPerComponent 1",
            mask_size.0, mask_size.1
        ),
        bits,
    );
    masked_pdf(content, color, mask)
}

fn stencil_page(
    content: &[u8],
    rgb: &[u8],
    mask_size: (u32, u32),
    bits: &[u8],
    options: PageInterpretOptions,
) -> InterpretedPage {
    let doc = PdfDocument::open(stencil_pdf(content, rgb, mask_size, bits)).unwrap();
    zpdf::interpret_page(&doc, 0, options).unwrap()
}

fn drawn_images(page: &InterpretedPage) -> Vec<&DecodedImage> {
    page.display_list
        .commands
        .iter()
        .filter_map(|command| match command {
            RenderCommand::DrawImage(draw) => Some(page.images.get(draw.image_id).unwrap()),
            _ => None,
        })
        .collect()
}

#[test]
fn finer_soft_mask_with_matte_reuses_the_native_image() {
    let color = stream_obj(
        "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB \
         /BitsPerComponent 8 /SMask 6 0 R",
        &[200; 12],
    );
    let mask = stream_obj(
        "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
         /BitsPerComponent 8 /Matte [1 1 1]",
        &[128; 16],
    );
    let doc = PdfDocument::open(masked_pdf(
        b"3 0 0 3 0 0 cm /Im1 Do /Im1 Do /Im1 Do /Im1 Do",
        color,
        mask,
    ))
    .unwrap();
    for scale in [None, Some(1.0)] {
        let mut options = PageInterpretOptions::default();
        options.mask_upsample_scale = scale;
        let page = zpdf::interpret_page(&doc, 0, options).unwrap();
        let draws = drawn_images(&page);
        assert_eq!(draws.len(), 4);
        assert_eq!((draws[0].width, draws[0].height), (2, 2));
        assert_eq!(draws[0].data[3], 128);
        assert_eq!(page.images.len(), 1);
    }
}

#[test]
fn image_downscale_alone_averages_premultiplied_colors() {
    let mut options = PageInterpretOptions::default();
    options.image_downscale = Some(1.0);
    let draw = |options| {
        stencil_page(
            b"2 0 0 1 0 0 cm /Im1 Do",
            &[255, 0, 0, 0, 0, 255],
            (8, 1),
            &[0xCF],
            options,
        )
    };
    let exact = draw(options);
    assert_eq!(&drawn_images(&exact)[0].data[..4], &[96, 0, 32, 128]);
    options.mask_upsample_scale = Some(1.0);
    let capped = draw(options);
    assert_eq!(&drawn_images(&capped)[0].data[..4], &[128, 0, 0, 128]);
}

#[test]
fn capped_copy_survives_promotion() {
    check_capped_copy_after_promotion(40, 3);
}

#[test]
fn capped_copy_survives_failed_promotion() {
    // Eight bytes for the first copy leave too little for the 32-byte source.
    check_capped_copy_after_promotion(32, 2);
}

fn check_capped_copy_after_promotion(budget: u64, expected_draws: usize) {
    let pdf = stencil_pdf(
        b"q 2 0 0 1 0 0 cm /Im1 Do Q q 8 0 0 1 4 0 cm /Im1 Do Q 2 0 0 1 14 0 cm /Im1 Do",
        &[255, 0, 0, 0, 0, 255],
        (8, 1),
        &[0xCF],
    );
    let limits = ParseLimits {
        max_image_cache_bytes: budget,
        ..ParseLimits::default()
    };
    let doc = PdfDocument::open_with_limits(pdf, limits).unwrap();
    let mut options = PageInterpretOptions::default();
    options.mask_upsample_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, options).unwrap();
    let draws = drawn_images(&page);
    assert_eq!(draws.len(), expected_draws);
    assert_eq!(&draws[0].data[..4], &[128, 0, 0, 128]);
    assert!(std::ptr::eq(draws[0], draws[expected_draws - 1]));
    assert_eq!(page.images.len(), expected_draws - 1);
    assert_eq!(page.stats.diagnostics.resource_limit_reached, budget == 32);
}

#[test]
fn capped_mask_coverage_matches_a_cached_full_size_draw() {
    let mut options = PageInterpretOptions::default();
    options.mask_upsample_scale = Some(1.0);
    for downscale in [None, Some(1.0)] {
        options.image_downscale = downscale;
        for content in [
            b"3 0 0 1 0 0 cm /Im1 Do".as_slice(),
            b"q 8 0 0 1 4 0 cm /Im1 Do Q 3 0 0 1 0 0 cm /Im1 Do",
        ] {
            let page = stencil_page(content, &[0; 3], (8, 1), &[0xDB], options);
            let rendered = CpuRenderer::new()
                .with_images(&page.images)
                .render_display_list(&page.display_list, 1.0)
                .unwrap();
            // Both painted samples straddle target boundaries. All three
            // destination pixels cover 1/4 black ink on white.
            let row = (rendered.height - 1) as usize * rendered.width as usize * 4;
            assert_eq!(
                &rendered.data[row..row + 12],
                [191, 191, 191, 255].repeat(3)
            );
        }
    }
}

#[test]
fn native_color_floor_does_not_filter_a_mask_twice() {
    let mut options = PageInterpretOptions::default();
    options.mask_upsample_scale = Some(1.0);
    for downscale in [None, Some(1.0)] {
        options.image_downscale = downscale;
        for content in [b"/Im1 Do".as_slice(), b"q 3 0 0 1 4 0 cm /Im1 Do Q /Im1 Do"] {
            let page = stencil_page(content, &[0; 9], (8, 1), &[0xDB], options);
            if downscale.is_some() {
                assert_eq!(drawn_images(&page).last().unwrap().data, [0, 0, 0, 64]);
            }
            assert_quarter_coverage(&page);
        }
    }
}

// Two of the eight bits paint, so the resulting alpha must be 64.
fn assert_quarter_coverage(page: &InterpretedPage) {
    let rendered = CpuRenderer::new()
        .with_images(&page.images)
        .render_display_list(&page.display_list, 1.0)
        .unwrap();
    let bottom_left = (rendered.height - 1) as usize * rendered.width as usize * 4;
    assert_eq!(
        &rendered.data[bottom_left..bottom_left + 4],
        &[191, 191, 191, 255]
    );
}

#[test]
fn smaller_draw_filters_the_original_mask_once() {
    let mut options = PageInterpretOptions::default();
    options.mask_upsample_scale = Some(1.0);
    for downscale in [None, Some(1.0)] {
        options.image_downscale = downscale;
        let page = stencil_page(
            b"q 3 0 0 3 4 4 cm /Im1 Do Q /Im1 Do",
            &[0; 3],
            (8, 8),
            &[0xDB; 8],
            options,
        );
        let draws = drawn_images(&page);
        assert_eq!(draws.len(), 2);
        assert_eq!((draws[0].width, draws[0].height), (3, 3));
        assert_quarter_coverage(&page);
    }
}

#[test]
fn equivalent_clamped_mask_targets_share_one_copy() {
    let mut options = PageInterpretOptions::default();
    options.mask_upsample_scale = Some(1.0);
    // `16` clamps above at the mask width (8); `1.5` rounds up to the native
    // colour width (2) without triggering a second box-filter pass; `1` would
    // be box-filtered again by the renderer below 1x so it keeps full (8, 8).
    for (width, expected) in [(16.0, (8, 3)), (1.5, (2, 3)), (1.0, (8, 8))] {
        let content = format!("{width} 0 0 3 0 0 cm /Im1 Do /Im1 Do");
        let page = stencil_page(content.as_bytes(), &[0; 6], (8, 8), &[0xDB; 8], options);
        let draws = drawn_images(&page);
        assert_eq!(draws.len(), 2);
        assert_eq!((draws[0].width, draws[0].height), expected);
        assert_eq!(page.images.len(), 1);
    }
}

#[test]
fn promoting_a_capped_mask_counts_the_first_copy_against_the_source_budget() {
    let mut options = PageInterpretOptions::default();
    options.mask_upsample_scale = Some(1.0);
    options.image_downscale = Some(1.0);
    let page = stencil_page(
        b"q 9 0 0 9 0 0 cm /Im1 Do Q q 10 0 0 4 0 0 cm /Im1 Do Q 10 0 0 10 0 0 cm /Im1 Do",
        &[0; 3],
        (10, 10),
        &[0; 20],
        options,
    );
    assert_eq!(drawn_images(&page).len(), 3);
    // The initial 9x9 copy leaves no room for a 10x4 copy beside the source.
    assert_eq!(page.images.bytes_used(), (9 * 9 + 10 * 10) * 4);
}

#[test]
fn mrc_stencil_caps_upsampling_at_72dpi_and_keeps_full_resolution_at_high_dpi() {
    let pdf = mrc_stencil_pdf(b"q 300 0 0 450 0 0 cm /Im1 Do Q");
    let doc = PdfDocument::open(pdf).expect("open pdf");

    // Uncapped reference (full 800×1200 mask resolution).
    let uncapped =
        zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).expect("uncapped");
    let uncapped_dims: Vec<(u32, u32)> = uncapped
        .display_list
        .commands
        .iter()
        .filter_map(|c| match c {
            RenderCommand::DrawImage(d) => {
                uncapped.images.get(d.image_id).map(|i| (i.width, i.height))
            }
            _ => None,
        })
        .collect();
    assert_eq!(uncapped_dims, vec![(800, 1200)]);

    // 72 DPI capped (device footprint 300×450): avoids upsampling to 800×1200.
    let mut opts_72 = PageInterpretOptions::default();
    opts_72.mask_upsample_scale = Some(1.0);
    let capped_72 = zpdf::interpret_page(&doc, 0, opts_72).expect("capped 72dpi");
    let capped_dims: Vec<(u32, u32)> = capped_72
        .display_list
        .commands
        .iter()
        .filter_map(|c| match c {
            RenderCommand::DrawImage(d) => capped_72
                .images
                .get(d.image_id)
                .map(|i| (i.width, i.height)),
            _ => None,
        })
        .collect();
    assert_eq!(capped_dims, vec![(300, 450)]);

    // Compare 72 DPI rendered output against the uncapped reference: area-averaged
    // stencil downscaling must stay visually indistinguishable (tiny mean diff).
    let ref_img = CpuRenderer::new()
        .with_fonts(&uncapped.fonts)
        .with_images(&uncapped.images)
        .render_display_list(&uncapped.display_list, 1.0)
        .expect("render uncapped");
    let opt_img = CpuRenderer::new()
        .with_fonts(&capped_72.fonts)
        .with_images(&capped_72.images)
        .render_display_list(&capped_72.display_list, 1.0)
        .expect("render capped");
    assert_eq!(ref_img.data.len(), opt_img.data.len());
    let total_diff: u64 = ref_img
        .data
        .iter()
        .zip(&opt_img.data)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    let mean_diff = total_diff as f64 / ref_img.data.len() as f64;
    assert!(
        mean_diff < 1.5,
        "72 dpi capped MRC render diverged too much from uncapped reference: mean_diff={mean_diff:.3}"
    );

    // High DPI (scale = 4.0 -> 1200×1800 >= 800×1200): preserves full mask resolution.
    let mut opts_hi = PageInterpretOptions::default();
    opts_hi.mask_upsample_scale = Some(4.0);
    let high_dpi = zpdf::interpret_page(&doc, 0, opts_hi).expect("high dpi");
    let high_dims: Vec<(u32, u32)> = high_dpi
        .display_list
        .commands
        .iter()
        .filter_map(|c| match c {
            RenderCommand::DrawImage(d) => {
                high_dpi.images.get(d.image_id).map(|i| (i.width, i.height))
            }
            _ => None,
        })
        .collect();
    assert_eq!(high_dims, vec![(800, 1200)]);
}

#[test]
fn small_then_large_draw_of_same_masked_xobject_redecodes_full_resolution() {
    // Draw the same MRC XObject small first (200×300), then large (800×1200)
    // on an 800×1200 page at 72 DPI: the second draw must not reuse the small
    // capped image and must retain full 800×1200 mask resolution.
    let pdf = mrc_stencil_pdf(b"q 200 0 0 300 0 0 cm /Im1 Do Q\nq 800 0 0 1200 0 0 cm /Im1 Do Q");
    let doc = PdfDocument::open(pdf).expect("open pdf");
    let mut opts = PageInterpretOptions::default();
    opts.mask_upsample_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).expect("interpret");
    let dims: Vec<(u32, u32)> = page
        .display_list
        .commands
        .iter()
        .filter_map(|c| match c {
            RenderCommand::DrawImage(d) => page.images.get(d.image_id).map(|i| (i.width, i.height)),
            _ => None,
        })
        .collect();
    assert_eq!(dims, vec![(200, 300), (800, 1200)]);
}
