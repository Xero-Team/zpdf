//! Full-document rewrite: garbage-collect and re-serialize a PDF from its
//! object graph.
//!
//! Unlike the incremental writer (which appends to the original bytes), the
//! rewriter emits a **fresh file** containing only the objects reachable from
//! the trailer (`/Root`, `/Info`), renumbered densely from 1. This:
//!
//! - drops unreachable objects (orphans from incremental edits, dead page
//!   trees, superseded object generations);
//! - inlines objects out of object streams (`/ObjStm` containers are not
//!   themselves reachable and disappear);
//! - **decrypts**: `PdfFile::resolve` transparently decrypts strings and
//!   stream payloads, so rewriting an encrypted document (opened with its
//!   password) produces a plain-text equivalent — `/Encrypt` is dropped;
//! - optionally Flate-compresses streams that carry no `/Filter`.
//!
//! Stream payloads are otherwise copied verbatim (still filter-encoded), so
//! content is preserved byte-for-byte.

use std::collections::HashMap;
use std::io;

use zpdf_core::{ObjectId, PdfDict, PdfName, PdfObject, PdfStream, Result};
use zpdf_parser::PdfFile;

#[cfg(feature = "encrypt")]
use crate::encrypt::{EncryptionConfig, Encryptor};
use crate::serialize::{write_object, write_stream};
use crate::{flate_compress, invalid_data};

/// The PDF/A conformance profile to convert *to* (see [`PdfaConvertConfig`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfaProfile {
    /// ISO 19005-1 Level B (PDF/A-1b): PDF 1.4 model, no transparency.
    A1b,
    /// ISO 19005-2 Level B (PDF/A-2b): PDF 1.7 model, transparency allowed.
    A2b,
    /// ISO 19005-3 Level B (PDF/A-3b): PDF/A-2 plus the `/AF` associated-files
    /// mechanism — embedded files are permitted but must be referenced from a
    /// catalog/page `/AF` array whose file-spec carries `/AFRelationship`.
    /// Conversion synthesizes a catalog `/AF` array (with `/AFRelationship
    /// /Unspecified`) for any existing `/Names /EmbeddedFiles` entries that
    /// lack one, so the output passes `validate --profile pdfa-3b`.
    A3b,
}

/// PDF/A conversion options. When set on [`RewriteOptions::pdfa`],
/// [`rewrite_pdf`] injects a `GTS_PDFA1` output intent + sRGB ICC profile,
/// writes a `pdfaid` XMP packet, strips PDF/A-forbidden features (JavaScript,
/// launch actions, embedded files / transparency for A-1b), corrects the
/// header version, and ensures a trailer `/ID`. For PDF/A-3b it additionally
/// synthesizes the catalog `/AF` array for existing embedded files. The
/// conversion is best-effort: the output is checked against
/// [`zpdf_document::pdfa::validate`] for the same profile, but run an external
/// conformance checker such as veraPDF before relying on it for archiving.
#[derive(Debug, Clone)]
pub struct PdfaConvertConfig {
    pub profile: PdfaProfile,
    /// An ICC profile to embed as the `/DestOutputProfile` (defaults to sRGB
    /// when `None`).
    pub icc: Option<Vec<u8>>,
    /// A TrueType fallback program embedded as `/FontFile2` for non-embedded
    /// simple fonts (best-effort — the program may not match the original
    /// font's glyphs, but satisfies PDF/A's embedding requirement). `None`
    /// leaves non-embedded fonts as-is (the result will not conform on fonts).
    pub fallback_font: Option<Vec<u8>>,
}

