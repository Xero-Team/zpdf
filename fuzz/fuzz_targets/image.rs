#![no_main]
//! Fuzz the `zpdf-image` decoder (`decode_image_xobject_resolved_with_limits`),
//! including JPEG 2000 (`/JPXDecode`), JPEG (`/DCTDecode`), stencil masks
//! (`/ImageMask true`), and raw sampled images across Gray/RGB/CMYK/Lab/Indexed
//! colour spaces and bit depths.
//!
//! Tight `ParseLimits` keep each iteration bounded while exercising pixel-cap
//! and dimension validation. Invariant: never panic, never hang, never
//! over-allocate past `ParseLimits`.

use libfuzzer_sys::fuzz_target;
use zpdf_core::{ParseLimits, PdfDict, PdfName, PdfObject};
use zpdf_image::{decode_image_xobject_resolved_with_limits, lab_colorspace, ResolvedColorSpace};

const BPC_CHOICES: &[i64] = &[1, 2, 4, 8, 16];

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        return;
    }
    let hdr0 = data[0];
    let hdr1 = data[1];
    let hdr2 = data[2];
    let hdr3 = data[3];
    let payload = &data[4..];

    let limits = ParseLimits {
        max_stream_bytes: 1024 * 1024,
        max_decoded_stream_bytes: 1024 * 1024,
        max_image_pixels: 256 * 256,
        ..Default::default()
    };

    let mut dict = PdfDict::new();
    dict.insert(
        PdfName::new("Type"),
        PdfObject::Name(PdfName::new("XObject")),
    );
    dict.insert(
        PdfName::new("Subtype"),
        PdfObject::Name(PdfName::new("Image")),
    );

    let mode = hdr0 & 0b111;
    let width = if hdr0 & 0x08 != 0 {
        // Occasionally test boundary/over-limit dimensions.
        match hdr1 & 0b11 {
            0 => 0,
            1 => -1,
            2 => 10_000,
            _ => 65_536,
        }
    } else {
        i64::from(hdr1).max(1)
    };
    let height = i64::from(hdr2).max(1);

    let mut resolved_cs: Option<ResolvedColorSpace> = None;

    match mode {
        0 | 1 => {
            // JPEG 2000 codestream path (`hayro-jpeg2000`).
            dict.insert(
                PdfName::new("Filter"),
                PdfObject::Name(PdfName::new("JPXDecode")),
            );
            if hdr0 & 0x10 != 0 {
                dict.insert(PdfName::new("Width"), PdfObject::Integer(width));
                dict.insert(PdfName::new("Height"), PdfObject::Integer(height));
            }
            let smask_in_data = i64::from((hdr3 >> 4) & 0b11);
            if smask_in_data > 0 {
                dict.insert(
                    PdfName::new("SMaskInData"),
                    PdfObject::Integer(smask_in_data),
                );
            }
            if mode == 1 {
                // Exercise PDF Indexed JPX path (raw indices, no JP2 palette expansion).
                let palette: Vec<u8> = (0..=255u8).flat_map(|i| [i, 255 - i, i / 2]).collect();
                resolved_cs = Some(ResolvedColorSpace::Indexed {
                    base: Box::new(ResolvedColorSpace::Rgb),
                    hival: 255,
                    lookup: palette,
                });
            }
        }
        2 => {
            // DCTDecode (JPEG) image XObject path.
            dict.insert(
                PdfName::new("Filter"),
                PdfObject::Name(PdfName::new("DCTDecode")),
            );
            dict.insert(PdfName::new("Width"), PdfObject::Integer(width));
            dict.insert(PdfName::new("Height"), PdfObject::Integer(height));
            dict.insert(PdfName::new("BitsPerComponent"), PdfObject::Integer(8));
            let cs = match hdr3 & 0b11 {
                0 => "DeviceGray",
                1 => "DeviceRGB",
                _ => "DeviceCMYK",
            };
            dict.insert(
                PdfName::new("ColorSpace"),
                PdfObject::Name(PdfName::new(cs)),
            );
        }
        3 => {
            // 1-bit stencil image mask.
            dict.insert(PdfName::new("Width"), PdfObject::Integer(width));
            dict.insert(PdfName::new("Height"), PdfObject::Integer(height));
            dict.insert(PdfName::new("ImageMask"), PdfObject::Bool(true));
            dict.insert(PdfName::new("BitsPerComponent"), PdfObject::Integer(1));
            if hdr3 & 0x01 != 0 {
                dict.insert(
                    PdfName::new("Decode"),
                    PdfObject::Array(vec![PdfObject::Integer(1), PdfObject::Integer(0)]),
                );
            }
        }
        _ => {
            // Raw sampled images across colour spaces and bit depths.
            let bpc = BPC_CHOICES[(hdr3 as usize) % BPC_CHOICES.len()];
            dict.insert(PdfName::new("Width"), PdfObject::Integer(width));
            dict.insert(PdfName::new("Height"), PdfObject::Integer(height));
            dict.insert(PdfName::new("BitsPerComponent"), PdfObject::Integer(bpc));
            match (hdr3 >> 3) & 0b111 {
                0 => {
                    dict.insert(
                        PdfName::new("ColorSpace"),
                        PdfObject::Name(PdfName::new("DeviceGray")),
                    );
                }
                1 => {
                    dict.insert(
                        PdfName::new("ColorSpace"),
                        PdfObject::Name(PdfName::new("DeviceRGB")),
                    );
                }
                2 => {
                    dict.insert(
                        PdfName::new("ColorSpace"),
                        PdfObject::Name(PdfName::new("DeviceCMYK")),
                    );
                }
                3 => {
                    let mut lab = PdfDict::new();
                    lab.insert(
                        PdfName::new("WhitePoint"),
                        PdfObject::Array(vec![
                            PdfObject::Real(0.9505),
                            PdfObject::Real(1.0),
                            PdfObject::Real(1.0890),
                        ]),
                    );
                    resolved_cs = Some(lab_colorspace(&lab));
                }
                _ => {
                    let hival = (hdr0 & 0x1f).max(1);
                    let lookup: Vec<u8> = (0..=((hival as usize + 1) * 3))
                        .map(|i| (i * 37) as u8)
                        .collect();
                    resolved_cs = Some(ResolvedColorSpace::Indexed {
                        base: Box::new(ResolvedColorSpace::Rgb),
                        hival,
                        lookup,
                    });
                }
            }
        }
    }

    let _ = decode_image_xobject_resolved_with_limits(
        payload,
        &dict,
        [0x22, 0x44, 0x66],
        resolved_cs,
        &limits,
    );
});
