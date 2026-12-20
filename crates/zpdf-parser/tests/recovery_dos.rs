use std::io::Write;
use std::time::{Duration, Instant};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use zpdf_core::{Error, ObjectId, ParseLimits};
use zpdf_parser::PdfFile;

fn zlib_compress(bytes: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(bytes).unwrap();
    enc.finish().unwrap()
}

fn build_unsized_streams_pdf(target_bytes: usize, with_eof_endstream: bool) -> Vec<u8> {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut i = 1u32;
    while d.len() < target_bytes {
        d.extend_from_slice(format!("{i} 0 obj\n<< >>\nstream\n").as_bytes());
        i += 1;
    }
    if with_eof_endstream {
        d.extend_from_slice(b"\nendstream\nendobj\n");
    }
    d.extend_from_slice(b"startxref\n99999\n%%EOF\n");
    d
}

fn build_unclosed_strings_pdf(target_bytes: usize) -> Vec<u8> {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut i = 1u32;
    while d.len() < target_bytes {
        d.extend_from_slice(format!("{i} 0 obj (\n").as_bytes());
        i += 1;
    }
    d.extend_from_slice(b"startxref\n99999\n%%EOF\n");
    d
}

fn build_single_line_comments_pdf(target_bytes: usize) -> Vec<u8> {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut i = 1u32;
    while d.len() < target_bytes {
        d.extend_from_slice(format!("{i} 0 obj % ").as_bytes());
        i += 1;
    }
    d.extend_from_slice(b"\nstartxref\n99999\n%%EOF\n");
    d
}

fn build_ref_lookahead_comments_pdf(target_bytes: usize) -> Vec<u8> {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut i = 1u32;
    while d.len() < target_bytes {
        d.extend_from_slice(format!("{i} 0 obj 1 % ").as_bytes());
        i += 1;
    }
    d.extend_from_slice(b"\nstartxref\n99999\n%%EOF\n");
    d
}

fn build_overlapping_unsized_objstm_pdf(target_bytes: usize, with_eof_endstream: bool) -> Vec<u8> {
    let mut d = b"%PDF-1.5\n".to_vec();
    let mut i = 1u32;
    while d.len() < target_bytes {
        d.extend_from_slice(
            format!("{i} 0 obj <</Type /ObjStm /N 1 /First 4>> stream\n").as_bytes(),
        );
        i += 1;
    }
    if with_eof_endstream {
        d.extend_from_slice(b"\nendstream\nendobj\n");
    }
    d.extend_from_slice(b"startxref\n99999\n%%EOF\n");
    d
}

fn build_overlapping_sized_objstm_pdf(target_bytes: usize) -> Vec<u8> {
    let mut d = b"%PDF-1.5\n".to_vec();
    let mut patches: Vec<(usize, usize)> = Vec::new();
    let mut i = 1u32;
    while d.len() < target_bytes {
        let prefix = format!("{i} 0 obj <</Type /ObjStm /N 1 /First 4 /Length ");
        d.extend_from_slice(prefix.as_bytes());
        let len_pos = d.len();
        d.extend_from_slice(b"00000000>> stream\n");
        let body_start = d.len();
        patches.push((len_pos, body_start));
        i += 1;
    }
    let body_end = d.len();
    d.extend_from_slice(b"\nendstream\nendobj\nstartxref\n99999\n%%EOF\n");
    for (len_pos, body_start) in patches {
        let len = body_end - body_start;
        let formatted = format!("{len:08}");
        d[len_pos..len_pos + 8].copy_from_slice(formatted.as_bytes());
    }
    d
}

#[test]
fn issue_210_unsized_streams_recovery_stays_linear() {
    // Previously ~40s for 1 MB due to O(n^2) endstream scans during recovery.
    for with_endstream in [false, true] {
        let data = build_unsized_streams_pdf(1024 * 1024, with_endstream);
        let t0 = Instant::now();
        let file = PdfFile::parse(data).expect("dict-only header recovery completes linearly");
        let parse_dt = t0.elapsed();
        assert!(
            parse_dt < Duration::from_secs(2),
            "1 MiB unsized-stream recovery (endstream={with_endstream}) took {parse_dt:?}"
        );

        // Resolving objects and scanning for pages after open must also stay linear
        // via the shared EndstreamIndex and dict-only scan path.
        let t1 = Instant::now();
        let pages = file.find_objects_by_type("Page");
        assert!(pages.is_empty());
        for obj_num in 1..=2_000u32 {
            let res = file.resolve(ObjectId(obj_num, 0));
            assert_eq!(res.is_ok(), with_endstream);
        }
        let resolve_dt = t1.elapsed();
        assert!(
            resolve_dt < Duration::from_secs(2),
            "post-recovery page scan + 2000 resolves (endstream={with_endstream}) took {resolve_dt:?}"
        );
    }
}

