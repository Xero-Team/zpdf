//! Pixel parity for PDF round-capped dotted strokes (ISO 32000-1 §8.4.3.6).
use zpdf_core::{Point, Rect};
use zpdf_display_list::{
    Color, DashPattern, DisplayList, LineCap, Paint, Path, RenderCommand, StrokeStyle,
};
use zpdf_render::RenderBackend;
use zpdf_render_cpu::CpuRenderer;
use zpdf_render_wgpu::{WgpuRenderError, WgpuRenderer};

#[test]
fn round_capped_zero_length_dashes_match_cpu() {
    let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 80.0, 32.0));
    for (y, cap) in [(24.0, LineCap::Round), (8.0, LineCap::Butt)] {
        let mut path = Path::new();
        path.move_to(Point::new(8.0, y));
        path.line_to(Point::new(76.0, y));
        dl.push(RenderCommand::StrokePath {
            path,
            style: StrokeStyle {
                width: 8.0,
                cap,
                dash: Some(DashPattern {
                    array: vec![0.0, 16.0],
                    phase: 0.0,
                }),
                ..Default::default()
            },
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
    }
    let cpu = CpuRenderer::new().render_display_list(&dl, 1.0).unwrap();
    let gpu = match WgpuRenderer::new().render_display_list(&dl, 1.0) {
        Ok(page) => page,
        Err(WgpuRenderError::NoAdapter) => return,
        Err(err) => panic!("GPU render failed: {err}"),
    };
    for x in [8, 24, 40, 56, 72] {
        // Sample dot interiors, gaps, and the same dash with butt caps.
        for (px, py, expected) in [(x, 8, 0), (x - 6, 8, 255), (x, 24, 255)] {
            let i = (py * 80 + px) * 4;
            assert_eq!(cpu.data[i], expected, "CPU at ({px}, {py})");
            assert_eq!(gpu.data[i], cpu.data[i], "GPU at ({px}, {py})");
        }
    }
}
