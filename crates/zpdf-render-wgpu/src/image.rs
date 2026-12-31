//! Image rendering: upload a decoded RGBA image to a texture and build the quad
//! that maps it onto the page, reproducing `CpuRenderer::render_image` exactly.

use zpdf_core::Matrix;
use zpdf_image::DecodedImage;

use crate::context::GpuContext;
use crate::transform::{PageMap, TexturedVertex};

/// The texture footprint is per placement, independent of the image cache ID.
#[derive(Clone, Copy)]
pub struct ImageQuad {
    pub vertices: [TexturedVertex; 4],
    pub size: (u32, u32),
}

/// Build the four quad corners (device pixels) + UVs for an image, reproducing the
/// affine in `render_image`. Coefficients are computed in f32, matching the CPU.
/// `alpha` is the per-draw opacity (`PixmapPaint::opacity`).
///
/// The image sample → unit-square → CTM → page-flip chain is a single affine that
/// is correct for every CTM (a negative `d` is just ordinary geometry, honored via
/// the fixed page Y-flip relative to the page rect's top/left edges). See
/// `CpuRenderer::render_image` for the derivation.
pub fn image_quad(width: u32, height: u32, tm: &Matrix, map: &PageMap, alpha: f32) -> ImageQuad {
    // Match the CPU oracle before constructing the image-to-device transform.
    let size = zpdf_image::box_filter_size(tm, map.scale, width, height).unwrap_or((width, height));
    let (iw, ih) = (size.0 as f32, size.1 as f32);
    let s = map.scale;
    let (a, b, c, d, e, f) = (
        tm.a as f32,
        tm.b as f32,
        tm.c as f32,
        tm.d as f32,
        tm.e as f32,
        tm.f as f32,
    );

    // screen = (t_sx*ix + t_kx*iy + t_tx, t_ky*ix + t_sy*iy + t_ty)
    let (t_sx, t_kx, t_ky, t_sy, t_tx, t_ty) = (
        a * s / iw,
        -c * s / ih,
        -b * s / iw,
        d * s / ih,
        (c + e - map.x0) * s,
        (map.y1 - d - f) * s,
    );

    let pt = |ix: f32, iy: f32| [t_sx * ix + t_kx * iy + t_tx, t_ky * ix + t_sy * iy + t_ty];
    let alpha = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let color = [1.0, 1.0, 1.0, alpha];
    let vertices = [
        TexturedVertex {
            pos: pt(0.0, 0.0),
            uv: [0.0, 0.0],
            color,
        },
        TexturedVertex {
            pos: pt(iw, 0.0),
            uv: [1.0, 0.0],
            color,
        },
        TexturedVertex {
            pos: pt(iw, ih),
            uv: [1.0, 1.0],
            color,
        },
        TexturedVertex {
            pos: pt(0.0, ih),
            uv: [0.0, 1.0],
            color,
        },
    ];
    ImageQuad { vertices, size }
}

pub fn is_valid_rgba_image(width: u32, height: u32, data_len: usize) -> bool {
    width > 0
        && height > 0
        && (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            == Some(data_len)
}

pub fn is_valid_decoded_image(img: &DecodedImage) -> bool {
    is_valid_rgba_image(img.width, img.height, img.data.len())
}

pub fn is_safe_quad(quad: &[TexturedVertex; 4]) -> bool {
    quad.iter().all(|v| {
        v.pos[0].is_finite()
            && v.pos[1].is_finite()
            && v.pos[0].abs() <= 1_000_000.0
            && v.pos[1].abs() <= 1_000_000.0
    })
}

/// Premultiply straight-alpha RGBA8 bytes so they match the premultiplied-alpha
/// textured pipeline; already-premultiplied or fully opaque inputs borrow the
/// slice verbatim without copying.
pub fn premultiply_rgba_if_needed(data: &[u8], premultiplied: bool) -> std::borrow::Cow<'_, [u8]> {
    if premultiplied || !data.as_chunks::<4>().0.iter().any(|px| px[3] < 255) {
        return std::borrow::Cow::Borrowed(data);
    }
    let mut out = data.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Upload raw RGBA8 pixels to an `Rgba8Unorm` texture and return its view so
/// multiple samplers (e.g., bilinear and nearest-magnification) can share one
/// GPU texture without duplicating VRAM.
pub fn upload_rgba_texture_view(
    ctx: &GpuContext,
    source: (u32, u32),
    (width, height): (u32, u32),
    data: &[u8],
) -> wgpu::TextureView {
    // Average premultiplied pixels before sampling. A single bilinear lookup
    // can miss whole rows or columns when an image is reduced.
    let filtered;
    let data = if source == (width, height) {
        data
    } else {
        filtered = zpdf_image::box_downscale_rgba(data, source.0, source.1, width, height);
        &filtered
    };
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("zpdf-image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    // queue.write_texture accepts an arbitrary row pitch (no 256-byte alignment).
    ctx.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        size,
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// Build an image bind group for `view` using the bilinear (`interpolate == true`)
/// or nearest-magnification (`interpolate == false`) sampler.
pub fn image_bind_group(
    ctx: &GpuContext,
    view: &wgpu::TextureView,
    interpolate: bool,
) -> wgpu::BindGroup {
    let sampler = if interpolate {
        &ctx.pipelines.sampler
    } else {
        &ctx.pipelines.nearest_mag_sampler
    };
    ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("zpdf-image-bg"),
        layout: &ctx.pipelines.tex_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}