#[test]
fn overlapping_objstm_streams_abort_with_budget_error() {
    for (label, data) in [
        (
            "unsized without endstream",
            build_overlapping_unsized_objstm_pdf(256 * 1024, false),
        ),
        (
            "unsized with eof endstream",
            build_overlapping_unsized_objstm_pdf(256 * 1024, true),
        ),
        (
            "sized overlapping /Length",
            build_overlapping_sized_objstm_pdf(256 * 1024),
        ),
    ] {
        let t0 = Instant::now();
        let err = PdfFile::parse(data)
            .err()
            .unwrap_or_else(|| panic!("{label}: expected StreamSizeLimit error"));
        let dt = t0.elapsed();
        assert!(
            matches!(err, Error::StreamSizeLimit(_)),
            "{label}: expected StreamSizeLimit, got {err:?}"
        );
        assert!(dt < Duration::from_secs(2), "{label}: took {dt:?}");
    }
}

#[test]
fn unclosed_strings_and_comments_abort_with_budget_error() {
    for (label, data) in [
        ("unclosed strings", build_unclosed_strings_pdf(256 * 1024)),
        (
            "single-line comments",
            build_single_line_comments_pdf(256 * 1024),
        ),
        (
            "ref-lookahead comments",
            build_ref_lookahead_comments_pdf(256 * 1024),
        ),
    ] {
        let t0 = Instant::now();
        let err = PdfFile::parse(data)
            .err()
            .unwrap_or_else(|| panic!("{label}: expected StreamSizeLimit error"));
        let dt = t0.elapsed();
        assert!(
            matches!(err, Error::StreamSizeLimit(_)),
            "{label}: expected StreamSizeLimit, got {err:?}"
        );
        assert!(dt < Duration::from_secs(2), "{label}: took {dt:?}");
    }
}

#[test]
fn valid_xref_unresolved_root_does_not_swallow_recovery_budget_error() {
    // A syntactically valid xref with an unresolved /Root triggers recovery.
    // When recovery exhausts its byte budget, PdfFile::parse must return Err
    // rather than silently falling back to the unresolved xref table.
    let mut d = build_unclosed_strings_pdf(256 * 1024);
    let xref_off = d.len();
    d.extend_from_slice(
        format!(
            "xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 /Root 999999 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
        )
        .as_bytes(),
    );
    let err = PdfFile::parse(d).err().expect("expected StreamSizeLimit");
    assert!(
        matches!(err, Error::StreamSizeLimit(_)),
        "expected StreamSizeLimit, got {err:?}"
    );
}

#[test]
fn overlapping_objstm_member_offsets_abort_with_budget_error() {
    // A single ObjStm whose header points many alternating members at the same
    // large unclosed-string body must not re-lex that buffer quadratically.
    let body = format!("({}", "A".repeat(32 * 1024));
    let mut header = String::new();
    for idx in 0..40u32 {
        let obj_num = 100 + idx;
        let off = if idx % 2 == 0 { 0 } else { body.len() };
        header.push_str(&format!("{obj_num} {off} "));
    }
    let first = header.len();
    let payload = format!("{header}{body}");
    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(
        format!(
            "1 0 obj\n<< /Type /ObjStm /N 40 /First {first} /Length {} >>\nstream\n{payload}\nendstream\nendobj\n",
            payload.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(b"startxref\n99999\n%%EOF\n");

    let err = PdfFile::parse(d).err().expect("expected StreamSizeLimit");
    assert!(
        matches!(err, Error::StreamSizeLimit(_)),
        "expected StreamSizeLimit, got {err:?}"
    );
}

#[test]
fn valid_xref_with_unsized_streams_page_scan_stays_linear() {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    offsets.push((1u32, d.len()));
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    offsets.push((2u32, d.len()));
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    offsets.push((3u32, d.len()));
    d.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>\nendobj\n",
    );
    let mut next_id = 4u32;
    while d.len() < 256 * 1024 {
        offsets.push((next_id, d.len()));
        d.extend_from_slice(format!("{next_id} 0 obj\n<< >>\nstream\n").as_bytes());
        next_id += 1;
    }
    let xref_off = d.len();
    d.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for (_, off) in &offsets {
        d.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    d.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );

    let t0 = Instant::now();
    let file = PdfFile::parse(d).expect("valid xref opens cleanly");
    let pages = file.find_objects_by_type("Page");
    assert_eq!(pages, vec![ObjectId(3, 0)]);
    let dt = t0.elapsed();
    assert!(dt < Duration::from_secs(2), "page scan took {dt:?}");
}

#[test]
fn legitimate_damaged_pdf_with_unsized_streams_still_recovers() {
    // Non-overlapping streams with missing/indirect /Length (common in Acrobat
    // output) must continue to recover cleanly, including an unsized /ObjStm
    // carrying the catalog.
    let catalog = "<< /Type /Catalog /Pages 2 0 R >>";
    let pages = "<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
    let header = format!("1 0 2 {} ", catalog.len() + 1);
    let objstm_body = format!("{header}{catalog} {pages}");

    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(
        b"10 0 obj\n<< /Length 99 0 R >>\nstream\nBT /F1 12 Tf (Hello) Tj ET\nendstream\nendobj\n",
    );
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /ObjStm /N 2 /First {} /Length 98 0 R >>\nstream\n{objstm_body}\nendstream\nendobj\n",
            header.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 10 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
    );
    d.extend_from_slice(b"startxref\n999999\n%%EOF\n");

    let file = PdfFile::parse_with_limits(d, ParseLimits::default())
        .expect("legitimate damaged PDF with unsized streams must recover");
    assert_eq!(file.trailer.get_ref("Root").unwrap(), ObjectId(1, 0));
    let content = file.resolve(ObjectId(10, 0)).unwrap();
    assert_eq!(
        content.as_stream().unwrap().data.as_ref(),
        b"BT /F1 12 Tf (Hello) Tj ET"
    );
    assert_eq!(file.find_objects_by_type("Page"), vec![ObjectId(3, 0)]);
}

