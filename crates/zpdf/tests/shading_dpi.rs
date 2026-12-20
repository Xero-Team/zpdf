//! Regression tests for Issue #163: DPI-aware shading rasterization and
//! shading-bounds intersection (ISO 32000-1 §8.7.4).

#![cfg(feature = "cpu-render")]

use zpdf::cpu::CpuRenderer;
use zpdf::display_list::RenderCommand;
use zpdf::{
    ContentInterpreter, ImageCache, PageInterpretOptions, ParseLimits, PdfDocument, RenderBackend,
};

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

fn stream_obj(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

/// Page-size (612×792 pt) axial shading with a hard colour stop at `stop` in
/// `(0, 1)`: pure red for `t < stop`, pure blue for `t >= stop`.
fn hard_stop_axial_pdf(stop: f64, extend_start: bool) -> Vec<u8> {
    // Leave 0.01 pt uncovered for raster tests. This requires the fallback
    // without moving the first pixel center outside the ramp at 300 DPI.
    let shading_dict = format!(
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0.01 0 612 0] /Extend [{extend_start} true] \
         /Function << /FunctionType 3 /Domain [0 1] /Bounds [{stop}] /Encode [0 1 0 1] \
         /Functions [ \
           << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> \
           << /FunctionType 2 /Domain [0 1] /C0 [0 0 1] /C1 [0 0 1] /N 1 >> \
         ] >> >>"
    );
    shading_page(shading_dict.into_bytes())
}

fn shading_page(shading: Vec<u8>) -> Vec<u8> {
    shading_page_with_box(shading, "0 0 612 792", b"/Sh1 sh")
}

fn shading_page_with_box(shading: Vec<u8>, media_box: &str, content: &[u8]) -> Vec<u8> {
    assemble_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] /Contents 4 0 R \
          /Resources << /Shading << /Sh1 5 0 R >> >> >>"
        )
        .into_bytes(),
        stream_obj("", content),
        shading,
    ])
}

/// 612×792 pt page with a small 40×40 pt Type 4 Gouraud mesh drawn via `sh`
/// with no clip path.
fn small_mesh_pdf(triangle_count: usize) -> Vec<u8> {
    // 3 vertices (flag = 0) covering (100, 100), (140, 100), (100, 140) in red.
    // Decode: x in [0, 612], y in [0, 792], r/g/b in [0, 1], 16-bit coords, 8-bit comps.
    let enc_x = |x: f64| -> [u8; 2] { ((x / 612.0 * 65535.0).round() as u16).to_be_bytes() };
    let enc_y = |y: f64| -> [u8; 2] { ((y / 792.0 * 65535.0).round() as u16).to_be_bytes() };
    let mut mesh = Vec::new();
    for (x, y) in [(100.0, 100.0), (140.0, 100.0), (100.0, 140.0)] {
        mesh.push(0u8); // edge flag
        mesh.extend_from_slice(&enc_x(x));
        mesh.extend_from_slice(&enc_y(y));
        mesh.extend_from_slice(&[255, 0, 0]); // solid red
    }
    let mesh_dict = "/ShadingType 4 /ColorSpace /DeviceRGB \
        /BitsPerCoordinate 16 /BitsPerComponent 8 /BitsPerFlag 8 \
        /Decode [0 612 0 792 0 1 0 1 0 1]";
    shading_page(stream_obj(mesh_dict, &mesh.repeat(triangle_count)))
}

fn red_lattice(rows: impl IntoIterator<Item = [(u16, u16); 2]>, decode: &str) -> Vec<u8> {
    let mut data = Vec::new();
    for row in rows {
        for (x, y) in row {
            data.extend_from_slice(&x.to_be_bytes());
            data.extend_from_slice(&y.to_be_bytes());
            data.extend_from_slice(&[255, 0, 0]);
        }
    }
    stream_obj(
        &format!(
            "/ShadingType 5 /ColorSpace /DeviceRGB /VerticesPerRow 2 \
             /BitsPerCoordinate 16 /BitsPerComponent 8 /Decode [{decode} 0 1 0 1 0 1]"
        ),
        &data,
    )
}

fn axial_with_limits(limits: ParseLimits, scale: f32) -> zpdf::InterpretedPage {
    let doc = PdfDocument::open_with_limits(hard_stop_axial_pdf(0.5, false), limits).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(scale);
    zpdf::interpret_page(&doc, 0, opts).unwrap()
}

