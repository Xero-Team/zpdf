//! Regression tests for Issue #162:
//! - Mesh shadings interpolate `/Function` parameter `t` per pixel instead of
//!   interpolating vertex RGB (ISO 32000-1 §8.7.4.5.5–§8.7.4.5.8).
//! - `/BBox` clips the shading in target shading space (ISO 32000-1 Table 78).
//! - `/Background` fills unpainted areas for shading patterns (`PatternType 2`),
//!   but is ignored by direct `sh` (ISO 32000-1 Table 78 Note 1).

#[cfg(feature = "cpu-render")]
use zpdf::{cpu::CpuRenderer, RenderBackend};
use zpdf::{ContentInterpreter, DisplayList, ImageCache, PdfDocument};

fn assemble_pdf(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let startxref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{startxref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn interpret_pdf(pdf_bytes: &[u8]) -> (DisplayList, ImageCache) {
    let doc = PdfDocument::open(pdf_bytes).expect("open pdf");
    let page = doc.page(0).expect("page 0");
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(page.media_box)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .interpret(&content);
    (dl, images)
}

#[cfg(feature = "cpu-render")]
fn render_pdf(pdf_bytes: &[u8]) -> zpdf::cpu::RenderedPage {
    render_pdf_at_scale(pdf_bytes, 1.0)
}

#[cfg(feature = "cpu-render")]
fn render_pdf_at_scale(pdf_bytes: &[u8], scale: f32) -> zpdf::cpu::RenderedPage {
    let (dl, images) = interpret_pdf(pdf_bytes);
    CpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, scale)
        .expect("cpu render")
}

fn pattern_page(shading: &[u8], content: &str) -> Vec<u8> {
    pattern_page_with_matrix(shading, content, "1 0 0.5 1 0 0")
}

fn pattern_page_with_matrix(shading: &[u8], content: &str, matrix: &str) -> Vec<u8> {
    assemble_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
            /Resources << /Pattern << /P 6 0 R >> /Shading << /Sh 5 0 R >> \
            /ExtGState << /Half << /ca 0.5 >> /HideStroke << /CA 0 /ca 1 >> \
            /HalfStroke << /CA 0.5 /ca 0 >> >> >> >>"
            .to_vec(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
        .into_bytes(),
        shading.to_vec(),
        format!("<< /Type /Pattern /PatternType 2 /Matrix [{matrix}] /Shading 5 0 R >>")
            .into_bytes(),
    ])
}

#[cfg(feature = "cpu-render")]
#[test]
fn sampled_axial_preserves_peaks_between_subdivision_probes() {
    let pdf = assemble_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
           /Resources << /Shading << /Sh 5 0 R >> >> >>"
            .to_vec(),
        b"<< /Length 6 >>\nstream\n/Sh sh\nendstream".to_vec(),
        b"<< /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 100 0] \
           /Function 6 0 R /Extend [true true] >>"
            .to_vec(),
        b"<< /FunctionType 0 /Domain [0 1] /Range [0 1] /Size [9] /BitsPerSample 8 \
           /Length 9 >>\nstream\n\x00\xff\x00\xff\x00\xff\x00\xff\x00\nendstream"
            .to_vec(),
    ]);
    let page = render_pdf(&pdf);
    for x in [12, 37, 62, 87] {
        assert!(pixel(&page, x, 50)[0] > 235, "missing white peak at {x}");
        assert!(pixel(&page, x - 12, 50)[0] < 25, "missing black trough");
    }
}

fn red_axial(background: &str, bbox: &str) -> Vec<u8> {
    let background = if background.is_empty() {
        String::new()
    } else {
        format!("/Background [{background}]")
    };
    format!(
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 100 0] /Extend [true true] \
        /BBox [{bbox}] {background} \
        /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> >>"
    )
    .into_bytes()
}

const PATTERN_FILL: &str = "/Pattern cs /P scn 0 0 100 100 re f";

