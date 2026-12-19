//! Regression tests for Issue #165: stroke widths and dashes under a
//! non-uniform CTM (ISO 32000-1 §8.4.3.2, §8.4.3.6, §8.5.3.2).

#![cfg(any(feature = "cpu-render", feature = "gpu-render"))]

#[cfg(feature = "cpu-render")]
use zpdf::cpu::CpuRenderer;
use zpdf::display_list::{DisplayList, Path, RenderCommand, StrokeStyle};
use zpdf::{ContentInterpreter, Rect, RenderBackend};
use zpdf_core::Point;

/// Build a minimal single-page PDF with the given content stream and MediaBox.
fn minimal_pdf(width: f64, height: f64, content: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents 4 0 R >>"),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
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

/// PDF content stream for a circle of radius `r` centered at `(cx, cy)` using
/// four cubic Bézier quadrants (`k = 0.5522847498`).
fn circle_path_ops(cx: f64, cy: f64, r: f64) -> String {
    let k = r * 0.552_284_749_8;
    format!(
        "{x0} {y0} m \
         {x0} {y1} {x1} {y2} {cx} {y2} c \
         {x2} {y2} {x3} {y1} {x3} {y0} c \
         {x3} {y3} {x2} {y4} {cx} {y4} c \
         {x1} {y4} {x0} {y3} {x0} {y0} c h",
        cx = cx,
        x0 = cx + r,
        x1 = cx + k,
        x2 = cx - k,
        x3 = cx - r,
        y0 = cy,
        y1 = cy + k,
        y2 = cy + r,
        y3 = cy - k,
        y4 = cy - r,
    )
}

fn dark_count_horizontal(data: &[u8], width: u32, y: u32, x_start: u32, x_end: u32) -> usize {
    (x_start..x_end)
        .filter(|&x| {
            let i = ((y * width + x) * 4) as usize;
            data[i] < 128 && data[i + 1] < 128 && data[i + 2] < 128
        })
        .count()
}

fn dark_count_vertical(data: &[u8], width: u32, x: u32, y_start: u32, y_end: u32) -> usize {
    (y_start..y_end)
        .filter(|&y| {
            let i = ((y * width + x) * 4) as usize;
            data[i] < 128 && data[i + 1] < 128 && data[i + 2] < 128
        })
        .count()
}

fn interpret_page(pdf_bytes: &[u8]) -> DisplayList {
    let doc = zpdf::PdfDocument::open(pdf_bytes).expect("open pdf");
    let page = doc.page(0).expect("page 0");
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let interp = ContentInterpreter::new(page.media_box);
    interp.interpret(&content)
}

#[cfg(feature = "cpu-render")]
#[test]
fn non_uniform_ctm_ellipse_stroke_thickness_differs_along_both_axes_cpu() {
    // Issue #165 minimal reproduction:
    // `2 0 0 0.5 0 0 cm 10 w` stroking a circle of radius 50 at (100, 100)
    // produces a page-space ellipse centered at (200, 50) with rx = 100, ry = 25.
    // Along X (left/right poles at x = 100, 300; y = 50): width = 10 * 2 = 20 pt.
    // Along Y (top/bottom poles at x = 200; y = 25, 75): width = 10 * 0.5 = 5 pt.
    let content = format!(
        "0 0 0 RG 2 0 0 0.5 0 0 cm 10 w {} S",
        circle_path_ops(100.0, 100.0, 50.0)
    );
    let pdf = minimal_pdf(400.0, 120.0, &content);
    let dl = interpret_page(&pdf);

    let img = CpuRenderer::new()
        .render_display_list(&dl, 1.0)
        .expect("cpu render");
    // Page height is 120 -> PDF y=50 maps to pixel y = 120 - 50 = 70.
    // Left pole around x = 100 (expected stroke x = 90..110 -> ~20 px).
    let left_thickness = dark_count_horizontal(&img.data, img.width, 70, 70, 130);
    // Right pole around x = 300 (expected stroke x = 290..310 -> ~20 px).
    let right_thickness = dark_count_horizontal(&img.data, img.width, 70, 270, 330);
    // Top pole around PDF y = 75 -> pixel y = 45 (expected stroke y = 42.5..47.5 -> ~5 px).
    let top_thickness = dark_count_vertical(&img.data, img.width, 200, 25, 65);
    // Bottom pole around PDF y = 25 -> pixel y = 95 (expected stroke y = 92.5..97.5 -> ~5 px).
    let bottom_thickness = dark_count_vertical(&img.data, img.width, 200, 75, 115);

    assert!(
        (18..=22).contains(&left_thickness) && (18..=22).contains(&right_thickness),
        "horizontal pole thickness must be ~20px, got left={left_thickness}, right={right_thickness}"
    );
    assert!(
        (4..=6).contains(&top_thickness) && (4..=6).contains(&bottom_thickness),
        "vertical pole thickness must be ~5px, got top={top_thickness}, bottom={bottom_thickness}"
    );
}

fn direct_ellipse_stroke_display_list() -> DisplayList {
    let cx = 200.0;
    let cy = 50.0;
    let rx = 100.0;
    let ry = 25.0;
    let kx = rx * 0.552_284_749_8;
    let ky = ry * 0.552_284_749_8;
    let mut ellipse = Path::new();
    ellipse.move_to(Point::new(cx + rx, cy));
    ellipse.curve_to(
        Point::new(cx + rx, cy + ky),
        Point::new(cx + kx, cy + ry),
        Point::new(cx, cy + ry),
    );
    ellipse.curve_to(
        Point::new(cx - kx, cy + ry),
        Point::new(cx - rx, cy + ky),
        Point::new(cx - rx, cy),
    );
    ellipse.curve_to(
        Point::new(cx - rx, cy - ky),
        Point::new(cx - kx, cy - ry),
        Point::new(cx, cy - ry),
    );
    ellipse.curve_to(
        Point::new(cx + kx, cy - ry),
        Point::new(cx + rx, cy - ky),
        Point::new(cx + rx, cy),
    );
    ellipse.close();

    let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 400.0, 120.0));
    dl.push(RenderCommand::StrokePath {
        path: ellipse,
        style: StrokeStyle {
            width: 20.0,
            transform: Some([1.0, 0.0, 0.0, 0.25]),
            ..Default::default()
        },
        paint: zpdf::display_list::Paint::Solid(zpdf::display_list::Color::black()),
        alpha: 1.0,
        overprint: None,
    });
    dl
}