#[test]
fn shading_can_use_the_last_allowed_operator() {
    let page = axial_with_limits(
        ParseLimits {
            max_page_operators: 1,
            ..Default::default()
        },
        0.25,
    );
    page.ensure_complete().unwrap();
    assert_eq!(page.stats.operators_executed, 1);
    assert!(matches!(
        page.display_list.commands.as_slice(),
        [RenderCommand::DrawImage(_)]
    ));
}

#[test]
fn extended_axial_stays_native_under_dpi_limits_and_cpu_coverage_thresholds() {
    let limits = ParseLimits {
        max_page_operators: 1,
        max_image_cache_bytes: 0,
        ..Default::default()
    };
    let doc = PdfDocument::open_with_limits(hard_stop_axial_pdf(0.5, true), limits).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(300.0 / 72.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    assert_eq!(page.stats.shading_rasters, 0);
    assert!(page.images.is_empty());
    assert!(matches!(
        page.display_list.commands.as_slice(),
        [RenderCommand::FillPath {
            paint: zpdf::display_list::Paint::Gradient(_),
            ..
        }]
    ));
    let render = |threshold| {
        CpuRenderer::new()
            .with_aliasing_threshold(Some(threshold))
            .render_display_list(&page.display_list, 1.0)
            .unwrap()
    };
    let painted = render(127);
    let row = painted.data.as_chunks::<4>().0;
    assert_eq!(row[305], [255, 0, 0, 255]);
    assert_eq!(row[306], [0, 0, 255, 255]);
    // Coverage must exceed the threshold, even for a native shader.
    assert!(render(255).data.iter().all(|&v| v == 255));
}

#[test]
fn over_budget_mesh_stops_repeated_scans_without_a_clock() {
    let doc = PdfDocument::open(small_mesh_pdf(100)).unwrap();
    let page = doc.page(0).unwrap();
    let mut images = ImageCache::new();
    let (dl, stats) = ContentInterpreter::new(page.effective_box())
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .with_shading_scale(1.0)
        .interpret_with_stats(b"/Sh1 sh /Sh1 sh");
    assert_eq!(stats.operators_executed, 1);
    assert!(stats.diagnostics.resource_limit_reached);
    assert!(!stats.diagnostics.time_limit_reached);
    assert!(dl.commands.is_empty() && images.is_empty());
}

#[test]
fn expired_shading_deadline_is_reported_at_eof() {
    for extend in [false, true] {
        let doc = PdfDocument::open(hard_stop_axial_pdf(0.5, extend)).unwrap();
        let page = doc.page(0).unwrap();
        let mut images = ImageCache::new();
        let (dl, stats) = ContentInterpreter::new(page.effective_box())
            .with_document(doc.file(), &page.resources)
            .with_images(&mut images)
            .with_shading_scale(8.0)
            .with_deadline(zpdf::time::Instant::now())
            .interpret_with_stats(b"/Sh1 sh");
        assert!(stats.diagnostics.time_limit_reached);
        assert!(!stats.diagnostics.resource_limit_reached);
        assert_eq!(stats.shading_rasters, 0);
        assert!(dl.commands.is_empty() && images.is_empty());
    }
}

#[test]
fn high_dpi_shading_fits_the_image_cache_before_rasterizing() {
    let limit = 8 << 20;
    let page = axial_with_limits(
        ParseLimits {
            max_image_cache_bytes: limit,
            ..Default::default()
        },
        300.0 / 72.0,
    );
    page.ensure_complete().unwrap();
    assert!(!page.images.is_partial());
    let [RenderCommand::DrawImage(draw)] = page.display_list.commands.as_slice() else {
        panic!("expected one downscaled shading");
    };
    let img = page.images.get(draw.image_id).unwrap();
    assert!(page.images.bytes_used() <= limit);
    assert!(img.height > 768 && img.height < 3300);
    assert!((f64::from(img.width) / f64::from(img.height) - 612.0 / 792.0).abs() < 0.001);
}

#[test]
fn shading_without_room_for_one_pixel_reports_the_limit_before_rasterizing() {
    let page = axial_with_limits(
        ParseLimits {
            max_image_cache_bytes: 3,
            ..Default::default()
        },
        0.25,
    );
    assert!(page.stats.diagnostics.resource_limit_reached);
    assert!(page.images.is_partial());
    assert_eq!(page.stats.shading_rasters, 0);
    assert_eq!(page.images.bytes_used(), 0);
    assert!(page.display_list.commands.is_empty());
}

#[test]
fn cropped_mesh_keeps_the_device_row_and_both_clips() {
    use RenderCommand::{DrawImage, PopClip, PushClip};

    for (origin, bbox, content) in [
        (0.0, "", "/Sh1 sh"),
        (
            0.5,
            "/BBox [61.25 99 108.75 103]",
            "q 75.25 97 50 9 re W n /Sh1 sh Q",
        ),
    ] {
        let mut data = Vec::new();
        for y in [0, 255] {
            for x in [0, 255] {
                data.extend_from_slice(&[x, y, 255, 0, 0]);
            }
        }
        let mesh = stream_obj(
            &format!(
                "/ShadingType 5 /ColorSpace /DeviceRGB /VerticesPerRow 2 \
                /BitsPerCoordinate 8 /BitsPerComponent 8 {bbox} \
                /Decode [{} {} {} {} 0 1 0 1 0 1]",
                50.0 + origin,
                130.0 + origin,
                100.125 + origin,
                100.875 + origin
            ),
            &data,
        );
        let media = format!("{origin} {origin} {} {}", 200.0 + origin, 200.0 + origin);
        let doc =
            PdfDocument::open(shading_page_with_box(mesh, &media, content.as_bytes())).unwrap();
        let mut opts = PageInterpretOptions::default();
        opts.shading_scale = Some(1.0);
        let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
        page.ensure_complete().unwrap();
        let pixels = CpuRenderer::new()
            .with_images(&page.images)
            .render_display_list(&page.display_list, 1.0)
            .unwrap();
        let pixel = |x: usize, y: usize| pixels.data.as_chunks::<4>().0[y * 200 + x];
        // Row 99 is centered at page y = origin + 100.5.
        assert_eq!(pixel(90, 99), [255, 0, 0, 255]);
        assert_eq!(pixel(90, 98), [255; 4]);
        assert_eq!(pixel(90, 100), [255; 4]);
        if !bbox.is_empty() {
            assert_eq!(pixel(65, 99), [255; 4], "outside the path clip");
            assert_eq!(pixel(115, 99), [255; 4], "outside the shading BBox");
            let [PushClip { path, .. }, PushClip { path: bbox, .. }, DrawImage(draw), PopClip, PopClip] =
                page.display_list.commands.as_slice()
            else {
                panic!("expected the path clip and shading BBox around the mesh");
            };
            assert!(path.points().iter().any(|pt| pt.x == 75.25));
            assert!(bbox.points().iter().any(|pt| pt.x == 108.75));
            assert_eq!((draw.transform.e, draw.transform.f), (74.5, 98.5));
        }
    }
}

#[test]
fn fractional_axial_clips_keep_the_device_column() {
    for (bbox, content) in [
        ("/BBox [0.5 0 100.5 100]", "/Sh1 sh"),
        ("", "q 0.5 0 100 100 re W n /Sh1 sh Q"),
    ] {
        let axial = format!(
            "<< /ShadingType 2 /ColorSpace /DeviceRGB {bbox} /Coords [50.125 0 50.875 0] \
             /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> >>"
        );
        let doc = PdfDocument::open(shading_page_with_box(
            axial.into_bytes(),
            "0 0 200 200",
            content.as_bytes(),
        ))
        .unwrap();
        let mut opts = PageInterpretOptions::default();
        opts.shading_scale = Some(1.0);
        let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
        page.ensure_complete().unwrap();
        let [RenderCommand::PushClip { path, .. }, RenderCommand::DrawImage(draw), RenderCommand::PopClip] =
            page.display_list.commands.as_slice()
        else {
            panic!("expected a clipped axial shading");
        };
        assert!(path.points().iter().any(|p| p.x == 0.5));
        assert!(path.points().iter().any(|p| p.x == 100.5));
        let img = page.images.get(draw.image_id).unwrap();
        assert_eq!((draw.transform.e, img.width, img.height), (0.0, 101, 100));
        let pixels = img.data.as_chunks::<4>().0;
        for row in pixels.as_chunks::<101>().0 {
            assert_eq!(row[50], [255, 0, 0, 255]);
            assert_eq!(row.iter().filter(|p| p[3] != 0).count(), 1);
        }
    }
}

#[test]
fn translated_tiling_cell_keeps_its_shading_grid() {
    for scale in [None, Some(2.0)] {
        for (zoom, shift) in [(1, 0), (1, 100), (2, 200)] {
            let pattern = stream_obj(
                &format!(
                    "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
                     /BBox [0 0 100 100] /XStep 100 /YStep 100 /Matrix [{zoom} 0 0 {zoom} {shift} 0] \
                     /Resources << /Shading << /Sh1 6 0 R >> >>"
                ),
                b"/Sh1 sh",
            );
            let mesh = red_lattice(
                [[(0, 0), (65535, 0)], [(0, 65535), (65535, 65535)]],
                "25 65 50.0625 50.4375",
            );
            let doc = PdfDocument::open(assemble_pdf(&[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
                    /Resources << /Pattern << /P1 5 0 R >> >> >>"
                    .to_vec(),
                stream_obj("", b"/Pattern cs /P1 scn 0 0 200 200 re f"),
                pattern,
                mesh,
            ]))
            .unwrap();
            let mut opts = PageInterpretOptions::default();
            opts.shading_scale = scale;
            let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
            page.ensure_complete().unwrap();
            let pixels = CpuRenderer::new()
                .with_images(&page.images)
                .render_display_list(&page.display_list, 2.0)
                .unwrap();
            // Four 80×1 strips at 1× or one 160×2 strip in the magnified cell.
            let red = pixels
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| **p == [255, 0, 0, 255])
                .count();
            assert_eq!(red, 320, "scale {scale:?}, shift {shift}");
        }
    }
}