fn function_mesh(size: u32, params: &str, vertices: &[u8], function: Vec<u8>) -> Vec<u8> {
    let mut mesh = format!(
        "<< /ColorSpace /DeviceRGB /BitsPerCoordinate 8 /BitsPerComponent 8 \
        {params} /Function 6 0 R /Length {} >>\nstream\n",
        vertices.len()
    )
    .into_bytes();
    mesh.extend_from_slice(vertices);
    mesh.extend_from_slice(b"\nendstream");
    assemble_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {size} {size}] /Contents 4 0 R \
                 /Resources << /Shading << /Sh 5 0 R >> >> >>"
        )
        .into_bytes(),
        b"<< /Length 6 >>\nstream\n/Sh sh\nendstream".to_vec(),
        mesh,
        function,
    ])
}

#[test]
fn expensive_lattice_is_resized_before_rasterization() {
    // 32 instructions × 768² samples exceeds the 16M work allowance.
    let calc = format!("{{ {}dup dup }}", "dup pop ".repeat(15));
    let function = format!(
        "<< /FunctionType 4 /Domain [0 1] /Range [0 1 0 1 0 1] \
        /Length {} >>\nstream\n{calc}\nendstream",
        calc.len()
    );
    let pdf = function_mesh(
        384,
        "/ShadingType 5 /VerticesPerRow 2 /Decode [0 384 0 384 0 1]",
        &[0, 0, 0, 255, 0, 255, 0, 255, 0, 255, 255, 255],
        function.into_bytes(),
    );
    let (_, images) = interpret_pdf(&pdf);
    let img = images.get(0).expect("a valid lattice must still paint");
    assert_eq!(img.width, img.height);
    assert!(
        (700..=707).contains(&img.width),
        "unexpected size {}",
        img.width
    );
    assert!(
        img.data.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
        "no gaps on the shared edge"
    );
    assert!(img.data[0] < 5 && img.data[img.data.len() - 4] > 250);
}

#[test]
fn resized_dense_patches_scan_only_candidate_centers() {
    // 32 × 32 adjacent 6-point patches, each subdivided into 288 triangles.
    // Only 63² samples fit the calculator budget. Most triangles are smaller
    // than a pixel and should cost no bounding-box scans.
    let mut data = Vec::new();
    for row in 0..32u8 {
        for col in 0..32u8 {
            data.push(0);
            for (x, y) in [
                (0, 0),
                (0, 2),
                (0, 4),
                (0, 6),
                (2, 6),
                (4, 6),
                (6, 6),
                (6, 4),
                (6, 2),
                (6, 0),
                (4, 0),
                (2, 0),
            ] {
                data.extend_from_slice(&[col * 6 + x, row * 6 + y]);
            }
            data.extend_from_slice(&[255; 4]);
        }
    }
    let calc = format!("{{ {}dup dup }}", "dup pop ".repeat(1999));
    let function = format!(
        "<< /FunctionType 4 /Domain [0 1] /Range [0 1 0 1 0 1] \
         /Length {} >>\nstream\n{calc}\nendstream",
        calc.len()
    );
    let pdf = function_mesh(
        192,
        "/ShadingType 6 /BitsPerFlag 8 /Decode [0 255 0 255 0 1]",
        &data,
        function.into_bytes(),
    );
    let (_, images) = interpret_pdf(&pdf);
    let img = images
        .get(0)
        .expect("nonoverlapping subpixel patches must paint");
    assert_eq!((img.width, img.height), (63, 63));
    assert!(img.data.iter().all(|&c| c == 255), "every sample covered");
}

#[cfg(feature = "cpu-render")]
#[test]
fn thin_pattern_fill_keeps_its_original_shading_sample() {
    let shading = b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [10 0 10.25 0] \
        /Background [0 1 0] /Function << /FunctionType 2 /Domain [0 1] \
        /C0 [1 0 0] /C1 [1 0 0] /N 1 >> >>";
    let pdf = pattern_page_with_matrix(
        shading,
        "/Pattern cs /P scn 10 0 0.25 100 re f",
        "1 0 0 1 0 0",
    );
    let page = render_pdf_at_scale(&pdf, 8.0);
    for x in [80, 81] {
        assert_eq!(
            pixel(&page, x, 400),
            [255, 0, 0, 255],
            "lost red ramp at x={x}"
        );
    }
    assert_eq!(pixel(&page, 79, 400), [255; 4]);
    assert_eq!(pixel(&page, 82, 400), [255; 4]);
}

