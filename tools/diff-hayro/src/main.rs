//! Detached `zpdf` vs `hayro` differential render harness (Issue #186).
//!
//! Subcommands:
//! - `render <zpdf|hayro> <pdf> <out.png> <dpi> [--page <1-based>]`
//! - `diff <a.png> <b.png> [--threshold <0..=255>] [--montage <out.png>]`

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::{Rgb, RgbImage, Rgba, RgbaImage};
use zpdf::cpu::DEFAULT_RENDER_BUDGET;

const DEFAULT_DIFF_THRESHOLD: u8 = 48;
const MONTAGE_DIVIDER_PX: u32 = 2;

#[derive(Debug, PartialEq)]
enum Command {
    Render {
        engine: Engine,
        pdf: PathBuf,
        out: PathBuf,
        dpi: f32,
        page: usize,
    },
    Diff {
        image_a: PathBuf,
        image_b: PathBuf,
        threshold: u8,
        montage: Option<PathBuf>,
    },
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    Zpdf,
    Hayro,
}

impl Engine {
    fn as_str(self) -> &'static str {
        match self {
            Self::Zpdf => "zpdf",
            Self::Hayro => "hayro",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "zpdf" => Ok(Self::Zpdf),
            "hayro" => Ok(Self::Hayro),
            other => Err(format!(
                "unknown engine '{other}' (expected 'zpdf' or 'hayro')"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RenderMetrics {
    complete: bool,
    width: u32,
    height: u32,
    elapsed_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DiffMetrics {
    diff_fraction: f64,
    diff_pixels: u64,
    total_pixels: u64,
    mean_abs_delta: f64,
    max_delta: u8,
    dims_a: (u32, u32),
    dims_b: (u32, u32),
    threshold: u8,
}

fn usage() -> &'static str {
    "\
Usage:
  diff-hayro render <zpdf|hayro> <pdf> <out.png> <dpi> [--page <1-based>]
  diff-hayro diff <a.png> <b.png> [--threshold <0..=255>] [--montage <out.png>]

Subcommands:
  render   Render a single PDF page (default: page 1) with the selected engine
           composited onto white and save as PNG.
  diff     Compare two PNGs after compositing onto white and report the fraction
           of pixels whose largest RGB channel delta strictly exceeds threshold
           (default: 48). Optionally write a [a | b | diff] montage PNG."
}

fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let Some(subcmd) = iter.next() else {
        return Ok(Command::Help);
    };

    match subcmd.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "render" => {
            let mut positional = Vec::new();
            let mut page: usize = 1;
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--page" => {
                        let value = iter
                            .next()
                            .ok_or_else(|| "missing value for --page".to_string())?;
                        page = value
                            .parse::<usize>()
                            .map_err(|_| format!("invalid --page '{value}'"))?;
                        if page == 0 {
                            return Err("--page is 1-based and must be >= 1".to_string());
                        }
                    }
                    other if other.starts_with("--page=") => {
                        let value = &other["--page=".len()..];
                        page = value
                            .parse::<usize>()
                            .map_err(|_| format!("invalid --page '{value}'"))?;
                        if page == 0 {
                            return Err("--page is 1-based and must be >= 1".to_string());
                        }
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag '{other}' for render"));
                    }
                    other => positional.push(other.to_string()),
                }
            }
            if positional.len() != 4 {
                return Err(format!(
                    "render expects 4 positional arguments (<engine> <pdf> <out.png> <dpi>), got {}",
                    positional.len()
                ));
            }
            let engine = Engine::parse(&positional[0])?;
            let pdf = PathBuf::from(&positional[1]);
            let out = PathBuf::from(&positional[2]);
            let dpi: f32 = positional[3]
                .parse()
                .map_err(|_| format!("invalid dpi '{}'", positional[3]))?;
            if !dpi.is_finite() || dpi <= 0.0 {
                return Err(format!("dpi must be finite and > 0, got {dpi}"));
            }
            Ok(Command::Render {
                engine,
                pdf,
                out,
                dpi,
                page,
            })
        }
        "diff" => {
            let mut positional = Vec::new();
            let mut threshold = DEFAULT_DIFF_THRESHOLD;
            let mut montage: Option<PathBuf> = None;
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--threshold" => {
                        let value = iter
                            .next()
                            .ok_or_else(|| "missing value for --threshold".to_string())?;
                        threshold = value
                            .parse::<u8>()
                            .map_err(|_| format!("invalid --threshold '{value}' (0..=255)"))?;
                    }
                    other if other.starts_with("--threshold=") => {
                        let value = &other["--threshold=".len()..];
                        threshold = value
                            .parse::<u8>()
                            .map_err(|_| format!("invalid --threshold '{value}' (0..=255)"))?;
                    }
                    "--montage" => {
                        let value = iter
                            .next()
                            .ok_or_else(|| "missing value for --montage".to_string())?;
                        montage = Some(PathBuf::from(value));
                    }
                    other if other.starts_with("--montage=") => {
                        let value = &other["--montage=".len()..];
                        montage = Some(PathBuf::from(value));
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag '{other}' for diff"));
                    }
                    other => positional.push(other.to_string()),
                }
            }
            if positional.len() != 2 {
                return Err(format!(
                    "diff expects 2 positional arguments (<a.png> <b.png>), got {}",
                    positional.len()
                ));
            }
            Ok(Command::Diff {
                image_a: PathBuf::from(&positional[0]),
                image_b: PathBuf::from(&positional[1]),
                threshold,
                montage,
            })
        }
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create output directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
    }
    Ok(())
}