#[test]
fn single_pixel_thumbnail_fan_can_share_a_vertex() {
    // Coordinates are in eighths of a point. All 80 bounding boxes include
    // the common center at (102,102) but only one triangle owns that sample.
    let mut data = Vec::new();
    for edge in 0..4 {
        let point = |i: u16| match edge {
            0 => (806 + i, 806),
            1 => (826, 806 + i),
            2 => (826 - i, 826),
            _ => (806, 826 - i),
        };
        for i in 0..20 {
            for (x, y) in [(816, 816), point(i), point(i + 1)] {
                data.push(0);
                data.extend_from_slice(&x.to_be_bytes());
                data.extend_from_slice(&y.to_be_bytes());
                data.extend_from_slice(&[255, 0, 0]);
            }
        }
    }
    let mesh = stream_obj(
        "/ShadingType 4 /ColorSpace /DeviceRGB /BitsPerFlag 8 \
         /BitsPerCoordinate 16 /BitsPerComponent 8 /Decode [0 8191.875 0 8191.875 0 1 0 1 0 1]",
        &data,
    );
    let doc = PdfDocument::open(shading_page_with_box(mesh, "0 0 200 200", b"/Sh1 sh")).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(0.25);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    let [RenderCommand::DrawImage(draw)] = page.display_list.commands.as_slice() else {
        panic!("expected the fan to paint a single pixel");
    };
    let img = page.images.get(draw.image_id).unwrap();
    assert_eq!((img.width, img.height), (1, 1));
    assert_eq!(img.data, [255, 0, 0, 255]);
}

