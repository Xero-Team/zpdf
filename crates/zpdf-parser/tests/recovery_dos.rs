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