fn render_zpdf(
    pdf_path: &Path,
    out_path: &Path,
    dpi: f32,
    page: usize,
    render_budget: Duration,
) -> Result<RenderMetrics, String> {
    use zpdf::RenderBackend;

    let start = Instant::now();
    let bytes =
        fs::read(pdf_path).map_err(|e| format!("zpdf read '{}': {e}", pdf_path.display()))?;
    let doc = zpdf::PdfDocument::open(bytes)
        .map_err(|e| format!("zpdf open '{}': {e}", pdf_path.display()))?;
    let page_index = page - 1;
    let page_count = doc.page_count();
    if page_index >= page_count {
        return Err(format!(
            "page {page} out of range (document has {page_count} page(s))"
        ));
    }

    let pdf_page = doc
        .page(page_index)
        .map_err(|e| format!("zpdf page {page}: {e}"))?;
    let page_box = pdf_page.effective_box_points();
    let scale = dpi / 72.0;

    let raster_scale = zpdf::cpu::CpuRenderer::new()
        .with_limits(doc.file().limits())
        .raster_scale(page_box, scale);
    // Hayro keeps the requested scale. Padding a downscaled zpdf page would
    // turn the difference in resolution into a misleading pixel difference.
    if raster_scale != Some(scale) {
        return Err(format!(
            "zpdf page {page} cannot fit {dpi} DPI within its raster limits. Lower the DPI for both engines."
        ));
    }

    let mut options = zpdf::PageInterpretOptions::default();
    options.image_downscale = raster_scale;
    options.clip_elision_scale = raster_scale;
    options.shading_scale = raster_scale;
    options.mask_upsample_scale = raster_scale;

    let interpreted = zpdf::interpret_page(&doc, page_index, options)
        .map_err(|e| format!("zpdf interpret page {page}: {e}"))?;

    let mut renderer = zpdf::cpu::CpuRenderer::new()
        .with_limits(doc.file().limits())
        .with_render_budget(Some(render_budget))
        .with_fonts(&interpreted.fonts)
        .with_images(&interpreted.images);
    let rendered = renderer
        .render_display_list(&interpreted.display_list, scale)
        .map_err(|e| format!("zpdf render page {page}: {e}"))?;
    // The CPU backend returns a partial image when it skips paint after its deadline.
    let complete = interpreted.is_complete() && !renderer.is_over_budget();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    let img =
        RgbaImage::from_raw(rendered.width, rendered.height, rendered.data).ok_or_else(|| {
            format!(
                "zpdf produced invalid RGBA buffer for {}x{}",
                rendered.width, rendered.height
            )
        })?;
    ensure_parent_dir(out_path)?;
    img.save(out_path)
        .map_err(|e| format!("failed to save '{}': {e}", out_path.display()))?;

    Ok(RenderMetrics {
        complete,
        width: rendered.width,
        height: rendered.height,
        elapsed_ms,
    })
}