#[test]
fn finite_crops_keep_device_and_legacy_sample_centers() {
    let radial = b"<< /ShadingType 3 /ColorSpace /DeviceRGB \
        /Coords [25 50.25 0.1875 65 50.25 0.1875] \
        /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> >>";
    let mesh = red_lattice(
        [[(0, 0), (65535, 0)], [(0, 65535), (65535, 65535)]],
        "25 65 50.0625 50.4375",
    );
    for shading in [radial.to_vec(), mesh] {
        let doc =
            PdfDocument::open(shading_page_with_box(shading, "0 0 200 200", b"/Sh1 sh")).unwrap();
        for scale in [Some(2.0), None] {
            let mut opts = PageInterpretOptions::default();
            opts.shading_scale = scale;
            let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
            page.ensure_complete().unwrap();
            let pixels = CpuRenderer::new()
                .with_images(&page.images)
                .render_display_list(&page.display_list, 2.0)
                .unwrap();
            // Both the 144 DPI grid and the legacy 400×400 raster sample y=50.25.
            let pixel = |row: usize| pixels.data.as_chunks::<4>().0[row * 400 + 90];
            assert_eq!(pixel(299), [255, 0, 0, 255], "scale {scale:?}");
            assert_eq!(pixel(298), [255; 4]);
            assert_eq!(pixel(300), [255; 4]);
        }
    }
}