#[cfg(feature = "cpu-render")]
#[test]
fn direct_stroke_style_transform_ellipse_differs_along_both_axes_cpu() {
    let dl = direct_ellipse_stroke_display_list();
    let img = CpuRenderer::new()
        .render_display_list(&dl, 1.0)
        .expect("cpu render");
    let left_thickness = dark_count_horizontal(&img.data, img.width, 70, 70, 130);
    let right_thickness = dark_count_horizontal(&img.data, img.width, 70, 270, 330);
    let top_thickness = dark_count_vertical(&img.data, img.width, 200, 25, 65);
    let bottom_thickness = dark_count_vertical(&img.data, img.width, 200, 75, 115);

    assert!(
        (18..=22).contains(&left_thickness) && (18..=22).contains(&right_thickness),
        "direct StrokeStyle::transform horizontal pole thickness must be ~20px, got left={left_thickness}, right={right_thickness}"
    );
    assert!(
        (4..=6).contains(&top_thickness) && (4..=6).contains(&bottom_thickness),
        "direct StrokeStyle::transform vertical pole thickness must be ~5px, got top={top_thickness}, bottom={bottom_thickness}"
    );
}

#[cfg(feature = "cpu-render")]
#[test]
fn non_uniform_ctm_dashed_hairline_scales_dashes_directionally_cpu() {
    // Zero-width dashed hairline (`0 w [10 10] 0 d`) under `2 0 0 0.5 0 0 cm`:
    // keeps 1px device hairline width while preserving directional dash lengths
    // (20pt horizontal dashes vs 5pt vertical dashes) via StrokeStyle::transform.
    let content = "\
        0 0 0 RG \
        2 0 0 0.5 0 0 cm \
        0 w [10 10] 0 d \
        10 100 m 90 100 l S \
        10 20 m 10 180 l S";
    let pdf = minimal_pdf(220.0, 120.0, content);
    let dl = interpret_page(&pdf);
    let has_transform = dl.commands.iter().any(|c| {
        matches!(
            c,
            RenderCommand::StrokePath { style, .. } if style.transform.is_some()
        )
    });
    assert!(
        has_transform,
        "0-width dashed hairline under non-uniform CTM must carry StrokeStyle::transform"
    );

    let img = CpuRenderer::new()
        .render_display_list(&dl, 1.0)
        .expect("cpu render");
    let is_dark = |x: u32, y: u32| -> bool {
        let i = ((y * img.width + x) * 4) as usize;
        img.data[i] < 128
    };
    assert!(
        is_dark(30, 70),
        "first horizontal hairline dash [20..40] must be dark"
    );
    assert!(
        !is_dark(50, 70),
        "first horizontal hairline gap [40..60] must be white"
    );
    assert!(
        is_dark(70, 70),
        "second horizontal hairline dash [60..80] must be dark"
    );
    assert!(
        !is_dark(90, 70),
        "second horizontal hairline gap [80..100] must be white"
    );
    assert!(is_dark(20, 107) && !is_dark(20, 102) && is_dark(20, 97));
}

