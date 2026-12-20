//! Regression tests for Issue #169: reduced-resolution JPEG 2000 decoding for
//! small draws (`DecodeSettings::target_resolution`).

use zpdf::display_list::RenderCommand;
#[cfg(feature = "cpu-render")]
use zpdf::{cpu::CpuRenderer, RenderBackend};
use zpdf::{PageInterpretOptions, ParseLimits, PdfDocument};

const LARGE_RGB_JP2: &[u8] = include_bytes!("../../zpdf-image/tests/fixtures/large_rgb.jp2");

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

fn jpx_page_pdf(media_box: &str, content: &[u8]) -> Vec<u8> {
    jpx_pdf(
        media_box,
        content,
        LARGE_RGB_JP2,
        "/Width 1024 /Height 1024",
        None,
    )
}

fn jpx_pdf(
    media_box: &str,
    content: &[u8],
    image: &[u8],
    metadata: &str,
    mask: Option<Vec<u8>>,
) -> Vec<u8> {
    let img_obj = stream_obj(
        &format!("/Type /XObject /Subtype /Image {metadata} /Filter /JPXDecode"),
        image,
    );
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] /Contents 4 0 R \
             /Resources << /XObject << /Im0 5 0 R >> >> >>"
        )
        .into_bytes(),
        stream_obj("", content),
        img_obj,
    ];
    objects.extend(mask);
    assemble(&objects)
}

fn draw_sizes(pdf: Vec<u8>, limits: ParseLimits) -> Vec<(u32, u32)> {
    let doc = PdfDocument::open_with_limits(pdf, limits).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.image_downscale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    dimensions(&page)
}

fn drawn_images(
    page: &zpdf::InterpretedPage,
) -> impl DoubleEndedIterator<Item = &zpdf::DecodedImage> {
    page.display_list
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            RenderCommand::DrawImage(d) => page.images.get(d.image_id),
            _ => None,
        })
}

fn dimensions(page: &zpdf::InterpretedPage) -> Vec<(u32, u32)> {
    drawn_images(page)
        .map(|image| (image.width, image.height))
        .collect()
}

#[test]
fn stale_jpx_dictionary_does_not_make_the_thumbnail_permanent() {
    let pdf = jpx_pdf(
        "0 0 1024 1024",
        b"q 128 0 0 128 0 0 cm /Im0 Do Q q 1024 0 0 1024 0 0 cm /Im0 Do Q",
        LARGE_RGB_JP2,
        "/Width 1 /Height 1",
        None,
    );
    assert_eq!(
        draw_sizes(pdf, ParseLimits::default()),
        [(128, 128), (1024, 1024)]
    );
}

#[test]
fn jpx_external_smask_preserves_full_size_colour_detail() {
    let mask = stream_obj(
        "/Type /XObject /Subtype /Image /Width 1024 /Height 1024 /ColorSpace /DeviceGray /BitsPerComponent 8",
        &vec![128; 1024 * 1024],
    );
    let pdf = jpx_pdf(
        "0 0 1024 1024",
        b"q 512 0 0 512 0 0 cm /Im0 Do Q q 1024 0 0 1024 0 0 cm /Im0 Do Q",
        LARGE_RGB_JP2,
        "/Width 1024 /Height 1024 /SMask 6 0 R",
        Some(mask),
    );
    let doc = PdfDocument::open(pdf).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.image_downscale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    let full = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).unwrap();
    assert_eq!(drawn_images(&page).count(), 2);
    let got = drawn_images(&page).next_back().unwrap();
    let reference = drawn_images(&full).next_back().unwrap();
    assert_eq!((got.width, got.height), (1024, 1024));
    assert_eq!(got.data[3], 128);
    assert!(
        got.data == reference.data,
        "the mask must not promote blurred colours to a full-resolution source"
    );
}

#[test]
fn jpx_with_a_finer_mask_reuses_the_capped_copy_after_promotion() {
    let mask = stream_obj(
        "/Type /XObject /Subtype /Image /Width 128 /Height 96 /ColorSpace /DeviceGray /BitsPerComponent 8",
        &[128; 128 * 96],
    );
    let pdf = jpx_pdf(
        "0 0 128 96",
        b"q 32 0 0 24 0 0 cm /Im0 Do Q q 128 0 0 96 0 0 cm /Im0 Do Q q 32 0 0 24 0 0 cm /Im0 Do Q",
        include_bytes!("../../zpdf-image/tests/fixtures/rgb.jp2"),
        "/Width 32 /Height 24 /SMask 6 0 R",
        Some(mask),
    );
    let doc = PdfDocument::open(pdf).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.image_downscale = Some(1.0);
    opts.mask_upsample_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    // At native JPX scale preserve the native JPX colours while limiting the
    // finer mask to the draw size.
    assert_eq!(dimensions(&page), [(32, 24), (128, 96), (32, 24)]);
    let images: Vec<_> = drawn_images(&page).collect();
    assert!(std::ptr::eq(images[0], images[2]));
    let rgb = include_bytes!("../../zpdf-image/tests/fixtures/rgb_ref.raw");
    for (pixel, sample) in images[0]
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgb.as_chunks::<3>().0)
    {
        assert_eq!(pixel[3], 128);
        assert_eq!(
            pixel[..3],
            sample.map(|c| ((u16::from(c) * 128 + 127) / 255) as u8)
        );
    }
}