#[test]
fn legacy_crop_uses_the_rounded_grid_of_the_original_clip() {
    // Before geometry cropping this 800×251 pt clip produced 768×241 pixels.
    let pitch_x = 800.0 / 768.0;
    let pitch_y = 251.0 / 241.0;
    let y = 261.0 - 30.5 * pitch_y;
    let mesh = red_lattice(
        [[(0, 0), (65535, 0)], [(0, 65535), (65535, 65535)]],
        &format!("250 290 {} {}", y - 0.125, y + 0.125),
    );
    let doc = PdfDocument::open(shading_page_with_box(
        mesh,
        "0 0 1100 450",
        b"q 100.25 10 800 251 re W n /Sh1 sh Q",
    ))
    .unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = None;
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    let draw = page
        .display_list
        .commands
        .iter()
        .find_map(|cmd| match cmd {
            RenderCommand::DrawImage(d) => Some(d),
            _ => None,
        })
        .unwrap();
    let img = page.images.get(draw.image_id).unwrap();
    let m = draw.transform;
    assert!((m.a - pitch_x * f64::from(img.width)).abs() < 1e-9);
    assert!((m.d - pitch_y * f64::from(img.height)).abs() < 1e-9);
    let left = (m.e - 100.25) / pitch_x;
    assert!((left - left.round()).abs() < 1e-9);
    let row = img
        .data
        .chunks_exact(img.width as usize * 4)
        .position(|row| row.contains(&255))
        .unwrap();
    assert!((m.f + m.d - (row as f64 + 0.5) * pitch_y - y).abs() < 1e-9);
}

#[test]
fn lattice_with_opposite_windings_has_no_diagonal_seam() {
    for (low, high) in [(0, 65535), (65535, 0)] {
        let mesh = red_lattice(
            [[(0, low), (65535, low)], [(0, high), (65535, high)]],
            "50 130 50.25 90.25",
        );
        let doc =
            PdfDocument::open(shading_page_with_box(mesh, "0 0 200 200", b"/Sh1 sh")).unwrap();
        let mut opts = PageInterpretOptions::default();
        opts.shading_scale = Some(1.0);
        let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
        page.ensure_complete().unwrap();
        let pixels = CpuRenderer::new()
            .with_images(&page.images)
            .render_display_list(&page.display_list, 1.0)
            .unwrap();
        for y in 110..150 {
            for x in 50..130 {
                assert_eq!(
                    pixels.data.as_chunks::<4>().0[y * 200 + x],
                    [255, 0, 0, 255],
                    "gap at {x},{y}"
                );
            }
        }
    }
}

#[test]
fn diagonal_lattice_fits_the_cropped_scan_budget() {
    let mesh = red_lattice(
        (0..=50).map(|i| [(50, 50 + i), (250, 200 + i)]),
        "0 65535 0 65535",
    );
    let doc = PdfDocument::open(shading_page_with_box(mesh, "0 0 300 300", b"/Sh1 sh")).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    let [RenderCommand::DrawImage(draw)] = page.display_list.commands.as_slice() else {
        panic!("expected a single diagonal strip");
    };
    let img = page.images.get(draw.image_id).unwrap();
    assert_eq!((img.width, img.height), (208, 208));
    let red = img
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| **p == [255, 0, 0, 255])
        .count();
    assert_eq!(red, 200 * 50);
}