#[test]
fn hard_stop_preserves_constant_parameter_in_triangles_and_patches() {
    let function = b"<< /FunctionType 3 /Domain [0 1] /Bounds [0.7] /Encode [0 1 0 1] \
        /Functions [<< /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> \
                    << /FunctionType 2 /Domain [0 1] /C0 [0 1 0] /C1 [0 1 0] /N 1 >>] >>";
    let triangle = vec![0, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0];
    let mut patch = vec![
        0, 0, 0, 0, 85, 0, 170, 0, 255, 85, 255, 170, 255, 255, 255, 255, 170, 255, 85, 255, 0,
        170, 0, 85, 0,
    ];
    let mut tensor = patch.clone();
    tensor.extend_from_slice(&[85, 85, 85, 170, 170, 170, 170, 85]);
    for vertices in [&mut patch, &mut tensor] {
        vertices.extend_from_slice(&[0; 4]);
    }
    for (kind, vertices) in [(4, triangle), (6, patch), (7, tensor)] {
        let pdf = function_mesh(
            65,
            &format!("/ShadingType {kind} /BitsPerFlag 8 /Decode [0 65 0 65 0.7 1]"),
            &vertices,
            function.to_vec(),
        );
        let (_, images) = interpret_pdf(&pdf);
        let img = images.get(0).expect("mesh");
        let mut green = 0;
        for &p in img.data.as_chunks::<4>().0.iter().filter(|p| p[3] != 0) {
            assert_eq!(
                p,
                [0, 255, 0, 255],
                "Type {kind} must select the second interval"
            );
            green += 1;
        }
        assert!(green > 8_000);
    }
}

#[cfg(feature = "cpu-render")]
#[test]
fn pattern_restores_the_outer_clip_after_compositing() {
    let shading = red_axial("0 1 0", "10 10 60 70");
    let img = render_pdf(&pattern_page(
        &shading,
        "q 0 0 50 100 re W n /Pattern cs /P scn 5.5 5 85 85 re f \
         0 0 1 rg 0 0 100 20 re f Q 0 g 90 0 10 100 re f",
    ));
    // The shading's own clip leaves the green background and the shape's
    // fractional left edge intact.
    assert_eq!(pixel(&img, 30, 69), [255, 0, 0, 255]);
    assert_eq!(pixel(&img, 10, 69), [0, 255, 0, 255]);
    let edge = pixel(&img, 5, 69);
    assert!(
        (126..=129).contains(&edge[0]) && edge[1] == 255 && edge[2] == edge[0],
        "{edge:?}"
    );
    // The blue rectangle still sees the original W clip, then Q releases it.
    assert_eq!(pixel(&img, 2, 90), [0, 0, 255, 255]);
    assert_eq!(pixel(&img, 70, 90), [255; 4]);
    assert_eq!(pixel(&img, 70, 69), [255; 4]);
    assert_eq!(pixel(&img, 95, 69), [0, 0, 0, 255]);
}

#[cfg(feature = "cpu-render")]
#[test]
fn pattern_applies_shape_coverage_once_over_its_background() {
    let shading = red_axial("0 1 0", "-100 -100 200 200");
    for opacity in ["", "/Half gs"] {
        let shape = "0 0 m 100 0 l 0 100 l h f";
        let reference = render_pdf(&pattern_page(
            &shading,
            &format!("{opacity} 1 0 0 rg {shape}"),
        ));
        let img = render_pdf(&pattern_page(
            &shading,
            &format!("{opacity} /Pattern cs /P scn {shape}"),
        ));
        for x in 10..90 {
            let expected = pixel(&reference, x, x);
            let got = pixel(&img, x, x);
            assert!(expected[1] > 0 && expected[1] < 255);
            assert!(
                got.into_iter()
                    .zip(expected)
                    .all(|(a, b)| a.abs_diff(b) <= 1),
                "{opacity} at {x}: got {got:?}, expected {expected:?}"
            );
        }
    }
}

#[test]
fn pattern_background_precedes_the_bbox_clip_in_one_transparency_group() {
    use zpdf::display_list::{Paint, RenderCommand::*};
    let shading = red_axial("0 1 0", "10 10 60 70");
    let (dl, _) = interpret_pdf(&pattern_page(&shading, &format!("/Half gs {PATTERN_FILL}")));
    assert!(dl.commands.windows(6).any(|cmds| matches!(cmds, [
        PushBlendGroup { isolated: true, alpha: 0.5, .. },
        FillPath { paint: Paint::Solid(c), alpha: 1.0, .. },
        PushClip { .. },
        DrawImage(img),
        PopClip,
        PopBlendGroup,
    ] if [c.r, c.g, c.b] == [0.0, 1.0, 0.0] && img.alpha == 1.0)));
}