#[test]
fn jpx_promotion_reuses_the_first_footprint_under_the_byte_limit() {
    let pdf = jpx_page_pdf(
        "0 0 300 300",
        b"q 200 0 0 200 0 0 cm /Im0 Do Q q 300 0 0 300 0 0 cm /Im0 Do Q q 200 0 0 200 0 0 cm /Im0 Do Q",
    );
    let limits = ParseLimits {
        max_image_cache_bytes: 700_000,
        ..Default::default()
    };
    assert_eq!(
        draw_sizes(pdf, limits),
        [(200, 200), (300, 300), (200, 200)]
    );
}

#[test]
fn jpx_promotion_keeps_covered_draws_when_the_source_does_not_fit() {
    let pdf = jpx_page_pdf(
        "0 0 300 300",
        b"q 256 0 0 256 0 0 cm /Im0 Do Q q 256 0 0 256 0 0 cm /Im0 Do Q \
          q 300 0 0 300 0 0 cm /Im0 Do Q q 256 0 0 256 0 0 cm /Im0 Do Q",
    );
    let limits = ParseLimits {
        max_image_cache_bytes: 4_400_000,
        ..Default::default()
    };
    assert_eq!(
        draw_sizes(pdf, limits),
        [(256, 256), (256, 256), (300, 300), (256, 256)]
    );
}

#[test]
fn half_scale_jpx_copy_survives_promotion_without_becoming_the_full_source() {
    // At half scale the box filter would use the full source. A JPX wavelet
    // level can still serve this request, including after the full draw.
    let pdf = jpx_page_pdf(
        "0 0 1024 1024",
        b"q 512 0 0 512 0 0 cm /Im0 Do Q q 1024 0 0 1024 0 0 cm /Im0 Do Q q 512 0 0 512 0 0 cm /Im0 Do Q",
    );
    assert_eq!(
        draw_sizes(pdf, ParseLimits::default()),
        [(512, 512), (1024, 1024), (512, 512)]
    );
}

#[cfg(feature = "cpu-render")]
#[test]
fn small_jpx_render_decodes_reduced_resolution_and_keeps_exact_page_dimensions() {
    let pdf = jpx_page_pdf("0 0 200 200", b"q 200 0 0 200 0 0 cm /Im0 Do Q");
    let doc = PdfDocument::open(pdf).expect("open pdf");

    let full_page = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).expect("full");
    let mut reduced_opts = PageInterpretOptions::default();
    reduced_opts.image_downscale = Some(1.0);
    let reduced_page = zpdf::interpret_page(&doc, 0, reduced_opts).expect("reduced");

    assert_eq!(dimensions(&full_page), vec![(1024, 1024)]);
    let reduced_dims = dimensions(&reduced_page);
    assert_eq!(reduced_dims.len(), 1);
    assert!(
        reduced_dims[0].0 < 1024 && reduced_dims[0].1 < 1024,
        "expected reduced-resolution JPX image in cache, got {reduced_dims:?}"
    );

    let full_rendered = CpuRenderer::new()
        .with_fonts(&full_page.fonts)
        .with_images(&full_page.images)
        .render_display_list(&full_page.display_list, 1.0)
        .expect("render full");
    let reduced_rendered = CpuRenderer::new()
        .with_fonts(&reduced_page.fonts)
        .with_images(&reduced_page.images)
        .render_display_list(&reduced_page.display_list, 1.0)
        .expect("render reduced");
    assert_eq!(
        (reduced_rendered.width, reduced_rendered.height),
        (200, 200)
    );
    assert_eq!(reduced_rendered.data.len(), full_rendered.data.len());

    let mean_diff = full_rendered
        .data
        .iter()
        .zip(&reduced_rendered.data)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum::<u64>() as f64
        / full_rendered.data.len() as f64;
    assert!(
        mean_diff < 4.0,
        "reduced-resolution JPX render should closely match full render, got mean_diff={mean_diff:.3}"
    );
}

#[test]
fn small_then_large_draw_of_same_jpx_redecodes_full_resolution() {
    let pdf = jpx_page_pdf(
        "0 0 1024 1024",
        b"q 128 0 0 128 0 0 cm /Im0 Do Q\nq 1024 0 0 1024 0 0 cm /Im0 Do Q",
    );
    let dims = draw_sizes(pdf, ParseLimits::default());
    assert_eq!(dims.len(), 2);
    assert!(
        dims[0].0 < 1024 && dims[0].1 < 1024,
        "first small draw should decode reduced resolution, got {:?}",
        dims[0]
    );
    assert_eq!(
        dims[1],
        (1024, 1024),
        "second full-size draw must re-decode at full resolution"
    );
}