#[test]
fn high_dpi_diagonal_mesh_fits_by_reducing_resolution() {
    // Four disjoint triangles. At 8× their boxes cost 184,320,000 samples,
    // above the absolute scan limit but well under the overlap limit.
    let mesh = red_lattice(
        (0..=2).map(|i| [(0, 50 * i), (900, 800 + 50 * i)]),
        "0 65535 0 65535",
    );
    let doc = PdfDocument::open(shading_page_with_box(mesh, "0 0 900 900", b"/Sh1 sh")).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(8.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    let [RenderCommand::DrawImage(draw)] = page.display_list.commands.as_slice() else {
        panic!("missing diagonal mesh");
    };
    let image = page.images.get(draw.image_id).unwrap();
    assert_eq!(image.width, image.height);
    assert!((768..7200).contains(&image.width));
    assert_eq!((draw.transform.a, draw.transform.d), (900.0, 900.0));
    let center = (image.height / 2 * image.width + image.width / 2) as usize;
    assert_eq!(image.data.as_chunks::<4>().0[center], [255, 0, 0, 255]);
}

#[test]
fn thumbnail_keeps_dense_type5_mesh_after_cropping() {
    // The 32 × 32 cells cover four device pixels per side at 18 DPI.
    // Most of the 2,048 triangles contain no sample centers.
    let mut data = Vec::new();
    for y in 0..=32u32 {
        for x in 0..=32u32 {
            for coord in [x, y] {
                data.extend_from_slice(&((coord * 65535 / 32) as u16).to_be_bytes());
            }
            data.extend_from_slice(&[255, 0, 0]);
        }
    }
    let mesh = stream_obj(
        "/ShadingType 5 /ColorSpace /DeviceRGB /VerticesPerRow 33 \
         /BitsPerCoordinate 16 /BitsPerComponent 8 /Decode [100 116 100 116 0 1 0 1 0 1]",
        &data,
    );
    let doc = PdfDocument::open(shading_page(mesh)).unwrap();
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(18.0 / 72.0);
    let page = zpdf::interpret_page(&doc, 0, opts).unwrap();
    page.ensure_complete().unwrap();
    let [RenderCommand::DrawImage(draw)] = page.display_list.commands.as_slice() else {
        panic!("missing thumbnail mesh");
    };
    let img = page.images.get(draw.image_id).unwrap();
    // Snapping the padded crop outwards adds one transparent pixel per edge.
    assert_eq!((img.width, img.height), (6, 6));
    for (i, pixel) in img.data.as_chunks::<4>().0.iter().enumerate() {
        let inside = (1..5).contains(&(i % 6)) && (1..5).contains(&(i / 6));
        assert_eq!(*pixel, if inside { [255, 0, 0, 255] } else { [0; 4] });
    }
}

#[test]
fn hard_stop_at_300_dpi_is_at_most_one_device_pixel_wide() {
    let scale = 300.0_f32 / 72.0;

    for stop in [0.5_f64, 0.37_f64] {
        let doc = PdfDocument::open(hard_stop_axial_pdf(stop, false)).expect("open pdf");
        let mut opts = PageInterpretOptions::default();
        opts.shading_scale = Some(scale);
        let page = zpdf::interpret_page(&doc, 0, opts).expect("interpret");

        // The admitted shading raster must match the 300 DPI page dimensions
        // (2550×3300) rather than being capped at 768 px on the long side.
        let mut image_dims = Vec::new();
        for cmd in &page.display_list.commands {
            if let RenderCommand::DrawImage(draw) = cmd {
                let img = page.images.get(draw.image_id).expect("shading image");
                image_dims.push((img.width, img.height));
            }
        }
        assert_eq!(
            image_dims,
            vec![(2550, 3300)],
            "300 DPI page-size shading must rasterize at full device resolution"
        );

        let rendered = CpuRenderer::new()
            .with_fonts(&page.fonts)
            .with_images(&page.images)
            .render_display_list(&page.display_list, scale)
            .expect("render at 300 dpi");
        assert_eq!((rendered.width, rendered.height), (2550, 3300));

        // Sample the middle scanline and count pixels that are neither pure red
        // nor pure blue (the transition band across the hard stop).
        let row = (rendered.height / 2) as usize;
        let stride = rendered.width as usize * 4;
        let mut red_count = 0usize;
        let mut blue_count = 0usize;
        let mut transition_pixels = 0usize;
        for x in 0..rendered.width as usize {
            let o = row * stride + x * 4;
            let (r, g, b) = (rendered.data[o], rendered.data[o + 1], rendered.data[o + 2]);
            if r >= 250 && g <= 5 && b <= 5 {
                red_count += 1;
            } else if b >= 250 && g <= 5 && r <= 5 {
                blue_count += 1;
            } else {
                transition_pixels += 1;
            }
        }
        assert!(red_count > 500, "expected red side for stop={stop}");
        assert!(blue_count > 500, "expected blue side for stop={stop}");
        assert!(
            transition_pixels <= 1,
            "hard stop at 300 DPI (stop={stop}) must be at most 1 device px wide, got {transition_pixels}"
        );
    }
}

#[test]
fn small_mesh_intersects_with_geometry_bounds_instead_of_full_page() {
    let doc = PdfDocument::open(small_mesh_pdf(1)).expect("open mesh pdf");
    let mut opts = PageInterpretOptions::default();
    opts.shading_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).expect("interpret mesh");

    let mut image_dims = Vec::new();
    for cmd in &page.display_list.commands {
        if let RenderCommand::DrawImage(draw) = cmd {
            let img = page.images.get(draw.image_id).expect("mesh image");
            image_dims.push((img.width, img.height));
        }
    }
    assert_eq!(image_dims.len(), 1);
    let (w, h) = image_dims[0];
    assert!(
        w <= 64 && h <= 64,
        "40×40 pt mesh on a 612×792 pt page must intersect with mesh bounds, got {w}×{h}"
    );

    let rendered = CpuRenderer::new()
        .with_fonts(&page.fonts)
        .with_images(&page.images)
        .render_display_list(&page.display_list, 1.0)
        .expect("render mesh");
    let px = |x: u32, y_pdf: u32| -> [u8; 4] {
        let row = rendered.height - 1 - y_pdf;
        let o = ((row * rendered.width + x) * 4) as usize;
        [
            rendered.data[o],
            rendered.data[o + 1],
            rendered.data[o + 2],
            rendered.data[o + 3],
        ]
    };
    let inside = px(110, 110);
    assert!(
        inside[0] > 240 && inside[1] < 15 && inside[2] < 15,
        "mesh interior should be red, got {inside:?}"
    );
    let outside = px(300, 300);
    assert_eq!(
        outside,
        [255, 255, 255, 255],
        "outside mesh should be white"
    );
}