#[cfg(feature = "cpu-render")]
#[test]
fn malformed_pattern_background_is_ignored_as_a_whole() {
    for bg in [
        "null 0 1 0",
        "0 /bad 1 0",
        "0 /bad 1",
        "0 1 0 null",
        "0 1",
        "0 1 0 1",
    ] {
        let shading = red_axial(bg, "10 10 60 70");
        let img = render_pdf(&pattern_page(&shading, PATTERN_FILL));
        assert_eq!(pixel(&img, 4, 79), [255; 4], "malformed [{bg}]");
        assert_eq!(pixel(&img, 35, 79), [255, 0, 0, 255]);
    }
}

#[cfg(feature = "cpu-render")]
#[test]
fn skewed_pattern_bbox_has_the_same_edge_coverage_as_vector_clipped_sh() {
    let axial = red_axial("0 1 0", "10 10 60 70");
    let mut mesh = b"<< /ShadingType 4 /ColorSpace /DeviceRGB /BitsPerCoordinate 8 \
        /BitsPerComponent 8 /BitsPerFlag 8 /Decode [0 100 0 100 0 1 0 1 0 1] \
        /BBox [10 10 60 70] /Background [0 1 0] /Length 18 >>\nstream\n"
        .to_vec();
    mesh.extend_from_slice(&[
        0, 0, 0, 255, 0, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 255, 0, 0,
    ]);
    mesh.extend_from_slice(b"\nendstream");
    for shading in [axial, mesh] {
        // At 4x zoom the edge x = 10 + y/2 runs through the interior of
        // pixel (80,319). Coverage must come from the final device clip.
        let reference = render_pdf_at_scale(
            &pattern_page(
                &shading,
                "0 1 0 rg 0 0 100 100 re f q 1 0 0.5 1 0 0 cm /Sh sh Q",
            ),
            4.0,
        );
        let pattern = render_pdf_at_scale(&pattern_page(&shading, PATTERN_FILL), 4.0);
        let edge = pixel(&reference, 80, 319);
        assert!(edge[0] > 0 && edge[1] > 0 && edge[2] == 0, "{edge:?}");
        for x in 77..85 {
            assert_eq!(pixel(&pattern, x, 319), pixel(&reference, x, 319), "x={x}");
        }
    }
}

#[cfg(feature = "cpu-render")]
#[test]
fn shading_pattern_strokes_use_stroke_alpha_and_preserve_fill_opacity() {
    // A normal stroke and an anisotropic stroke expanded into an outline.
    // The blue fill afterwards must still use the original nonstroking /ca.
    let strokes = "/Pattern CS /P SCN 6 w 8 20 m 92 20 l S \
                   4 0 0 1 0 0 cm 2 40 m 23 40 l S \
                   0 0 1 rg 8 75 4 10 re f";
    let disjoint = red_axial("0 1 0", "200 200 300 300");
    let hidden = render_pdf(&pattern_page(
        &disjoint,
        &format!("/HideStroke gs {strokes}"),
    ));
    for y in [79, 59] {
        assert_eq!(pixel(&hidden, 40, y), [255; 4], "zero /CA at y={y}");
    }
    assert_eq!(pixel(&hidden, 40, 20), [0, 0, 255, 255]);

    for bg in ["0 1 0", ""] {
        let shading = red_axial(bg, "10 10 60 70");
        let img = render_pdf(&pattern_page(
            &shading,
            &format!("/HalfStroke gs {strokes}"),
        ));
        for y in [79, 59] {
            let red = pixel(&img, 40, y);
            assert!(
                red[0] == 255 && (126..=129).contains(&red[1]) && red[1] == red[2],
                "{red:?}"
            );
            let outside = pixel(&img, 12, y);
            if bg.is_empty() {
                assert_eq!(outside, [255; 4]);
            } else {
                assert_eq!(outside, [red[1], 255, red[1], 255]);
            }
        }
        assert_eq!(pixel(&img, 40, 20), [255; 4], "fill /ca must remain zero");
    }
}