fn render_hayro(
    pdf_path: &Path,
    out_path: &Path,
    dpi: f32,
    page: usize,
) -> Result<RenderMetrics, String> {
    let start = Instant::now();
    let bytes =
        fs::read(pdf_path).map_err(|e| format!("hayro read '{}': {e}", pdf_path.display()))?;
    let pdf = hayro::hayro_syntax::Pdf::new(Arc::new(bytes))
        .map_err(|e| format!("hayro open '{}': {e:?}", pdf_path.display()))?;
    let page_index = page - 1;
    let pages = pdf.pages();
    let Some(pdf_page) = pages.get(page_index) else {
        return Err(format!(
            "page {page} out of range (document has {} page(s))",
            pages.len()
        ));
    };

    let scale = dpi / 72.0;
    let (raw_w, raw_h) = pdf_page.render_dimensions();
    let scaled_w = raw_w * scale;
    let scaled_h = raw_h * scale;
    if !scaled_w.is_finite()
        || !scaled_h.is_finite()
        || scaled_w < 1.0
        || scaled_h < 1.0
        || scaled_w > f32::from(u16::MAX)
        || scaled_h > f32::from(u16::MAX)
    {
        return Err(format!(
            "hayro scaled page dimensions {scaled_w}x{scaled_h} outside supported 1..={} range",
            u16::MAX
        ));
    }

    let cache = hayro::RenderCache::new();
    let interpreter_settings = hayro::hayro_interpret::InterpreterSettings::default();
    let render_settings = hayro::RenderSettings::default();
    let pixmap_settings = hayro::PixmapSettings {
        x_scale: scale,
        y_scale: scale,
        bg_color: hayro::vello_cpu::color::palette::css::WHITE,
    };

    let pixmap = hayro::render(
        pdf_page,
        &cache,
        &interpreter_settings,
        &render_settings,
        &pixmap_settings,
    );
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let width = u32::from(pixmap.width());
    let height = u32::from(pixmap.height());
    let png_bytes = pixmap
        .into_png()
        .map_err(|e| format!("hayro encode PNG: {e:?}"))?;

    ensure_parent_dir(out_path)?;
    fs::write(out_path, png_bytes)
        .map_err(|e| format!("failed to write '{}': {e}", out_path.display()))?;

    Ok(RenderMetrics {
        complete: true,
        width,
        height,
        elapsed_ms,
    })
}

/// Composite a straight-alpha RGBA pixel onto opaque white (`[255, 255, 255]`).
fn composite_over_white(px: Rgba<u8>) -> [u8; 3] {
    let [r, g, b, a] = px.0;
    if a == 255 {
        return [r, g, b];
    }
    if a == 0 {
        return [255, 255, 255];
    }
    let alpha = u16::from(a);
    let inv = 255 - alpha;
    let blend = |c: u8| -> u8 { ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8 };
    [blend(r), blend(g), blend(b)]
}

fn pixel_on_white(img: &RgbaImage, x: u32, y: u32) -> [u8; 3] {
    if x < img.width() && y < img.height() {
        composite_over_white(*img.get_pixel(x, y))
    } else {
        [255, 255, 255]
    }
}