/// Options for [`rewrite_pdf`].
#[derive(Debug, Clone)]
pub struct RewriteOptions {
    /// Flate-compress streams that have no `/Filter` and are at least 64
    /// bytes. Streams that already carry a filter are never touched.
    pub compress_uncompressed: bool,
    /// Encrypt the output (Standard security handler). The source is written
    /// decrypted-then-re-encrypted, so this also re-keys an encrypted input.
    #[cfg(feature = "encrypt")]
    pub encrypt: Option<EncryptionConfig>,
    /// Downsample FlateDecode RGB/Gray images whose longer side exceeds this
    /// many pixels (box filter, halved until within bounds). `None` keeps all
    /// images at original resolution. DCT/JPX/CCITT images are never resampled
    /// (they would have to be re-encoded).
    pub max_image_dimension: Option<u32>,
    /// Convert the output to PDF/A (inject output intent + XMP, strip
    /// forbidden features, fix the header version). Mutually exclusive with
    /// `encrypt` (PDF/A forbids encryption).
    pub pdfa: Option<PdfaConvertConfig>,
}

impl Default for RewriteOptions {
    fn default() -> Self {
        Self {
            compress_uncompressed: true,
            #[cfg(feature = "encrypt")]
            encrypt: None,
            max_image_dimension: None,
            pdfa: None,
        }
    }
}