#[test]
fn cumulative_flate_objstm_budget_exhaustion_errors() {
    // Two Flate-compressed /ObjStm containers that each fit individually under
    // `max_decoded_stream_bytes`, but exceed it cumulatively. Recovery must
    // propagate `Error::StreamSizeLimit` instead of silently dropping the
    // second container's members.
    let pad = "A".repeat(200);
    let body1 = format!("10 0 ({pad})");
    let first1 = "10 0 ".len();
    let body2 = format!("11 0 ({pad})");
    let first2 = "11 0 ".len();
    let z1 = zlib_compress(body1.as_bytes());
    let z2 = zlib_compress(body2.as_bytes());

    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    d.extend_from_slice(
        format!(
            "3 0 obj\n<< /Type /ObjStm /Filter /FlateDecode /N 1 /First {first1} /Length {} >>\nstream\n",
            z1.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(&z1);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /ObjStm /Filter /FlateDecode /N 1 /First {first2} /Length {} >>\nstream\n",
            z2.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(&z2);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(b"startxref\n999999\n%%EOF\n");

    let single_len = body1.len() as u64;
    let combined_len = (body1.len() + body2.len()) as u64;
    let tight_limit = single_len + 16;
    assert!(tight_limit < combined_len);

    let err = PdfFile::parse_with_limits(
        d.clone(),
        ParseLimits {
            max_decoded_stream_bytes: tight_limit,
            ..Default::default()
        },
    )
    .err()
    .expect("cumulative Flate ObjStm decode budget exhaustion must error");
    assert!(
        matches!(err, Error::StreamSizeLimit(limit) if limit == tight_limit),
        "expected StreamSizeLimit({tight_limit}), got {err:?}"
    );

    let file = PdfFile::parse_with_limits(
        d,
        ParseLimits {
            max_decoded_stream_bytes: combined_len,
            ..Default::default()
        },
    )
    .expect("exact cumulative budget must recover both containers");
    assert!(file.resolve(ObjectId(10, 0)).is_ok());
    assert!(file.resolve(ObjectId(11, 0)).is_ok());
}

#[test]
fn corrupt_flate_objstm_still_skipped_when_within_budget() {
    let body = b"10 0 << /Type /Catalog /Pages 2 0 R >>";
    let first = b"10 0 ".len();
    let valid_z = zlib_compress(body);
    let corrupt_z = b"not valid zlib data at all!!";

    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    d.extend_from_slice(
        format!(
            "3 0 obj\n<< /Type /ObjStm /Filter /FlateDecode /N 1 /First {first} /Length {} >>\nstream\n",
            corrupt_z.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(corrupt_z);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /ObjStm /Filter /FlateDecode /N 1 /First {first} /Length {} >>\nstream\n",
            valid_z.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(&valid_z);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(b"startxref\n999999\n%%EOF\n");

    let file = PdfFile::parse(d).expect("corrupt Flate ObjStm should be skipped leniently");
    assert_eq!(file.trailer.get_ref("Root").unwrap(), ObjectId(10, 0));
}

#[test]
fn explicit_compressed_root_reuses_first_objstm_decode() {
    // Older direct catalog + explicit trailer pointing /Root at a different
    // catalog inside an /ObjStm whose decoded size equals the exact decode
    // budget. Validating the explicit /Root must reuse the first decode instead
    // of decoding and charging the container twice.
    let body = b"10 0 << /Type /Catalog /Pages 2 0 R >>";
    let first = b"10 0 ".len();
    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Old true >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    d.extend_from_slice(
        format!(
            "5 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Length {} >>\nstream\n",
            body.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(body);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(b"trailer\n<< /Root 10 0 R >>\nstartxref\n999999\n%%EOF\n");

    let file = PdfFile::parse_with_limits(
        d,
        ParseLimits {
            max_decoded_stream_bytes: body.len() as u64,
            ..Default::default()
        },
    )
    .expect("exact decode budget must suffice when explicit /Root is compressed");
    assert_eq!(file.trailer.get_ref("Root").unwrap(), ObjectId(10, 0));
}

#[test]
fn recovery_prefers_newest_objstm_revision() {
    // Incremental save replaces object 20 inside a later /ObjStm container.
    let old_body = b"20 0 << /Type /Page /Version 1 >>";
    let new_body = b"20 0 << /Type /Page /Version 2 >>";
    let first = b"20 0 ".len();

    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [20 0 R] /Count 1 >>\nendobj\n");
    d.extend_from_slice(
        format!(
            "3 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Length {} >>\nstream\n",
            old_body.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(old_body);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Length {} >>\nstream\n",
            new_body.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(new_body);
    d.extend_from_slice(b"\nendstream\nendobj\n");
    d.extend_from_slice(b"startxref\n999999\n%%EOF\n");

    let file = PdfFile::parse(d).expect("recovery opens file");
    let obj = file.resolve(ObjectId(20, 0)).unwrap();
    assert_eq!(obj.as_dict().unwrap().get_i64("Version").unwrap(), 2);
}

#[test]
fn malformed_later_xref_stream_does_not_override_valid_earlier_xref_stream() {
    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    d.extend_from_slice(b"4 0 obj\n<< /Producer (valid) >>\nendobj\n");
    d.extend_from_slice(
        b"5 0 obj\n<< /Type /XRef /Size 6 /Root 1 0 R /Info 4 0 R /W [1 2 1] /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    // Later truncated /Type /XRef stream with no endstream and a bogus /Encrypt.
    d.extend_from_slice(
        b"6 0 obj\n<< /Type /XRef /Size 7 /Root 1 0 R /Encrypt 99 0 R /W [1 2 1] >>\nstream\ngarbage",
    );

    let file = PdfFile::parse(d).expect("valid earlier XRef stream should win over malformed one");
    assert_eq!(file.trailer.get_ref("Info").unwrap(), ObjectId(4, 0));
    assert!(file.trailer.get("Encrypt").is_none());
}

#[test]
fn declared_length_with_long_whitespace_before_endstream_preserves_payload() {
    // Payload contains literal "endstream"; declared /Length is followed by
    // >64 spaces before the real `endstream` keyword.
    let body = b"AAendstreamBB";
    let ws = " ".repeat(100);
    let mut d = format!("5 0 obj\n<< /Length {} >>\nstream\n", body.len()).into_bytes();
    d.extend_from_slice(body);
    d.extend_from_slice(ws.as_bytes());
    d.extend_from_slice(b"endstream\nendobj\n");

    let obj = zpdf_parser::ObjectParser::new(&d, &ParseLimits::default())
        .parse_indirect_at(0)
        .unwrap();
    assert_eq!(obj.as_stream().unwrap().data.as_ref(), body);
}

#[test]
fn dict_scan_does_not_replace_valid_scalar_with_unfinished_append() {
    let mut d = b"%PDF-1.4\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = d.len();
    d.extend_from_slice(b"3 0 obj\n42\nendobj\n");
    let xref_off = d.len();
    d.extend_from_slice(
        format!(
            "xref\n0 4\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} 00000 n \n"
        )
        .as_bytes(),
    );
    d.extend_from_slice(
        format!("trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    // Unfinished incremental append redefining 3 0 as a /Type /Page dict.
    d.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n");

    let file = PdfFile::parse(d).unwrap();
    let pages = file
        .find_objects_matching_dict(100, |dict| dict.get_name("Type").ok() == Some("Page"))
        .unwrap();
    assert!(
        pages.is_empty(),
        "valid scalar in live xref must not fall back to appended page: {pages:?}"
    );
}

#[test]
fn dict_scan_propagates_budget_exhaustion_across_objstms_and_refs() {
    // 1. Multiple distinct compressed /ObjStm containers exceeding max_decoded_stream_bytes.
    let pad = "C".repeat(200);
    let body1 = format!("10 0 << /Note ({pad}) >>");
    let body2 = format!("11 0 << /Note ({pad}) >>");
    let first = "10 0 ".len();
    let mut d = b"%PDF-1.5\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = d.len();
    d.extend_from_slice(
        format!(
            "3 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Length {} >>\nstream\n{body1}\nendstream\nendobj\n",
            body1.len()
        )
        .as_bytes(),
    );
    let off4 = d.len();
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Length {} >>\nstream\n{body2}\nendstream\nendobj\n",
            body2.len()
        )
        .as_bytes(),
    );
    let xref_off = d.len();
    // XRef stream indexing objects 1..=4 (InUse) and 10, 11 (Compressed).
    let mut entries = Vec::new();
    let mut push_entry = |ty: u8, f2: u32, f3: u8| {
        entries.push(ty);
        entries.extend_from_slice(&f2.to_be_bytes());
        entries.push(f3);
    };
    push_entry(0, 0, 255);
    push_entry(1, off1 as u32, 0);
    push_entry(1, off2 as u32, 0);
    push_entry(1, off3 as u32, 0);
    push_entry(1, off4 as u32, 0);
    push_entry(2, 3, 0);
    push_entry(2, 4, 0);
    d.extend_from_slice(
        format!(
            "5 0 obj\n<< /Type /XRef /Size 12 /Index [0 5 10 2] /W [1 4 1] /Root 1 0 R /Length {} >>\nstream\n",
            entries.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(&entries);
    d.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{xref_off}\n%%EOF\n").as_bytes());

    let tight = body1.len() as u64 + 16;
    let file = PdfFile::parse_with_limits(
        d,
        ParseLimits {
            max_decoded_stream_bytes: tight,
            ..Default::default()
        },
    )
    .unwrap();
    let err = file
        .find_objects_matching_dict(100, |_| false)
        .expect_err("compressed streams exceeding scan decode budget must error");
    assert!(matches!(err, Error::StreamSizeLimit(limit) if limit == tight));

    // 2. Many indirect refs pointing at a large uncached target with zero object cache.
    let mut d2 = b"%PDF-1.4\n".to_vec();
    let mut offs = Vec::new();
    offs.push((1u32, d2.len()));
    d2.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    offs.push((2u32, d2.len()));
    d2.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let big_target = format!("3 0 obj\n<< /Blob ({}) >>\nendobj\n", "X".repeat(8192));
    offs.push((3u32, d2.len()));
    d2.extend_from_slice(big_target.as_bytes());
    for id in 4..=60u32 {
        offs.push((id, d2.len()));
        d2.extend_from_slice(format!("{id} 0 obj\n3 0 R\nendobj\n").as_bytes());
    }
    let xref_off2 = d2.len();
    d2.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
    for (_, off) in &offs {
        d2.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    d2.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off2}\n%%EOF\n",
            offs.len() + 1
        )
        .as_bytes(),
    );
    let file2 = PdfFile::parse_with_limits(
        d2,
        ParseLimits {
            max_object_cache_bytes: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let err2 = file2
        .find_objects_matching_dict(100, |_| false)
        .expect_err("repeated uncached ref hops exceeding raw scan budget must error");
    assert!(matches!(err2, Error::StreamSizeLimit(_)));
}

#[test]
fn lazy_repair_propagates_recovery_budget_exhaustion() {
    let mut d = b"%PDF-1.4\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let xref_off = d.len();
    d.extend_from_slice(
        format!("xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n")
            .as_bytes(),
    );
    d.extend_from_slice(
        format!("trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    // Append pathological unclosed strings that exhaust the lazy repair scan budget.
    let mut id = 10u32;
    while d.len() < 256 * 1024 {
        d.extend_from_slice(format!("{id} 0 obj (\n").as_bytes());
        id += 1;
    }

    let file = PdfFile::parse(d).expect("valid xref opens without recovery");
    // Resolving a missing object triggers lazy repair; budget exhaustion must
    // surface as StreamSizeLimit instead of silently turning into PdfObject::Null.
    let err = file
        .resolve(ObjectId(999, 0))
        .expect_err("lazy repair budget exhaustion must error");
    assert!(
        matches!(err, Error::StreamSizeLimit(_)),
        "expected StreamSizeLimit, got {err:?}"
    );
}

#[test]
fn cached_null_still_falls_back_to_repaired_page_in_dict_scan() {
    // Live xref points object 3 at `null`; an appended object 3 is a valid /Page.
    // Resolving 3 first caches `PdfObject::Null`, yet the dictionary scan must
    // still consult the repair table and discover the repaired page.
    let mut d = b"%PDF-1.4\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    let off3 = d.len();
    d.extend_from_slice(b"3 0 obj\nnull\nendobj\n");
    let xref_off = d.len();
    d.extend_from_slice(
        format!(
            "xref\n0 4\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} 00000 n \n"
        )
        .as_bytes(),
    );
    d.extend_from_slice(
        format!("trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    d.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>\nendobj\n",
    );

    let file = PdfFile::parse(d).unwrap();
    assert_eq!(
        file.resolve(ObjectId(3, 0)).unwrap(),
        zpdf_core::PdfObject::Null
    );
    let pages = file
        .find_objects_matching_dict(10, |dict| dict.get_name("Type").ok() == Some("Page"))
        .unwrap();
    assert_eq!(pages, vec![ObjectId(3, 0)]);
}

#[test]
fn objstm_size_limit_persists_on_repeat_and_allows_smaller_repaired_revision() {
    let big_body = format!("10 0 << /Note ({}) >>", "A".repeat(400));
    let big_z = zlib_compress(big_body.as_bytes());
    let small_body = b"10 0 << /Type /Page /Ok true >>";
    let small_z = zlib_compress(small_body);
    let first = "10 0 ".len();

    let build = |append_smaller: bool| {
        let mut d = b"%PDF-1.5\n".to_vec();
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = d.len();
        d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let off3 = d.len();
        d.extend_from_slice(
            format!(
                "3 0 obj\n<< /Type /ObjStm /Filter /FlateDecode /N 1 /First {first} /Length {} >>\nstream\n",
                big_z.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&big_z);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = d.len();
        let mut entries = Vec::new();
        let mut push = |ty: u8, f2: u32, f3: u8| {
            entries.push(ty);
            entries.extend_from_slice(&f2.to_be_bytes());
            entries.push(f3);
        };
        push(0, 0, 255);
        push(1, off1 as u32, 0);
        push(1, off2 as u32, 0);
        push(1, off3 as u32, 0);
        push(2, 3, 0);
        d.extend_from_slice(
            format!(
                "4 0 obj\n<< /Type /XRef /Size 11 /Index [0 4 10 1] /W [1 4 1] /Root 1 0 R /Length {} >>\nstream\n",
                entries.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&entries);
        d.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
        );
        if append_smaller {
            d.extend_from_slice(
                format!(
                    "3 0 obj\n<< /Type /ObjStm /Filter /FlateDecode /N 1 /First {first} /Length {} >>\nstream\n",
                    small_z.len()
                )
                .as_bytes(),
            );
            d.extend_from_slice(&small_z);
            d.extend_from_slice(b"\nendstream\nendobj\n");
        }
        d
    };

    let limit = 128u64;
    // Without a smaller replacement, repeated resolves must keep returning StreamSizeLimit.
    let file_no_rep = PdfFile::parse_with_limits(
        build(false),
        ParseLimits {
            max_decoded_stream_bytes: limit,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        file_no_rep.resolve(ObjectId(10, 0)),
        Err(Error::StreamSizeLimit(l)) if l == limit
    ));
    assert!(matches!(
        file_no_rep.resolve(ObjectId(10, 0)),
        Err(Error::StreamSizeLimit(l)) if l == limit
    ));

    // With a smaller replacement container at a newer offset, both ordinary
    // resolution and pre-resolution dictionary discovery recover it.
    let file_rep = PdfFile::parse_with_limits(
        build(true),
        ParseLimits {
            max_decoded_stream_bytes: limit,
            ..Default::default()
        },
    )
    .unwrap();
    let obj = file_rep.resolve(ObjectId(10, 0)).unwrap();
    assert_eq!(obj.as_dict().unwrap().get_name("Type").unwrap(), "Page");

    let file_scan_first = PdfFile::parse_with_limits(
        build(true),
        ParseLimits {
            max_decoded_stream_bytes: limit,
            ..Default::default()
        },
    )
    .unwrap();
    let pages = file_scan_first
        .find_objects_matching_dict(10, |dict| dict.get_name("Type").ok() == Some("Page"))
        .expect("dict scan must retry distinct repaired ObjStm revision");
    assert_eq!(pages, vec![ObjectId(10, 0)]);
}

#[test]
fn dict_scan_reuses_objstm_when_persistent_cache_is_zero() {
    // One ObjStm holding 4 members with `max_objstm_cache_bytes = 0` and
    // `max_decoded_stream_bytes` equal to just 1x the container size.
    // Reusing the decoded container within the scan avoids charging it 4x.
    let m1 = "<< /Type /Page /P 1 >>";
    let m2 = "<< /Type /Page /P 2 >>";
    let m3 = "<< /Type /Page /P 3 >>";
    let m4 = "<< /Type /Page /P 4 >>";
    let o1 = 0;
    let o2 = m1.len() + 1;
    let o3 = o2 + m2.len() + 1;
    let o4 = o3 + m3.len() + 1;
    let header = format!("10 {o1} 11 {o2} 12 {o3} 13 {o4} ");
    let body = format!("{header}{m1} {m2} {m3} {m4}");

    let mut d = b"%PDF-1.5\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = d.len();
    d.extend_from_slice(
        format!(
            "3 0 obj\n<< /Type /ObjStm /N 4 /First {} /Length {} >>\nstream\n{body}\nendstream\nendobj\n",
            header.len(),
            body.len()
        )
        .as_bytes(),
    );
    let xref_off = d.len();
    let mut entries = Vec::new();
    let mut push = |ty: u8, f2: u32, f3: u8| {
        entries.push(ty);
        entries.extend_from_slice(&f2.to_be_bytes());
        entries.push(f3);
    };
    push(0, 0, 255);
    push(1, off1 as u32, 0);
    push(1, off2 as u32, 0);
    push(1, off3 as u32, 0);
    for idx in 0..4u8 {
        push(2, 3, idx);
    }
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /XRef /Size 14 /Index [0 4 10 4] /W [1 4 1] /Root 1 0 R /Length {} >>\nstream\n",
            entries.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(&entries);
    d.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{xref_off}\n%%EOF\n").as_bytes());

    let file = PdfFile::parse_with_limits(
        d,
        ParseLimits {
            max_objstm_cache_bytes: 0,
            max_decoded_stream_bytes: body.len() as u64,
            ..Default::default()
        },
    )
    .unwrap();
    let pages = file
        .find_objects_matching_dict(10, |dict| dict.get_name("Type").ok() == Some("Page"))
        .unwrap();
    assert_eq!(
        pages,
        vec![
            ObjectId(10, 0),
            ObjectId(11, 0),
            ObjectId(12, 0),
            ObjectId(13, 0),
        ]
    );
    // A live-only scan must also fit all four real pages in one decode
    // budget, even after another scan has populated the repair table.
    let live = file
        .find_live_objects_matching_dict(10, |dict| dict.get_name("Type").ok() == Some("Page"))
        .unwrap();
    assert_eq!(live, pages);
}

#[test]
fn unreadable_later_catalog_stream_does_not_overwrite_valid_catalog() {
    let mut d = b"%PDF-1.4\n".to_vec();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    // Unterminated stream whose header dict looks like a catalog must not win.
    d.extend_from_slice(b"9 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nstream\ngarbage without end");

    let file = PdfFile::parse(d).expect("valid earlier catalog should survive");
    assert_eq!(file.trailer.get_ref("Root").unwrap(), ObjectId(1, 0));
}

#[test]
fn recovered_objstm_resolves_indirect_length_past_embedded_endstream() {
    // Uncompressed /ObjStm containing literal "endstream" inside a string before
    // its catalog member, with a defined indirect `/Length 9 0 R`.
    let m1 = "(literal endstream marker)";
    let m2 = "<< /Type /Catalog /Pages 2 0 R >>";
    let header = format!("10 0 11 {} ", m1.len() + 1);
    let body = format!("{header}{m1} {m2}");

    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(format!("9 0 obj\n{}\nendobj\n", body.len()).as_bytes());
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    d.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /ObjStm /N 2 /First {} /Length 9 0 R >>\nstream\n{body}\nendstream\nendobj\n",
            header.len()
        )
        .as_bytes(),
    );
    d.extend_from_slice(b"startxref\n999999\n%%EOF\n");

    let file = PdfFile::parse(d).expect("indirect /Length ObjStm should recover catalog");
    assert_eq!(file.trailer.get_ref("Root").unwrap(), ObjectId(11, 0));
}

#[test]
fn intermediate_filter_work_is_charged_even_when_later_stage_fails() {
    // Each /ObjStm runs [/ASCIIHexDecode /FlateDecode]: stage 1 decodes 200
    // non-zlib bytes (consuming 200 bytes of budget), then stage 2 fails with a
    // normal corrupt-deflate error. Two such containers must still exhaust a
    // 300-byte cumulative decode budget instead of skipping uncharged.
    let garbage_hex = "FF".repeat(200);
    let mut d = b"%PDF-1.5\n".to_vec();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    for id in [3u32, 4u32] {
        d.extend_from_slice(
            format!(
                "{id} 0 obj\n<< /Type /ObjStm /Filter [/ASCIIHexDecode /FlateDecode] /N 1 /First 4 /Length {} >>\nstream\n{garbage_hex}\nendstream\nendobj\n",
                garbage_hex.len()
            )
            .as_bytes(),
        );
    }
    d.extend_from_slice(b"startxref\n999999\n%%EOF\n");

    let err = PdfFile::parse_with_limits(
        d,
        ParseLimits {
            max_decoded_stream_bytes: 300,
            ..Default::default()
        },
    )
    .err()
    .expect("intermediate filter reservations before stage-2 failure must charge budget");
    assert!(
        matches!(err, Error::StreamSizeLimit(300)),
        "expected StreamSizeLimit(300), got {err:?}"
    );
}

#[test]
fn unterminated_live_stream_falls_back_to_repaired_page_in_dict_scan() {
    let mut d = b"%PDF-1.4\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = d.len();
    // Unterminated live stream with no `endstream` anywhere in the file.
    d.extend_from_slice(b"3 0 obj\n<< >>\nstream\nunterminated\n");
    let xref_off = d.len();
    d.extend_from_slice(
        format!(
            "xref\n0 4\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} 00000 n \n"
        )
        .as_bytes(),
    );
    d.extend_from_slice(
        format!("trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    // Appended valid /Page at object 3 (which `resolve(3)` recovers).
    d.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>\nendobj\n",
    );

    let file = PdfFile::parse(d).unwrap();
    let pages = file
        .find_objects_matching_dict(10, |dict| dict.get_name("Type").ok() == Some("Page"))
        .unwrap();
    assert_eq!(pages, vec![ObjectId(3, 0)]);
}

#[test]
fn resolved_dict_scan_skips_explicit_live_null_even_with_appended_page() {
    let mut d = b"%PDF-1.4\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = d.len();
    d.extend_from_slice(b"3 0 obj\nnull\nendobj\n");
    let off4 = d.len();
    d.extend_from_slice(b"4 0 obj\n<< /MediaBox [0 0 100 100] >>\nendobj\n");
    let xref_off = d.len();
    d.extend_from_slice(
        format!(
            "xref\n0 5\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} 00000 n \n{off4:010} 00000 n \n"
        )
        .as_bytes(),
    );
    d.extend_from_slice(
        format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    // Appended untyped page at object 3 (which `resolve(3)` will NOT return).
    d.extend_from_slice(b"3 0 obj\n<< /MediaBox [0 0 200 200] >>\nendobj\n");

    let file = PdfFile::parse(d).unwrap();
    let page_like = file
        .find_resolved_objects_matching_dict(10, |dict| {
            dict.get("Kids").is_none()
                && dict.get("Pages").is_none()
                && dict.get("MediaBox").is_some()
        })
        .unwrap();
    assert_eq!(page_like, vec![ObjectId(4, 0)]);
}

#[test]
fn resolved_dict_scan_skips_dangling_live_ref_even_with_appended_page() {
    let mut d = b"%PDF-1.4\n".to_vec();
    let off1 = d.len();
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = d.len();
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = d.len();
    // Live object 3 is a dangling reference to missing object 99.
    d.extend_from_slice(b"3 0 obj\n99 0 R\nendobj\n");
    let off4 = d.len();
    d.extend_from_slice(b"4 0 obj\n<< /MediaBox [0 0 100 100] >>\nendobj\n");
    let xref_off = d.len();
    d.extend_from_slice(
        format!(
            "xref\n0 5\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} 00000 n \n{off4:010} 00000 n \n"
        )
        .as_bytes(),
    );
    d.extend_from_slice(
        format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    // Appended untyped page at object 3 (which `resolve(3)` will NOT return).
    d.extend_from_slice(b"3 0 obj\n<< /MediaBox [0 0 200 200] >>\nendobj\n");

    let file = PdfFile::parse(d).unwrap();
    assert_eq!(
        file.resolve(ObjectId(3, 0)).unwrap(),
        zpdf_core::PdfObject::Null
    );
    let page_like = file
        .find_resolved_objects_matching_dict(10, |dict| {
            dict.get("Kids").is_none()
                && dict.get("Pages").is_none()
                && dict.get("MediaBox").is_some()
        })
        .unwrap();
    assert_eq!(page_like, vec![ObjectId(4, 0)]);
}

#[test]
fn free_or_mispointed_indirect_length_falls_back_to_repaired_integer_in_objstm() {
    for mispoint_length in [false, true] {
        // Object stream 3 holds member 10 (containing literal `endstream`) and
        // member 11 (a /Page dict after that literal). Its /Length is indirect
        // object 9, which the live xref either marks Free or mispoints at obj 1.
        let obj10 = b"(embedded endstream marker)";
        let obj11 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>";
        let header = format!("10 0 11 {} ", obj10.len());
        let mut stm = header.as_bytes().to_vec();
        stm.extend_from_slice(obj10);
        stm.extend_from_slice(obj11);

        let mut d = b"%PDF-1.5\n".to_vec();
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = d.len();
        d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let off3 = d.len();
        d.extend_from_slice(
            format!(
                "3 0 obj\n<< /Type /ObjStm /N 2 /First {} /Length 9 0 R >>\nstream\n",
                header.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&stm);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        // Physical length object 9 exists in the file, but xref marks it free or mispointed.
        d.extend_from_slice(format!("9 0 obj\n{}\nendobj\n", stm.len()).as_bytes());

        let xref_off = d.len();
        let entry9 = if mispoint_length {
            format!("{off1:010} 00000 n \n")
        } else {
            "0000000000 00001 f \n".to_string()
        };
        d.extend_from_slice(
            format!(
                "xref\n0 4\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} 00000 n \n9 1\n{entry9}"
            )
            .as_bytes(),
        );
        d.extend_from_slice(
            format!("trailer\n<< /Size 12 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );

        // Disable the persistent ObjStm cache so `resolve(11)` after the scan
        // exercises direct `indirect_length()` as well as `indirect_length_budgeted()`.
        let file = PdfFile::parse_with_limits(
            d,
            ParseLimits {
                max_objstm_cache_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let pages = file
            .find_objects_matching_dict(12, |dict| dict.get_name("Type").ok() == Some("Page"))
            .unwrap();
        assert_eq!(
            pages,
            vec![ObjectId(11, 0)],
            "mispoint_length={mispoint_length}: scan must recover page 11 past embedded endstream"
        );
        let page11 = file.resolve(ObjectId(11, 0)).unwrap();
        assert_eq!(
            page11.as_dict().unwrap().get_name("Type").ok(),
            Some("Page"),
            "mispoint_length={mispoint_length}: direct resolve with disabled objstm cache must also load page 11"
        );
    }
}