#[cfg(feature = "cpu-render")]
#[test]
fn non_uniform_ctm_dashes_scale_directionally_cpu() {
    // Under `2 0 0 0.5 0 0 cm`, a user-space `[10 10] 0 d` dash pattern produces:
    // - Horizontal line: 20pt on, 20pt off (first gap centered at x = 50 -> white).
    // - Vertical line:   5pt on, 5pt off  (period = 10pt -> multiple dashes in 60pt).
    let content = "\
        0 0 0 RG \
        2 0 0 0.5 0 0 cm \
        4 w [10 10] 0 d \
        10 100 m 90 100 l S \
        10 20 m 10 180 l S";
    let pdf = minimal_pdf(220.0, 120.0, content);
    let dl = interpret_page(&pdf);
    let img = CpuRenderer::new()
        .render_display_list(&dl, 1.0)
        .expect("cpu render");

    // Horizontal line is at PDF y = 50 (pixel y = 70), x = 20..180.
    // On intervals: [20,40], [60,80], [100,120], [140,160].
    // Off intervals: [40,60], [80,100], [120,140], [160,180].
    let is_dark = |x: u32, y: u32| -> bool {
        let i = ((y * img.width + x) * 4) as usize;
        img.data[i] < 128
    };
    assert!(
        is_dark(30, 70),
        "first horizontal dash [20..40] must be dark"
    );
    assert!(
        !is_dark(50, 70),
        "first horizontal gap [40..60] must be white"
    );
    assert!(
        is_dark(70, 70),
        "second horizontal dash [60..80] must be dark"
    );
    assert!(
        !is_dark(90, 70),
        "second horizontal gap [80..100] must be white"
    );

    // Vertical line is at PDF x = 20 (pixel x = 20), PDF y = 10..90 (pixel y = 30..110).
    // Dash period is 10px (5px on, 5px off) -> count transitions along y = 35..105.
    let mut transitions = 0usize;
    let mut prev = is_dark(20, 35);
    for y in 36..105 {
        let cur = is_dark(20, y);
        if cur != prev {
            transitions += 1;
            prev = cur;
        }
    }
    assert!(
        transitions >= 10,
        "vertical line under 0.5 Y scale should have >= 10 dash transitions over 70px (10px period), got {transitions}"
    );
}

fn tiny_pen_stroke() -> DisplayList {
    use zpdf::display_list::{Color, DashPattern, Paint};
    let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 50.5));
    path.line_to(Point::new(90.0, 50.5));
    dl.push(RenderCommand::StrokePath {
        path,
        style: StrokeStyle {
            width: 2e10,
            transform: Some([5e-10, 0.0, 0.0, 2.5e-10]),
            dash: Some(DashPattern {
                array: vec![2e10, 2e10],
                phase: 0.0,
            }),
            ..Default::default()
        },
        paint: Paint::Solid(Color::black()),
        alpha: 1.0,
        overprint: None,
    });
    dl
}

#[cfg(feature = "cpu-render")]
#[test]
fn tiny_pen_keeps_width_and_dashes_on_cpu() {
    let img = CpuRenderer::new()
        .render_display_list(&tiny_pen_stroke(), 1.0)
        .unwrap();
    assert_eq!(dark_count_vertical(&img.data, img.width, 15, 30, 70), 5);
    assert_eq!(dark_count_vertical(&img.data, img.width, 25, 30, 70), 0);
}

