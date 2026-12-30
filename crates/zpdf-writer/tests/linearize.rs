//! Linearization: the cross-reference tables must cover every object.
//!
//! Why this file exists: the in-module test asserts that the output parses
//! and declares `/Linearized`, and it passed while the output was badly
//! malformed — because `zpdf-parser` repairs a broken cross-reference table
//! by scanning for objects, so zpdf reading its own output papers over
//! exactly the defect under test. Any check that routes through our own
//! parser is therefore blind here; these assertions read the raw bytes.
//!
//! The defect this pins: the main table emitted `xref 0 3` (object 0 free,
//! then the linearization dict and hint stream — objects the *first-page*
//! table already covers) and `/Size 3`, so every object after the first-page
//! section existed in the body and in no table at all. On a four-page file
//! objects 11..25 were unreachable: `qpdf --check-linearization` reported
//! `/N does not match number of pages`, MuPDF reported `object out of range
//! (11 0 R); xref size 11`, and three of the four pages dangled.

use std::collections::HashSet;

use zpdf_writer::linearize_pdf;

/// A document with enough objects that the first-page section cannot cover
/// them all — the whole point is to have a "rest" section.
fn multipage_source() -> Vec<u8> {
    let mut b = zpdf_writer::builder::DocumentBuilder::new();
    for i in 0..4 {
        let p = b.add_page(612.0, 792.0);
        b.add_text(
            p,
            &format!("page {}", i + 1),
            50.0,
            700.0,
            "Helvetica",
            12.0,
            (0.0, 0.0, 0.0),
        )
        .unwrap();
    }
    b.build().unwrap()
}

/// Object numbers that appear as `N 0 obj` in the body.
fn body_objects(bytes: &[u8]) -> HashSet<u32> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = HashSet::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        if let (Some(n), Some("0"), Some("obj")) = (it.next(), it.next(), it.next()) {
            if let Ok(num) = n.parse::<u32>() {
                out.insert(num);
            }
        }
    }
    out
}

/// Object numbers covered by any `xref` subsection header in the file.
fn xref_covered(bytes: &[u8]) -> HashSet<u32> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = HashSet::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim() != "xref" {
            continue;
        }
        // Subsection headers are `start count`; entries are 20 bytes each.
        while let Some(peek) = lines.peek() {
            let parts: Vec<&str> = peek.split_whitespace().collect();
            if parts.len() == 2 {
                if let (Ok(start), Ok(count)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    lines.next();
                    for k in 0..count {
                        out.insert(start + k);
                        lines.next(); // the entry line
                    }
                    continue;
                }
            }
            break;
        }
    }
    out
}

fn trailer_size(bytes: &[u8]) -> Option<u32> {
    let text = String::from_utf8_lossy(bytes);
    let i = text.rfind("/Size")?;
    text[i + 5..]
        .split_whitespace()
        .next()?
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()
}

#[test]
fn every_body_object_is_covered_by_a_cross_reference_table() {
    let out = linearize_pdf(&zpdf_parser::PdfFile::parse(multipage_source()).unwrap()).unwrap();
    let body = body_objects(&out);
    let covered = xref_covered(&out);
    assert!(!body.is_empty(), "no objects were written at all");
    let missing: Vec<u32> = {
        let mut v: Vec<u32> = body.difference(&covered).copied().collect();
        v.sort_unstable();
        v
    };
    assert!(
        missing.is_empty(),
        "objects exist in the body but in no xref table: {missing:?} \
         (body={} objects, covered={} entries)",
        body.len(),
        covered.len(),
    );
}

#[test]
fn trailer_size_matches_the_highest_object_number() {
    let out = linearize_pdf(&zpdf_parser::PdfFile::parse(multipage_source()).unwrap()).unwrap();
    let highest = *body_objects(&out).iter().max().unwrap();
    let size = trailer_size(&out).expect("no /Size in any trailer");
    assert_eq!(
        size,
        highest + 1,
        "/Size must be one more than the highest object number \
         (qpdf: \"reported number of objects is not one plus the highest object number\")"
    );
}

#[test]
fn the_main_trailer_names_the_catalog() {
    // A reader that starts from the main table rather than following /Prev
    // from the first-page one has no other way to find /Root.
    let out = linearize_pdf(&zpdf_parser::PdfFile::parse(multipage_source()).unwrap()).unwrap();
    let text = String::from_utf8_lossy(&out);
    let main_trailer = text.rfind("trailer").expect("no trailer");
    assert!(
        text[main_trailer..].contains("/Root"),
        "the last trailer must carry /Root: {}",
        &text[main_trailer..(main_trailer + 80).min(text.len())]
    );
}