/// Rewrite `source` as a fresh, garbage-collected PDF. See module docs.
pub fn rewrite_pdf(source: &PdfFile, options: &RewriteOptions) -> Result<Vec<u8>> {
    let root = source
        .trailer
        .get_ref("Root")
        .map_err(|_| invalid_data("trailer missing /Root"))?;
    let info = source.trailer.get_ref("Info").ok();

    // Pass 1: breadth-first reachability walk building old-id → new-number
    // mapping in discovery order (root first, so the catalog is object 1).
    let mut map: HashMap<ObjectId, u32> = HashMap::new();
    let mut order: Vec<ObjectId> = Vec::new();
    let mut queue: Vec<ObjectId> = vec![root];
    if let Some(info_id) = info {
        queue.push(info_id);
    }
    for id in &queue {
        map.insert(*id, 0); // placeholder, numbered below
    }
    let mut head = 0;
    while head < queue.len() {
        let id = queue[head];
        head += 1;
        order.push(id);
        let obj = source.resolve(id)?;
        collect_refs(&obj, &mut map, &mut queue);
    }
    for (n, id) in order.iter().enumerate() {
        map.insert(*id, (n + 1) as u32);
    }

    // Encryptor, when requested. The /ID first element doubles as RC4 key
    // input, so fix it before any object is emitted: keep the original ID or
    // derive a fresh one from the content.
    let id_first: Vec<u8> = match source.trailer.get("ID") {
        Some(PdfObject::Array(a)) => match a.first() {
            Some(PdfObject::String(s)) if !s.0.is_empty() => s.0.clone(),
            _ => derive_file_id(source),
        },
        _ => derive_file_id(source),
    };
    #[cfg(feature = "encrypt")]
    let encryptor = match &options.encrypt {
        Some(config) => Some(Encryptor::new(config, &id_first)?),
        None => None,
    };

    // PDF/A conversion edits (if requested), computed against the completed
    // walk's old→new map so transforms are pre-renumbered and injected objects
    // get final numbers continuing past the walked set.
    let pdfa_edits = match &options.pdfa {
        Some(cfg) => crate::pdfa_convert::prepare(source, &order, &map, cfg)?,
        None => crate::pdfa_convert::PdfaEdits::default(),
    };
    let pdfa_active = options.pdfa.is_some();
    #[cfg(feature = "encrypt")]
    if pdfa_active && encryptor.is_some() {
        return Err(invalid_data(
            "--pdfa cannot be combined with --encrypt (PDF/A forbids encryption)",
        )
        .into());
    }

    // Pass 2: serialize in new-number order.
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(pdfa_edits.header.as_bytes());
    out.extend_from_slice(b"\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets: Vec<u64> = Vec::with_capacity(order.len());
    for (n, id) in order.iter().enumerate() {
        let new_num = (n + 1) as u32;
        offsets.push(out.len() as u64);
        // Use the PDF/A transform (already renumbered) when one exists for this
        // object; otherwise resolve+renumber the original.
        let mut obj = if let Some(t) = pdfa_edits.transforms.get(id) {
            t.clone()
        } else {
            renumber(&source.resolve(*id)?, &map)
        };
        if let Some(max_dim) = options.max_image_dimension {
            if let PdfObject::Stream(stream) = &mut obj {
                if let Some(smaller) = downsample_image_stream(stream, max_dim, source.limits()) {
                    *stream = smaller;
                }
            }
        }
        #[cfg(feature = "encrypt")]
        if let Some(enc) = &encryptor {
            let new_id = ObjectId(new_num, 0);
            enc.try_encrypt_strings(&mut obj, new_id)?;
            if let PdfObject::Stream(stream) = &mut obj {
                // Compress-then-encrypt: run the optional compression first so
                // ciphertext is not (incompressibly) recompressed.
                let (dict, data) = prepared_stream_parts(stream, options.compress_uncompressed);
                let encrypted = enc.try_encrypt_bytes(new_id, &data)?;
                *stream = PdfStream {
                    dict,
                    data: encrypted.into(),
                };
                write_stream(&mut out, new_num, 0, &stream.dict, &stream.data)
                    .map_err(zpdf_core::Error::Io)?;
                continue;
            }
            write_object(&mut out, new_num, 0, &obj).map_err(zpdf_core::Error::Io)?;
            continue;
        }
        emit(&mut out, new_num, obj, options).map_err(zpdf_core::Error::Io)?;
    }

    // Emit the PDF/A injected objects (ICC, output intent, XMP, fallback font
    // files) after the walked set, in ascending object-number order so the
    // xref offsets stay ascending.
    for (num, extra) in &pdfa_edits.extras {
        offsets.push(out.len() as u64);
        match extra {
            crate::pdfa_convert::ExtraObj::Object(obj) => {
                write_object(&mut out, *num, 0, obj).map_err(zpdf_core::Error::Io)?
            }
            crate::pdfa_convert::ExtraObj::Stream(dict, data) => {
                write_stream(&mut out, *num, 0, dict, data).map_err(zpdf_core::Error::Io)?
            }
        }
    }

    // The /Encrypt dictionary itself is stored in the clear, after all
    // encrypted objects.
    #[cfg(feature = "encrypt")]
    let encrypt_ref = match &encryptor {
        Some(enc) => {
            let num = (order.len() + 1) as u32;
            offsets.push(out.len() as u64);
            write_object(
                &mut out,
                num,
                0,
                &PdfObject::Dict(enc.encrypt_dict().clone()),
            )
            .map_err(zpdf_core::Error::Io)?;
            Some(ObjectId(num, 0))
        }
        None => None,
    };
    #[cfg(not(feature = "encrypt"))]
    let encrypt_ref: Option<ObjectId> = None;

    // Xref table + trailer.
    let xref_pos = out.len();
    let size = offsets.len() + 1;
    out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        if *offset > 9_999_999_999 {
            return Err(invalid_data("xref offset exceeds ten decimal digits").into());
        }
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    let mut trailer = PdfDict::new();
    trailer.insert(PdfName::new("Size"), PdfObject::Integer(size as i64));
    trailer.insert(
        PdfName::new("Root"),
        PdfObject::Ref(ObjectId(map[&root], 0)),
    );
    if let Some(info_id) = info {
        if let Some(&n) = map.get(&info_id) {
            trailer.insert(PdfName::new("Info"), PdfObject::Ref(ObjectId(n, 0)));
        }
    }
    if let Some(enc_ref) = encrypt_ref {
        trailer.insert(PdfName::new("Encrypt"), PdfObject::Ref(enc_ref));
        // An encrypted file MUST carry /ID; write the exact bytes the key was
        // derived from.
        trailer.insert(
            PdfName::new("ID"),
            PdfObject::Array(vec![
                PdfObject::String(zpdf_core::PdfString(id_first.clone())),
                PdfObject::String(zpdf_core::PdfString(id_first)),
            ]),
        );
    } else if let Some(id_arr @ PdfObject::Array(_)) = source.trailer.get("ID") {
        // Keep the original /ID (first element identifies the document across
        // revisions); /Prev is intentionally dropped.
        trailer.insert(PdfName::new("ID"), id_arr.clone());
    } else if pdfa_active {
        // PDF/A requires a trailer /ID; the source had none, so write a fresh
        // one derived from the document content.
        trailer.insert(
            PdfName::new("ID"),
            PdfObject::Array(vec![
                PdfObject::String(zpdf_core::PdfString(id_first.clone())),
                PdfObject::String(zpdf_core::PdfString(id_first)),
            ]),
        );
    }
    out.extend_from_slice(b"trailer\n");
    crate::serialize::serialize_dict(&mut out, &trailer).map_err(zpdf_core::Error::Io)?;
    out.extend_from_slice(format!("\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes());
    Ok(out)
}

/// A stable /ID for files that lack one: MD5-free digest of length + head
/// bytes (uniqueness matters, cryptographic strength does not).
fn derive_file_id(source: &PdfFile) -> Vec<u8> {
    use sha2::Digest;
    let data = source.data();
    let mut h = sha2::Sha256::new();
    h.update((data.len() as u64).to_le_bytes());
    h.update(&data[..data.len().min(1024)]);
    h.finalize()[..16].to_vec()
}

/// The (dict, data) a stream would serialize as under the compression option,
/// without writing it. Mirrors [`emit`]'s stream arm.
#[cfg(feature = "encrypt")]
fn prepared_stream_parts(stream: &PdfStream, compress: bool) -> (PdfDict, Vec<u8>) {
    let has_filter = stream.dict.get("Filter").is_some();
    if compress && !has_filter && stream.data.len() >= 64 {
        let compressed = flate_compress(&stream.data);
        if compressed.len() < stream.data.len() {
            let mut dict = stream.dict.clone();
            dict.insert(
                PdfName::new("Filter"),
                PdfObject::Name(PdfName::new("FlateDecode")),
            );
            return (dict, compressed);
        }
    }
    (stream.dict.clone(), stream.data.to_vec())
}

/// Box-filter downsample an 8-bit Flate (or unfiltered) DeviceRGB/DeviceGray
/// image XObject whose longer side exceeds `max_dim`. Returns the replacement
/// stream, or `None` when the image is not eligible (other filters, palettes,
/// masks, unusual bit depths) or already small enough.
fn downsample_image_stream(
    stream: &PdfStream,
    max_dim: u32,
    limits: &zpdf_core::ParseLimits,
) -> Option<PdfStream> {
    let dict = &stream.dict;
    if dict.get_name("Subtype").ok() != Some("Image") {
        return None;
    }
    // Only self-contained 8-bit gray/RGB images: no palette, no masking that
    // would change geometry-sensitive semantics.
    match dict.get("Filter") {
        None => {}
        Some(PdfObject::Name(n)) if n.as_str() == "FlateDecode" => {}
        _ => return None,
    }
    if dict.get("Mask").is_some() || dict.get("Decode").is_some() {
        return None;
    }
    // A predictor would make raw zlib output non-sample data; skip rather
    // than corrupt.
    if dict.get("DecodeParms").is_some() || dict.get("DP").is_some() {
        return None;
    }
    if dict.get_i64("BitsPerComponent").ok() != Some(8) {
        return None;
    }
    let channels: u32 = match dict.get_name("ColorSpace").ok() {
        Some("DeviceRGB") => 3,
        Some("DeviceGray") => 1,
        _ => return None,
    };
    let width = u32::try_from(dict.get_i64("Width").ok()?).ok()?;
    let height = u32::try_from(dict.get_i64("Height").ok()?).ok()?;
    if width.max(height) <= max_dim || width == 0 || height == 0 {
        return None;
    }
    if (width as u64).saturating_mul(height as u64) > limits.max_image_pixels {
        return None;
    }
    let row = (width as usize).checked_mul(channels as usize)?;
    // The declared sample size is the only amount this pass can legitimately
    // use. Reject images whose *expected* size already exceeds the decoded
    // budget, and cap the zlib read so a bomb cannot expand past it.
    let expected = row.checked_mul(height as usize)?;
    if expected as u64 > limits.max_decoded_stream_bytes {
        return None;
    }

    // Decode the sample data.
    let raw: Vec<u8> = if dict.get("Filter").is_some() {
        use flate2::read::ZlibDecoder;
        use std::io::Read;
        let decoder = ZlibDecoder::new(stream.data.as_ref());
        let mut buf = Vec::new();
        decoder.take(expected as u64).read_to_end(&mut buf).ok()?;
        buf
    } else {
        stream.data.get(..expected)?.to_vec()
    };
    if raw.len() < expected {
        return None;
    }

    // Halve repeatedly until within bounds (cheap, avoids resample kernels).
    let mut cur = raw;
    let (mut w, mut h) = (width, height);
    while w.max(h) > max_dim && w >= 2 && h >= 2 {
        let (nw, nh) = (w / 2, h / 2);
        let next_len = (nw as usize)
            .checked_mul(nh as usize)?
            .checked_mul(channels as usize)?;
        let mut next = vec![0u8; next_len];
        for y in 0..nh as usize {
            for x in 0..nw as usize {
                for c in 0..channels as usize {
                    let idx = |xx: usize, yy: usize| (yy * w as usize + xx) * channels as usize + c;
                    let sum = cur[idx(2 * x, 2 * y)] as u32
                        + cur[idx(2 * x + 1, 2 * y)] as u32
                        + cur[idx(2 * x, 2 * y + 1)] as u32
                        + cur[idx(2 * x + 1, 2 * y + 1)] as u32;
                    next[(y * nw as usize + x) * channels as usize + c] = (sum / 4) as u8;
                }
            }
        }
        cur = next;
        w = nw;
        h = nh;
    }
    if (w, h) == (width, height) {
        return None;
    }

    let mut new_dict = dict.clone();
    new_dict.insert(PdfName::new("Width"), PdfObject::Integer(w as i64));
    new_dict.insert(PdfName::new("Height"), PdfObject::Integer(h as i64));
    new_dict.insert(
        PdfName::new("Filter"),
        PdfObject::Name(PdfName::new("FlateDecode")),
    );
    // /Length is recomputed at serialization; a stale /DecodeParms could
    // corrupt decoding, so drop it (we write plain zlib).
    new_dict.0.remove(&PdfName::new("DecodeParms"));
    Some(PdfStream {
        dict: new_dict,
        data: flate_compress(&cur).into(),
    })
}

/// Queue every indirect reference in `obj` that has not been seen yet.
fn collect_refs(obj: &PdfObject, map: &mut HashMap<ObjectId, u32>, queue: &mut Vec<ObjectId>) {
    match obj {
        PdfObject::Ref(r) => {
            if !map.contains_key(r) {
                map.insert(*r, 0);
                queue.push(*r);
            }
        }
        PdfObject::Array(arr) => {
            for elem in arr {
                collect_refs(elem, map, queue);
            }
        }
        PdfObject::Dict(dict) => {
            for v in dict.0.values() {
                collect_refs(v, map, queue);
            }
        }
        PdfObject::Stream(stream) => {
            for v in stream.dict.0.values() {
                collect_refs(v, map, queue);
            }
        }
        _ => {}
    }
}

/// Structurally rewrite references through the completed mapping. A ref to an
/// unmapped object (impossible after a full walk, defensive) becomes null.
pub(crate) fn renumber(obj: &PdfObject, map: &HashMap<ObjectId, u32>) -> PdfObject {
    match obj {
        PdfObject::Ref(r) => match map.get(r) {
            Some(&n) => PdfObject::Ref(ObjectId(n, 0)),
            None => PdfObject::Null,
        },
        PdfObject::Array(arr) => PdfObject::Array(arr.iter().map(|e| renumber(e, map)).collect()),
        PdfObject::Dict(dict) => PdfObject::Dict(renumber_dict(dict, map)),
        PdfObject::Stream(stream) => PdfObject::Stream(PdfStream {
            dict: renumber_dict(&stream.dict, map),
            data: stream.data.clone(),
        }),
        other => other.clone(),
    }
}

pub(crate) fn renumber_dict(dict: &PdfDict, map: &HashMap<ObjectId, u32>) -> PdfDict {
    let mut out = PdfDict::new();
    for (k, v) in &dict.0 {
        out.insert(k.clone(), renumber(v, map));
    }
    out
}

/// Serialize one object, optionally Flate-compressing bare streams.
fn emit(out: &mut Vec<u8>, num: u32, obj: PdfObject, options: &RewriteOptions) -> io::Result<()> {
    match obj {
        PdfObject::Stream(stream) => {
            let has_filter = stream.dict.get("Filter").is_some();
            if options.compress_uncompressed && !has_filter && stream.data.len() >= 64 {
                let compressed = flate_compress(&stream.data);
                // Only keep the compressed form when it actually helps.
                if compressed.len() < stream.data.len() {
                    let mut dict = stream.dict.clone();
                    dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    return write_stream(out, num, 0, &dict, &compressed);
                }
            }
            write_stream(out, num, 0, &stream.dict, &stream.data)
        }
        other => write_object(out, num, 0, &other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zpdf_core::ParseLimits;

    fn rgb_image(width: i64, height: i64, data: Vec<u8>) -> PdfStream {
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Subtype"),
            PdfObject::Name(PdfName::new("Image")),
        );
        dict.insert(PdfName::new("Width"), PdfObject::Integer(width));
        dict.insert(PdfName::new("Height"), PdfObject::Integer(height));
        dict.insert(PdfName::new("BitsPerComponent"), PdfObject::Integer(8));
        dict.insert(
            PdfName::new("ColorSpace"),
            PdfObject::Name(PdfName::new("DeviceRGB")),
        );
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("FlateDecode")),
        );
        PdfStream {
            dict,
            data: data.into(),
        }
    }

    #[test]
    fn downsample_refuses_samples_above_the_decoded_budget() {
        // Declared samples are 3 MB but the caller allows 1 KiB. Reject before
        // touching the zlib stream, so no expansion work or allocation occurs.
        let stream = rgb_image(1000, 1000, flate_compress(&vec![0u8; 3_000_000]));
        let limits = ParseLimits {
            max_decoded_stream_bytes: 1024,
            ..ParseLimits::default()
        };
        assert!(downsample_image_stream(&stream, 100, &limits).is_none());
    }

    #[test]
    fn downsample_bounds_the_inflate_read_to_the_declared_size() {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;

        // A 4x4 RGB image (48 declared bytes) whose zlib stream inflates to
        // far more than that, followed by an invalid deflate block. Reading
        // only the declared size stops while surplus output is still pending,
        // so the garbage is never reached and the image downsamples; reading
        // the whole stream (as a bomb would make us) runs into it and fails.
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[200u8; 48]).unwrap();
        enc.write_all(&[7u8; 1 << 16]).unwrap();
        enc.flush().unwrap(); // sync flush: end on a block boundary
        let mut payload = enc.get_ref().clone();
        payload.extend_from_slice(&[0xFF; 8]); // BFINAL + reserved BTYPE 11
        let stream = rgb_image(4, 4, payload);

        let small = downsample_image_stream(&stream, 2, &ParseLimits::default())
            .expect("eligible image is downsampled from the declared samples");
        assert_eq!(small.dict.get_i64("Width").ok(), Some(2));
        assert_eq!(small.dict.get_i64("Height").ok(), Some(2));
    }
}