#[cfg(feature = "cpu-render")]
#[test]
fn shading_pattern_applies_opacity_once_and_preserves_background_for_empty_bbox() {
    for bbox in ["10 10 60 70", "10 10 10 70", "200 200 300 300"] {
        let shading = red_axial("0 1 0", bbox);
        let img = render_pdf(&pattern_page(&shading, &format!("/Half gs {PATTERN_FILL}")));
        let bg = pixel(&img, 4, 79);
        assert!(
            bg[1] == 255 && (126..=129).contains(&bg[0]) && bg[0] == bg[2],
            "{bg:?}"
        );
        let center = pixel(&img, 35, 79);
        if bbox == "10 10 60 70" {
            assert!(
                center[0] == 255 && (126..=129).contains(&center[1]) && center[1] == center[2],
                "{center:?}"
            );
        } else {
            assert_eq!(center, bg);
        }
    }
}

#[cfg(feature = "cpu-render")]
fn pixel(img: &zpdf::cpu::RenderedPage, x: u32, y: u32) -> [u8; 4] {
    let o = ((y * img.width + x) * 4) as usize;
    [
        img.data[o],
        img.data[o + 1],
        img.data[o + 2],
        img.data[o + 3],
    ]
}

#[cfg(feature = "cpu-render")]
#[test]
fn mesh_shading_interpolates_function_parameter_preserving_stitched_green_band() {
    // Type 4 free-form Gouraud triangle mesh with a Type 3 stitching function:
    //   t = 0.0 -> red   (1, 0, 0)
    //   t = 0.5 -> green (0, 1, 0)
    //   t = 1.0 -> blue  (0, 0, 1)
    // Triangle vertices:
    //   v0 = (0, 0),    t = 0.0
    //   v1 = (100, 0),  t = 1.0
    //   v2 = (0, 100),  t = 0.0
    // Along y = 10, x = 50 has t ≈ 0.5 -> MUST be green (not purple from
    // interpolating red and blue vertex RGBs!).
    // Each vertex record (BitsPerFlag=8, BitsPerCoordinate=8, BitsPerComponent=8):
    //   [flag, x_raw, y_raw, t_raw]
    let mesh_bytes: [u8; 12] = [
        0, 0, 0, 0, // v0: (0, 0), t = 0.0
        0, 255, 0, 255, // v1: (100, 0), t = 1.0
        0, 0, 255, 0, // v2: (0, 100), t = 0.0
    ];

    let content = b"/Sh1 sh";
    let mut sh_obj = format!(
        "<< /ShadingType 4 /ColorSpace /DeviceRGB \
            /BitsPerCoordinate 8 /BitsPerComponent 8 /BitsPerFlag 8 \
            /Decode [0 100 0 100 0 1] /Function 6 0 R /Length {} >>\nstream\n",
        mesh_bytes.len()
    )
    .into_bytes();
    sh_obj.extend_from_slice(&mesh_bytes);
    sh_obj.extend_from_slice(b"\nendstream");

    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Shading << /Sh1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
        format!("<< /Length {} >>\nstream\n{}\nendstream", content.len(), std::str::from_utf8(content).unwrap()).into_bytes(),
        sh_obj,
        // Stitching function: [0, 0.5] red->green, [0.5, 1] green->blue.
        b"<< /FunctionType 3 /Domain [0 1] /Bounds [0.5] /Encode [0 1 0 1] /Functions [7 0 R 8 0 R] >>".to_vec(),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 1 0] /N 1 >>".to_vec(),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [0 1 0] /C1 [0 0 1] /N 1 >>".to_vec(),
    ];

    let img = render_pdf(&assemble_pdf(&objects));

    // Near v0 (page (4, 4) -> pixel (4, 96)): red.
    let p_red = pixel(&img, 4, 96);
    assert!(
        p_red[0] > 200 && p_red[1] < 40 && p_red[2] < 20,
        "near t=0 vertex should be red, got {p_red:?}"
    );
    // Midpoint x=50, y=5 (page (50, 5) -> pixel (50, 95)): t ≈ 0.5 -> green!
    let p_green = pixel(&img, 50, 95);
    assert!(
        p_green[1] > 220 && p_green[0] < 40 && p_green[2] < 40,
        "midpoint t=0.5 must evaluate stitched function to green (not purple), got {p_green:?}"
    );
    // Near v1 (page (94, 2) -> pixel (94, 98)): blue.
    let p_blue = pixel(&img, 94, 98);
    assert!(
        p_blue[2] > 200 && p_blue[0] < 20 && p_blue[1] < 40,
        "near t=1 vertex should be blue, got {p_blue:?}"
    );
}

