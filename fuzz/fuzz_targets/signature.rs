#![no_main]
//! Fuzz CMS / PKCS#7 digital signature verification (`zpdf_document::signature`)
//! and X.509 certificate-chain / trust-anchor parsing (`zpdf_document::trust`)
//! directly on arbitrary CMS/DER bytes.
//!
//! Invariant: never panic, never hang, never over-allocate.

use libfuzzer_sys::fuzz_target;
use zpdf_core::ParseLimits;
use zpdf_document::signature::parse_signatures;
use zpdf_document::trust::{parse_trust_anchors, verify_certificate_chain};
use zpdf_parser::PdfFile;

const SUB_FILTERS: &[&str] = &[
    "adbe.pkcs7.detached",
    "adbe.pkcs7.sha1",
    "ETSI.CAdES.detached",
];

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Build a minimal valid PDF embedding `cms` inside a `/Sig` field's `/Contents`
/// with a valid `/ByteRange` covering the bytes before and after `/Contents`.
fn build_signed_pdf(sub_filter: &str, cms: &[u8]) -> Vec<u8> {
    let hex = hex_encode(cms);
    let mut pdf = b"%PDF-1.7\n".to_vec();

    let off1 = pdf.len();
    pdf.extend_from_slice(
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [3 0 R] >> >>\nendobj\n",
    );
    let off2 = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off3 = pdf.len();
    pdf.extend_from_slice(b"3 0 obj\n<< /FT /Sig /T (Sig1) /V 4 0 R >>\nendobj\n");

    let off4 = pdf.len();
    let br_placeholder = "[0000000000 0000000000 0000000000 0000000000]";
    pdf.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /{sub_filter} /ByteRange "
        )
        .as_bytes(),
    );
    let br_pos = pdf.len();
    pdf.extend_from_slice(br_placeholder.as_bytes());
    pdf.extend_from_slice(b" /Contents ");
    let contents_start = pdf.len();
    pdf.push(b'<');
    pdf.extend_from_slice(hex.as_bytes());
    pdf.push(b'>');
    let contents_end = pdf.len();
    pdf.extend_from_slice(b" >>\nendobj\n");

    let xref = pdf.len();
    pdf.extend_from_slice(
        format!(
            "xref\n0 5\n\
             0000000000 65535 f \n\
             {off1:010} 00000 n \n\
             {off2:010} 00000 n \n\
             {off3:010} 00000 n \n\
             {off4:010} 00000 n \n\
             trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        )
        .as_bytes(),
    );

    let after_len = pdf.len() - contents_end;
    let br_actual = format!(
        "[{:010} {:010} {:010} {:010}]",
        0, contents_start, contents_end, after_len
    );
    debug_assert_eq!(br_actual.len(), br_placeholder.len());
    pdf[br_pos..br_pos + br_placeholder.len()].copy_from_slice(br_actual.as_bytes());
    pdf
}

fuzz_target!(|data: &[u8]| {
    let (&sel, cms) = match data.split_first() {
        Some(pair) => pair,
        None => return,
    };
    // Keep synthetic PDF hex encoding bounded.
    let cms = &cms[..cms.len().min(64 * 1024)];

    // 1. Exercise X.509 trust-anchor parsing and CMS certificate-chain verification.
    let anchors = parse_trust_anchors(cms);
    let _ = verify_certificate_chain(cms, &anchors, Some(1_700_000_000));
    if let Some(split) = cms.len().checked_div(2).filter(|&s| s > 0) {
        let (anchor_bytes, sig_bytes) = cms.split_at(split);
        let split_anchors = parse_trust_anchors(anchor_bytes);
        let _ = verify_certificate_chain(sig_bytes, &split_anchors, None);
    }

    // 2. Exercise full CMS SignedData / SignerInfo / digest / crypto / CRL path.
    let sub_filter = SUB_FILTERS[(sel as usize) % SUB_FILTERS.len()];
    let pdf = build_signed_pdf(sub_filter, cms);
    let limits = ParseLimits {
        max_stream_bytes: 1024 * 1024,
        max_decoded_stream_bytes: 1024 * 1024,
        ..Default::default()
    };
    if let Ok(file) = PdfFile::parse_with_limits(pdf, limits) {
        let _ = parse_signatures(&file);
    }
});