#[cfg(feature = "gpu-render")]
#[test]
fn non_uniform_ctm_ellipse_and_dashes_match_on_gpu() {
    use zpdf::gpu::{GpuContext, WgpuRenderer};

    let ctx = match GpuContext::new_headless() {
        Ok(ctx) => ctx,
        Err(error) => {
            eprintln!("skipping GPU non-uniform stroke regression (no adapter?): {error}");
            return;
        }
    };
    let content = format!(
        "0 0 0 RG 2 0 0 0.5 0 0 cm 10 w {} S",
        circle_path_ops(100.0, 100.0, 50.0)
    );
    let pdf = minimal_pdf(400.0, 120.0, &content);
    let dl = interpret_page(&pdf);

    let mut gpu = WgpuRenderer::new().with_context(ctx);
    let img = gpu.render_display_list(&dl, 1.0).expect("gpu render");
    let left_thickness = dark_count_horizontal(&img.data, img.width, 70, 70, 130);
    let right_thickness = dark_count_horizontal(&img.data, img.width, 70, 270, 330);
    let top_thickness = dark_count_vertical(&img.data, img.width, 200, 25, 65);
    let bottom_thickness = dark_count_vertical(&img.data, img.width, 200, 75, 115);

    assert!(
        (18..=22).contains(&left_thickness) && (18..=22).contains(&right_thickness),
        "GPU horizontal pole thickness must be ~20px, got left={left_thickness}, right={right_thickness}"
    );
    assert!(
        (4..=6).contains(&top_thickness) && (4..=6).contains(&bottom_thickness),
        "GPU vertical pole thickness must be ~5px, got top={top_thickness}, bottom={bottom_thickness}"
    );

    // Also test direct StrokePath with StrokeStyle::transform on GPU.
    let direct_dl = direct_ellipse_stroke_display_list();
    let direct_img = gpu
        .render_display_list(&direct_dl, 1.0)
        .expect("gpu direct transform render");
    let d_left = dark_count_horizontal(&direct_img.data, direct_img.width, 70, 70, 130);
    let d_top = dark_count_vertical(&direct_img.data, direct_img.width, 200, 25, 65);
    assert!(
        (18..=22).contains(&d_left) && (4..=6).contains(&d_top),
        "GPU direct StrokeStyle::transform pole thicknesses must be ~20px / ~5px, got left={d_left}, top={d_top}"
    );

    // Align the hairline with pixel centers. Along Y each 10-unit
    // user-space dash/gap spans 5 pixels, even though X scales by 2.
    let dashed = interpret_page(&minimal_pdf(
        100.0,
        100.0,
        "2 0 0 .5 .5 0 cm 0 w [10 10] 0 d 10 20 m 10 180 l S",
    ));
    let img = gpu
        .render_display_list(&dashed, 1.0)
        .expect("gpu dashed hairline");
    let dark = |y: u32| img.data[((y * img.width + 20) * 4) as usize] < 128;
    assert!(
        dark(87) && !dark(82) && dark(77),
        "expected 5px vertical dashes"
    );

    let sparse = interpret_page(&minimal_pdf(
        100.0,
        100.0,
        "2 0 0 .5 .5 0 cm 0 w [2 .001 2 16] 0 d 10 20 m 10 180 l S",
    ));
    let img = gpu.render_display_list(&sparse, 1.0).unwrap();
    let dark = |y: u32| img.data[((y * img.width + 20) * 4) as usize] < 128;
    assert!(
        dark(89) && !dark(85) && dark(79),
        "expected sparse 8px gaps"
    );

    let img = gpu.render_display_list(&tiny_pen_stroke(), 1.0).unwrap();
    assert_eq!(dark_count_vertical(&img.data, img.width, 15, 30, 70), 5);
    assert_eq!(dark_count_vertical(&img.data, img.width, 25, 30, 70), 0);
}

#[cfg(feature = "cpu-render")]
#[test]
fn non_uniform_stroke_clip_respects_directional_width() {
    // PushClipStroke on a horizontal line with `2 0 0 0.5` transform and user
    // width 10 (normalized width 20, transform [1, 0, 0, 0.25]):
    // Clip band height along Y must be ~5px (not 20px).
    let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
    let mut line = Path::new();
    line.move_to(Point::new(10.0, 50.0));
    line.line_to(Point::new(90.0, 50.0));
    dl.push(RenderCommand::PushClipStroke {
        path: line,
        style: StrokeStyle {
            width: 20.0,
            transform: Some([1.0, 0.0, 0.0, 0.25]),
            ..Default::default()
        },
    });
    let mut bg = Path::new();
    bg.move_to(Point::new(0.0, 0.0));
    bg.line_to(Point::new(100.0, 0.0));
    bg.line_to(Point::new(100.0, 100.0));
    bg.line_to(Point::new(0.0, 100.0));
    bg.close();
    dl.push(RenderCommand::FillPath {
        path: bg,
        rule: zpdf::display_list::FillRule::NonZero,
        paint: zpdf::display_list::Paint::Solid(zpdf::display_list::Color::black()),
        alpha: 1.0,
        overprint: None,
    });
    dl.push(RenderCommand::PopClip);

    let img = CpuRenderer::new()
        .render_display_list(&dl, 1.0)
        .expect("cpu render");
    let band_height = dark_count_vertical(&img.data, img.width, 50, 20, 80);
    assert!(
        (4..=6).contains(&band_height),
        "clipped stroke band height along 0.25 Y-scaled axis must be ~5px, got {band_height}"
    );
}