#[test]
fn thumbnail_scale_shrinks_shading_raster_to_device_footprint() {
    let doc = PdfDocument::open(hard_stop_axial_pdf(0.5, false)).expect("open pdf");
    let mut legacy_opts = PageInterpretOptions::default();
    legacy_opts.shading_scale = None;
    let legacy = zpdf::interpret_page(&doc, 0, legacy_opts).expect("legacy interpret");

    let mut thumb_opts = PageInterpretOptions::default();
    thumb_opts.shading_scale = Some(0.25);
    let thumb = zpdf::interpret_page(&doc, 0, thumb_opts).expect("thumbnail interpret");

    let pixels_of = |page: &zpdf::InterpretedPage| -> u64 {
        page.display_list
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                RenderCommand::DrawImage(d) => page.images.get(d.image_id),
                _ => None,
            })
            .map(|img| u64::from(img.width) * u64::from(img.height))
            .sum()
    };

    let legacy_px = pixels_of(&legacy);
    let thumb_px = pixels_of(&thumb);
    assert!(
        thumb_px * 10 < legacy_px,
        "thumbnail shading raster ({thumb_px} px) should be >10x smaller than legacy 768 px cap ({legacy_px} px)"
    );
}

#[test]
fn shading_raster_respects_pixel_budget_for_extreme_aspect_ratios() {
    let pdf = assemble_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 2] /Contents 4 0 R \
          /Resources << /Shading << /Sh1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", b"/Sh1 sh"),
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [1 0 600 0] /Extend [false true] \
          /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>"
            .to_vec(),
    ]);
    let limits = ParseLimits {
        max_page_pixels: 512,
        ..ParseLimits::default()
    };
    let doc = PdfDocument::open_with_limits(pdf, limits).expect("open pdf");
    let page = doc.page(0).expect("page 0");
    let content = doc.page_content_bytes(&page).expect("content");
    let mut fonts = doc.load_page_fonts(&page);
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(page.effective_box())
        .with_document(doc.file(), &page.resources)
        .with_fonts(&mut fonts)
        .with_images(&mut images)
        .with_shading_scale(300.0 / 72.0)
        .interpret(&content);

    let mut checked = 0usize;
    for cmd in &dl.commands {
        if let RenderCommand::DrawImage(draw) = cmd {
            let img = images.get(draw.image_id).expect("shading image");
            let px = u64::from(img.width) * u64::from(img.height);
            assert!(
                px <= 512,
                "shading raster {}×{} ({px} px) exceeded max_page_pixels=512",
                img.width,
                img.height
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 1);
}
