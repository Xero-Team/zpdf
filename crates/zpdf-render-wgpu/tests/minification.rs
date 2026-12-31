//! Minified images should retain the contribution of every source column.
use std::sync::Arc;
use zpdf_core::{Matrix, Rect};
use zpdf_display_list::{DisplayList, ImageDraw, InlineImage, InlineImageDraw, RenderCommand};
use zpdf_image::{DecodedImage, ImageCache};
use zpdf_render::RenderBackend;
use zpdf_render_cpu::CpuRenderer;
use zpdf_render_wgpu::{WgpuRenderError, WgpuRenderer};

#[test]
fn minified_scans_preserve_thin_lines_at_each_draw_size() {
    // One black column out of each four. At 4:1 reduction a bilinear sample
    // lands between the two white middle columns and misses all the ink.
    let data: Vec<_> = (0..32 * 8)
        .flat_map(|i| {
            let v = if i % 4 == 0 { 0 } else { 255 };
            [v, v, v, 255]
        })
        .collect();
    let mut images = ImageCache::new();
    let image_id = images.insert(DecodedImage {
        width: 32,
        height: 8,
        data,
        has_alpha: false,
        is_image_mask: false,
        premultiplied: true,
    });
    let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 8.0));
    for (x, width) in [(0.0, 8.0), (8.0, 16.0), (24.0, 32.0), (56.0, 8.0)] {
        dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id,
            transform: Matrix::new(width, 0.0, 0.0, 8.0, x, 0.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
    }
    let cpu = CpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, 1.0)
        .unwrap();
    let gpu = match WgpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, 1.0)
    {
        Ok(page) => page,
        Err(WgpuRenderError::NoAdapter) => return,
        Err(err) => panic!("GPU render failed: {err}"),
    };
    assert_eq!(&cpu.data[..4], &[191, 191, 191, 255]);
    for (i, (actual, expected)) in gpu.data.iter().zip(&cpu.data).enumerate() {
        assert!(
            actual.abs_diff(*expected) <= 1,
            "byte {i}: GPU {actual}, CPU {expected}"
        );
    }
}

#[test]
fn minified_inline_images_filter_premultiplied_pixels() {
    // The transparent red pixels must contribute no colour to the average.
    let image = Arc::new(InlineImage {
        width: 4,
        height: 1,
        data: vec![0, 0, 255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0],
        has_alpha: true,
        is_image_mask: false,
        premultiplied: false,
    });
    let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 1.0, 1.0));
    dl.push(RenderCommand::DrawInlineImage(InlineImageDraw {
        image,
        transform: Matrix::identity(),
        alpha: 1.0,
        interpolate: true,
    }));
    let cpu = CpuRenderer::new().render_display_list(&dl, 1.0).unwrap();
    let gpu = match WgpuRenderer::new().render_display_list(&dl, 1.0) {
        Ok(page) => page,
        Err(WgpuRenderError::NoAdapter) => return,
        Err(err) => panic!("GPU render failed: {err}"),
    };
    assert_eq!(cpu.data, [191, 191, 255, 255]);
    assert_eq!(gpu.data, cpu.data);
}