fn compare_images(
    img_a: &RgbaImage,
    img_b: &RgbaImage,
    threshold: u8,
    build_montage: bool,
) -> (DiffMetrics, Option<RgbImage>) {
    let dims_a = (img_a.width(), img_a.height());
    let dims_b = (img_b.width(), img_b.height());
    let width = dims_a.0.max(dims_b.0);
    let height = dims_a.1.max(dims_b.1);
    let total_pixels = u64::from(width) * u64::from(height);

    let mut montage = if build_montage && width > 0 && height > 0 {
        let total_w = width
            .saturating_mul(3)
            .saturating_add(MONTAGE_DIVIDER_PX * 2);
        let mut canvas = RgbImage::from_pixel(total_w, height, Rgb([128, 128, 128]));
        // Fill the three panel regions with white initially (dividers stay gray).
        for y in 0..height {
            for x in 0..width {
                canvas.put_pixel(x, y, Rgb([255, 255, 255]));
                canvas.put_pixel(width + MONTAGE_DIVIDER_PX + x, y, Rgb([255, 255, 255]));
                canvas.put_pixel(
                    width * 2 + MONTAGE_DIVIDER_PX * 2 + x,
                    y,
                    Rgb([255, 255, 255]),
                );
            }
        }
        Some(canvas)
    } else {
        None
    };

    let mut diff_pixels: u64 = 0;
    let mut sum_delta: u64 = 0;
    let mut max_delta: u8 = 0;

    for y in 0..height {
        for x in 0..width {
            let a = pixel_on_white(img_a, x, y);
            let b = pixel_on_white(img_b, x, y);
            let dr = a[0].abs_diff(b[0]);
            let dg = a[1].abs_diff(b[1]);
            let db = a[2].abs_diff(b[2]);
            let delta = dr.max(dg).max(db);

            sum_delta += u64::from(delta);
            if delta > max_delta {
                max_delta = delta;
            }
            if delta > threshold {
                diff_pixels += 1;
            }

            if let Some(canvas) = montage.as_mut() {
                canvas.put_pixel(x, y, Rgb(a));
                canvas.put_pixel(width + MONTAGE_DIVIDER_PX + x, y, Rgb(b));
                let diff_rgb = if delta > threshold {
                    [255, 32, 32]
                } else if delta > 0 {
                    [255, 196, 64]
                } else {
                    // Muted grayscale copy of panel A so structure remains legible.
                    let lum = ((u16::from(a[0]) * 77
                        + u16::from(a[1]) * 150
                        + u16::from(a[2]) * 29)
                        >> 8) as u8;
                    let muted = 192 + (lum / 4);
                    [muted, muted, muted]
                };
                canvas.put_pixel(width * 2 + MONTAGE_DIVIDER_PX * 2 + x, y, Rgb(diff_rgb));
            }
        }
    }

    let diff_fraction = if total_pixels == 0 {
        0.0
    } else {
        diff_pixels as f64 / total_pixels as f64
    };
    let mean_abs_delta = if total_pixels == 0 {
        0.0
    } else {
        sum_delta as f64 / total_pixels as f64
    };

    let metrics = DiffMetrics {
        diff_fraction,
        diff_pixels,
        total_pixels,
        mean_abs_delta,
        max_delta,
        dims_a,
        dims_b,
        threshold,
    };
    (metrics, montage)
}

fn run_diff(
    image_a: &Path,
    image_b: &Path,
    threshold: u8,
    montage_path: Option<&Path>,
) -> Result<DiffMetrics, String> {
    let img_a = image::open(image_a)
        .map_err(|e| format!("failed to open '{}': {e}", image_a.display()))?
        .to_rgba8();
    let img_b = image::open(image_b)
        .map_err(|e| format!("failed to open '{}': {e}", image_b.display()))?
        .to_rgba8();

    let (metrics, montage) = compare_images(&img_a, &img_b, threshold, montage_path.is_some());
    if let (Some(path), Some(canvas)) = (montage_path, montage) {
        ensure_parent_dir(path)?;
        canvas
            .save(path)
            .map_err(|e| format!("failed to save montage '{}': {e}", path.display()))?;
    }
    Ok(metrics)
}