/// Build a multi-page PDF where page 1 links to later pages (via both `/Dest`
/// and `/A << /S /GoTo /D ... >>`) and every subsequent page chains to the
/// next (with the last page linking back to page 1).
fn linked_multipage_source(num_pages: usize) -> Vec<u8> {
    assert!(num_pages >= 25);
    let font_id = 3usize;
    let page_id = |i: usize| 4 + 3 * i;
    let content_id = |i: usize| 5 + 3 * i;
    let link_id = |i: usize| 6 + 3 * i;
    let extra_p1_link_id = 4 + 3 * num_pages;

    let kids: String = (0..num_pages)
        .map(|i| format!("{} 0 R", page_id(i)))
        .collect::<Vec<_>>()
        .join(" ");

    let mut objects: Vec<String> = Vec::with_capacity(extra_p1_link_id);
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
    objects.push(format!(
        "<< /Type /Pages /Kids [{kids}] /Count {num_pages} >>"
    ));
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());

    let filler = "The quick brown fox jumps over the lazy dog. ".repeat(8);
    for i in 0..num_pages {
        let annots = if i == 0 {
            format!("[{} 0 R {} 0 R]", link_id(0), extra_p1_link_id)
        } else {
            format!("[{} 0 R]", link_id(i))
        };
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 {font_id} 0 R >> >> \
             /Contents {} 0 R /Annots {annots} >>",
            content_id(i)
        ));

        let stream = format!("BT /F1 12 Tf 50 700 Td (Page {} - {filler}) Tj ET", i + 1);
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));

        let next_page = (i + 1) % num_pages;
        if i == 0 {
            // Direct /Dest pointing to page 2.
            objects.push(format!(
                "<< /Type /Annot /Subtype /Link /Rect [10 10 120 30] \
                 /Dest [{} 0 R /Fit] >>",
                page_id(next_page)
            ));
        } else {
            // Chained /GoTo action pointing to the next page (wrapping back to page 1).
            objects.push(format!(
                "<< /Type /Annot /Subtype /Link /Rect [10 10 120 30] \
                 /A << /S /GoTo /D [{} 0 R /Fit] >> >>",
                page_id(next_page)
            ));
        }
    }

    // Second link on page 1 using /A /GoTo targeting page 21 (0-based index 20).
    objects.push(format!(
        "<< /Type /Annot /Subtype /Link /Rect [10 40 120 60] \
         /A << /S /GoTo /D [{} 0 R /Fit] >> >>",
        page_id(20)
    ));

    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn object_offset(bytes: &[u8], obj_num: u32) -> usize {
    let marker = format!("{obj_num} 0 obj\n");
    bytes
        .windows(marker.len())
        .position(|w| w == marker.as_bytes())
        .unwrap_or_else(|| panic!("object {obj_num} not found in PDF bytes"))
}

#[test]
fn linearized_first_page_section_stops_at_linked_target_pages() {
    let num_pages = 40;
    let source = zpdf_parser::PdfFile::parse(linked_multipage_source(num_pages)).unwrap();
    let out = linearize_pdf(&source).unwrap();

    // Structural xref coverage and /Size checks.
    let body = body_objects(&out);
    let covered = xref_covered(&out);
    assert!(body.is_subset(&covered), "all body objects must be in xref");
    assert_eq!(
        trailer_size(&out),
        Some(*body.iter().max().unwrap() + 1),
        "/Size must equal highest object number + 1"
    );

    // Reparse cleanly and check /E vs /L on the linearization dict (object 1).
    let reopened = zpdf_parser::PdfFile::parse(out.clone()).unwrap();
    let lin_dict = reopened
        .resolve(zpdf_core::ObjectId(1, 0))
        .unwrap()
        .as_dict()
        .unwrap()
        .clone();
    let file_len = lin_dict.get_i64("L").unwrap() as u64;
    let first_page_end = lin_dict.get_i64("E").unwrap() as u64;
    assert_eq!(file_len, out.len() as u64);
    assert!(
        first_page_end * 4 < file_len,
        "first-page section /E ({first_page_end}) must be a small fraction of /L ({file_len})"
    );

    // Document must open with all pages intact.
    let doc = zpdf_document::PdfDocument::open(out.clone()).unwrap();
    assert_eq!(doc.page_count(), num_pages);

    // Page 1's link annotations must stay inside the first-page section (< /E),
    // while the pages they target must stay in the second section (>= /E).
    let page1 = doc.page(0).unwrap();
    assert_eq!(page1.annots.len(), 2);
    let first_page_end = first_page_end as usize;

    let mut targets = Vec::new();
    for &annot_id in &page1.annots {
        assert!(
            object_offset(&out, annot_id.0) < first_page_end,
            "page 1 link annotation {annot_id:?} must stay in the first-page section"
        );
        let annot_dict = doc.file().resolve(annot_id).unwrap();
        let annot_dict = annot_dict.as_dict().unwrap();
        let target_ref = if let Some(dest) = annot_dict.get("Dest") {
            dest.as_array().unwrap()[0].as_ref().unwrap()
        } else {
            let action = annot_dict.get("A").unwrap().as_dict().unwrap();
            action.get("D").unwrap().as_array().unwrap()[0]
                .as_ref()
                .unwrap()
        };
        assert!(
            object_offset(&out, target_ref.0) >= first_page_end,
            "linked target page {target_ref:?} must remain in the second section"
        );
        targets.push(target_ref);
    }

    // Verify the renumbered link targets still point to page 2 and page 21.
    let page2_id = doc.page(1).unwrap().id;
    let page21_id = doc.page(20).unwrap().id;
    assert_eq!(targets, vec![page2_id, page21_id]);

    // Verify content on both first and last pages decodes cleanly.
    let p1_content = doc
        .file()
        .resolve_stream_data(doc.page(0).unwrap().contents[0])
        .unwrap();
    assert!(String::from_utf8_lossy(&p1_content).contains("Page 1 -"));
    let p40_content = doc
        .file()
        .resolve_stream_data(doc.page(num_pages - 1).unwrap().contents[0])
        .unwrap();
    assert!(String::from_utf8_lossy(&p40_content).contains("Page 40 -"));
}