#[cfg(feature = "cpu-render")]
#[test]
fn shading_bbox_clips_and_background_applies_only_to_pattern_not_sh() {
    // Axial shading from x=20 to x=60 (red -> blue, Extend=[false false]),
    // with /BBox [10 10 80 80] and /Background [0 1 0] (pure green).
    // 1. Painted directly via `sh`:
    //    - Inside shading [20..60] x [10..80]: red->blue gradient.
    //    - Outside shading [65..75] (inside BBox) AND [5..8] (outside BBox):
    //      MUST stay white page background (NOT green: `sh` ignores /Background).
    // 2. Painted as a PatternType 2 fill over [0..100] x [0..100]:
    //    - Inside shading [20..60] x [10..80]: red->blue gradient.
    //    - Inside BBox but outside unextended shading (x=70, y=50): green (/Background).
    //    - Outside BBox (x=5, y=50 and x=90, y=50): green (/Background).
    let make_pdf = |content: &str| -> Vec<u8> {
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Shading << /Sh1 5 0 R >> /Pattern << /P1 6 0 R >> >> /Contents 4 0 R >>".to_vec(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).into_bytes(),
            b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [20 50 60 50] /Extend [false false] /BBox [10 10 80 80] /Background [0 1 0] /Function 7 0 R >>".to_vec(),
            b"<< /Type /Pattern /PatternType 2 /Shading 5 0 R >>".to_vec(),
            b"<< /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >>".to_vec(),
        ];
        assemble_pdf(&objects)
    };

    // Case 1: `sh` operator (ignores /Background, clips to /BBox).
    let img_sh = render_pdf(&make_pdf("/Sh1 sh"));
    // Inside shading + inside BBox (x=25, y=50): mostly red.
    let sh_in = pixel(&img_sh, 25, 50);
    assert!(
        sh_in[0] > 180 && sh_in[1] < 20,
        "sh inside shading should be red-ish, got {sh_in:?}"
    );
    // Inside shading X [20..60], but outside /BBox Y [10..80] (page y=5 -> pixel y=95): white!
    assert_eq!(
        pixel(&img_sh, 40, 95),
        [255, 255, 255, 255],
        "sh must clip to /BBox and leave outside white"
    );
    // Inside BBox, outside unextended axial shading (x=70, y=50): white (NOT green!).
    assert_eq!(
        pixel(&img_sh, 70, 50),
        [255, 255, 255, 255],
        "sh must ignore /Background"
    );

    // Case 2: Shading pattern fill over [0..100] x [0..100] (applies /Background + /BBox).
    let img_pat = render_pdf(&make_pdf("/Pattern cs /P1 scn 0 0 100 100 re f"));
    // Inside shading + inside BBox (x=25, y=50): mostly red.
    let pat_in = pixel(&img_pat, 25, 50);
    assert!(
        pat_in[0] > 180 && pat_in[1] < 20,
        "pattern inside shading should be red-ish, got {pat_in:?}"
    );
    // Inside BBox, outside unextended shading (x=70, y=50): green (/Background)!
    assert_eq!(
        pixel(&img_pat, 70, 50),
        [0, 255, 0, 255],
        "pattern fill outside unextended shading must paint /Background green"
    );
    // Outside /BBox Y [10..80] (x=40, pixel y=95): green (/Background), NOT the shading!
    assert_eq!(
        pixel(&img_pat, 40, 95),
        [0, 255, 0, 255],
        "pattern fill outside /BBox must clip shading and paint /Background green"
    );
    // Outside /BBox X [10..80] (x=5, y=50): green (/Background)!
    assert_eq!(
        pixel(&img_pat, 5, 50),
        [0, 255, 0, 255],
        "pattern fill at x=5 outside /BBox must paint /Background green"
    );
}