fn run() -> Result<(), String> {
    match parse_args(env::args().skip(1))? {
        Command::Help => {
            println!("{}", usage());
            Ok(())
        }
        Command::Render {
            engine,
            pdf,
            out,
            dpi,
            page,
        } => {
            let metrics = match engine {
                Engine::Zpdf => render_zpdf(&pdf, &out, dpi, page, DEFAULT_RENDER_BUDGET)?,
                Engine::Hayro => render_hayro(&pdf, &out, dpi, page)?,
            };
            println!(
                "engine={} page={} complete={} width={} height={} ms={:.3}",
                engine.as_str(),
                page,
                metrics.complete,
                metrics.width,
                metrics.height,
                metrics.elapsed_ms
            );
            Ok(())
        }
        Command::Diff {
            image_a,
            image_b,
            threshold,
            montage,
        } => {
            let metrics = run_diff(&image_a, &image_b, threshold, montage.as_deref())?;
            println!(
                "diff_fraction={:.6} diff_pixels={} total_pixels={} mean_abs_delta={:.3} max_delta={} dims_a={}x{} dims_b={}x{} threshold={}",
                metrics.diff_fraction,
                metrics.diff_pixels,
                metrics.total_pixels,
                metrics.mean_abs_delta,
                metrics.max_delta,
                metrics.dims_a.0,
                metrics.dims_a.1,
                metrics.dims_b.0,
                metrics.dims_b.1,
                metrics.threshold
            );
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(label: &str, ext: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!(
            "diff-hayro-{label}-{}-{nanos}.{ext}",
            std::process::id()
        ))
    }

    fn build_minimal_red_square_pdf() -> Vec<u8> {
        test_page("60 60", "", "1 0 0 rg 10 10 40 40 re f\n", &[])
    }

    fn test_page(size: &str, resources: &str, stream: &str, extra: &[&str]) -> Vec<u8> {
        let mut objects = vec![
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
            format!(
                "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {size}] \
                      /Resources << {resources} >> /Contents 4 0 R >>\nendobj\n"
            ),
            format!(
                "4 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
                stream.len()
            ),
        ];
        for (index, object) in extra.iter().enumerate() {
            objects.push(format!("{} 0 obj\n{object}\nendobj\n", index + 5));
        }

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for obj in &objects {
            offsets.push(pdf.len());
            pdf.extend_from_slice(obj.as_bytes());
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn parse_args_render_and_diff() {
        let cmd = parse_args(
            ["render", "zpdf", "a.pdf", "out.png", "72", "--page", "2"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(
            cmd,
            Command::Render {
                engine: Engine::Zpdf,
                pdf: PathBuf::from("a.pdf"),
                out: PathBuf::from("out.png"),
                dpi: 72.0,
                page: 2,
            }
        );

        let cmd = parse_args(
            [
                "diff",
                "a.png",
                "b.png",
                "--threshold=48",
                "--montage",
                "m.png",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(
            cmd,
            Command::Diff {
                image_a: PathBuf::from("a.png"),
                image_b: PathBuf::from("b.png"),
                threshold: 48,
                montage: Some(PathBuf::from("m.png")),
            }
        );

        assert!(parse_args(
            ["render", "zpdf", "a.pdf", "out.png", "0"]
                .into_iter()
                .map(String::from),
        )
        .is_err());
        assert!(parse_args(
            ["render", "zpdf", "a.pdf", "out.png", "72", "--page", "0"]
                .into_iter()
                .map(String::from),
        )
        .is_err());
    }

    #[test]
    fn composite_over_white_handles_alpha() {
        assert_eq!(composite_over_white(Rgba([10, 20, 30, 255])), [10, 20, 30]);
        assert_eq!(composite_over_white(Rgba([10, 20, 30, 0])), [255, 255, 255]);
        // 50% black over white rounds to mid-gray (~128).
        let mid = composite_over_white(Rgba([0, 0, 0, 128]));
        assert_eq!(mid, [127, 127, 127]);
    }

    #[test]
    fn diff_threshold_is_strictly_greater_than_48() {
        let mut a = RgbaImage::from_pixel(4, 1, Rgba([100, 100, 100, 255]));
        let mut b = RgbaImage::from_pixel(4, 1, Rgba([100, 100, 100, 255]));
        // Pixel 0: identical (delta 0)
        // Pixel 1: delta == 48 (must NOT count as diverging)
        b.put_pixel(1, 0, Rgba([148, 100, 100, 255]));
        // Pixel 2: delta == 49 (MUST count as diverging)
        b.put_pixel(2, 0, Rgba([100, 149, 100, 255]));
        // Pixel 3: transparent in `a` composites to white [255, 255, 255]; opaque white in `b` -> delta 0
        a.put_pixel(3, 0, Rgba([0, 0, 0, 0]));
        b.put_pixel(3, 0, Rgba([255, 255, 255, 255]));

        let (metrics, montage) = compare_images(&a, &b, DEFAULT_DIFF_THRESHOLD, true);
        assert_eq!(metrics.total_pixels, 4);
        assert_eq!(metrics.diff_pixels, 1);
        assert!((metrics.diff_fraction - 0.25).abs() < 1e-9);
        assert_eq!(metrics.max_delta, 49);

        let canvas = montage.expect("montage should be generated");
        assert_eq!(canvas.width(), 4 * 3 + MONTAGE_DIVIDER_PX * 2);
        assert_eq!(canvas.height(), 1);
        // Diverging pixel in panel 3 is highlighted red.
        let panel3_x = 4 * 2 + MONTAGE_DIVIDER_PX * 2;
        assert_eq!(*canvas.get_pixel(panel3_x + 2, 0), Rgb([255, 32, 32]));
        // Sub-threshold nonzero pixel in panel 3 is highlighted amber.
        assert_eq!(*canvas.get_pixel(panel3_x + 1, 0), Rgb([255, 196, 64]));
    }

    #[test]
    fn diff_pads_mismatched_dimensions_with_white() {
        let a = RgbaImage::from_pixel(2, 2, Rgba([255, 255, 255, 255]));
        let mut b = RgbaImage::from_pixel(3, 2, Rgba([255, 255, 255, 255]));
        b.put_pixel(2, 0, Rgba([0, 0, 0, 255]));

        let (metrics, _) = compare_images(&a, &b, DEFAULT_DIFF_THRESHOLD, false);
        assert_eq!(metrics.dims_a, (2, 2));
        assert_eq!(metrics.dims_b, (3, 2));
        assert_eq!(metrics.total_pixels, 6);
        assert_eq!(metrics.diff_pixels, 1);
    }

    fn render_sample(label: &str, pdf: Vec<u8>, dpi: f32) -> RgbImage {
        let input = temp_path(label, "pdf");
        let output = temp_path(label, "png");
        fs::write(&input, pdf).unwrap();
        let metrics = render_zpdf(&input, &output, dpi, 1, DEFAULT_RENDER_BUDGET).unwrap();
        let image = image::open(&output).unwrap().to_rgb8();
        let _ = fs::remove_file(input);
        let _ = fs::remove_file(output);
        assert!(metrics.complete);
        image
    }

    #[test]
    fn zpdf_shading_uses_output_dpi() {
        // A thin strip keeps the full 2550-pixel scanline cheap to render.
        let page = test_page(
            "612 12",
            "/Shading << /S 5 0 R >>",
            "/S sh\n",
            &[
                "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 612 0] \
                 /Function << /FunctionType 3 /Domain [0 1] /Bounds [0.5] /Encode [0 1 0 1] \
                 /Functions [ << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> \
                              << /FunctionType 2 /Domain [0 1] /C0 [0 0 1] /C1 [0 0 1] /N 1 >> ] >> >>",
            ],
        );
        let image = render_sample("shading", page, 300.0);
        assert_eq!(image.width(), 2550);
        assert_eq!(*image.get_pixel(1274, 25), Rgb([255, 0, 0]));
        assert_eq!(*image.get_pixel(1275, 25), Rgb([0, 0, 255]));
    }

    #[test]
    fn zpdf_caps_fine_stencil_at_the_draw_scale() {
        let page = test_page("2 1", "/XObject << /Im 5 0 R >>", "2 0 0 1 0 0 cm /Im Do\n", &[
            "<< /Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Mask 6 0 R /Filter /ASCIIHexDecode /Length 13 >>\nstream\nFF00000000FF>\nendstream",
            "<< /Type /XObject /Subtype /Image /Width 8 /Height 1 /ImageMask true \
             /BitsPerComponent 1 /Filter /ASCIIHexDecode /Length 3 >>\nstream\nCF>\nendstream",
        ]);
        // The mask covers half the red pixel without blending the blue neighbour.
        let image = render_sample("stencil", page, 72.0);
        assert_eq!(*image.get_pixel(0, 0), Rgb([255, 127, 127]));
    }

    #[test]
    fn zpdf_rejects_a_reduced_raster_scale_before_writing_a_png() {
        let pdf_path = temp_path("scale", "pdf");
        let png = temp_path("scale", "png");
        fs::write(&pdf_path, build_minimal_red_square_pdf()).unwrap();

        // A 60 pt square at 10,800 DPI requests 9,000 × 9,000 pixels.
        let result = render_zpdf(&pdf_path, &png, 10_800.0, 1, DEFAULT_RENDER_BUDGET);
        let _ = fs::remove_file(pdf_path);
        let err = result.unwrap_err();
        assert!(err.contains("10800 DPI"), "{err}");
        assert!(!png.exists());
    }

    #[test]
    fn zpdf_reports_incomplete_when_the_renderer_skips_paint() {
        let pdf_path = temp_path("budget", "pdf");
        let png = temp_path("budget", "png");
        fs::write(&pdf_path, build_minimal_red_square_pdf()).unwrap();

        let metrics = render_zpdf(&pdf_path, &png, 72.0, 1, Duration::ZERO).unwrap();
        let image = image::open(&png).unwrap().to_rgb8();
        let _ = fs::remove_file(pdf_path);
        let _ = fs::remove_file(png);

        // The red square was interpreted, but the deadline expired before painting.
        assert_eq!(*image.get_pixel(30, 30), Rgb([255, 255, 255]));
        assert!(!metrics.complete);
    }

    #[test]
    fn end_to_end_zpdf_and_hayro_agree_on_minimal_pdf() {
        let pdf_path = temp_path("sample", "pdf");
        let zpdf_png = temp_path("zpdf", "png");
        let hayro_png = temp_path("hayro", "png");
        let montage_png = temp_path("montage", "png");

        fs::write(&pdf_path, build_minimal_red_square_pdf()).unwrap();

        let zm = render_zpdf(&pdf_path, &zpdf_png, 72.0, 1, DEFAULT_RENDER_BUDGET).unwrap();
        let hm = render_hayro(&pdf_path, &hayro_png, 72.0, 1).unwrap();
        assert!(zm.complete);
        assert_eq!((zm.width, zm.height), (60, 60));
        assert_eq!((hm.width, hm.height), (60, 60));

        let dm = run_diff(
            &zpdf_png,
            &hayro_png,
            DEFAULT_DIFF_THRESHOLD,
            Some(&montage_png),
        )
        .unwrap();
        assert_eq!(dm.diff_pixels, 0);
        assert_eq!(dm.diff_fraction, 0.0);
        assert!(montage_png.exists());

        let _ = fs::remove_file(pdf_path);
        let _ = fs::remove_file(zpdf_png);
        let _ = fs::remove_file(hayro_png);
        let _ = fs::remove_file(montage_png);
    }
}
