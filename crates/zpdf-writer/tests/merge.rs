use std::io::Cursor;
use zpdf_document::PdfDocument;
use zpdf_parser::PdfFile;
use zpdf_writer::IncrementalWriter;

/// Build a small PDF with `n` pages, each with a distinct MediaBox width
/// (600 + page index) and a tiny content stream drawing a filled rect, so the
/// merged output's pages can be traced back to their source.
fn pdf_with_pages(n: usize, width_base: i32) -> Vec<u8> {
    let mut body: Vec<(u32, Vec<u8>)> = Vec::new();
    // 1: catalog, 2: pages root, 3..3+n: pages, 3+n..3+2n: content streams
    let mut kids = String::new();
    for i in 0..n {
        kids.push_str(&format!("{} 0 R ", 3 + i));
    }
    body.push((1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()));
    body.push((
        2,
        format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>").into_bytes(),
    ));
    for i in 0..n {
        let content_num = 3 + n + i;
        body.push((
            (3 + i) as u32,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} 792] /Contents {content_num} 0 R >>",
                width_base + i as i32
            )
            .into_bytes(),
        ));
    }
    let content = b"0 0 1 rg 10 10 100 100 re f";
    for i in 0..n {
        let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream.extend_from_slice(content);
        stream.extend_from_slice(b"\nendstream");
        body.push(((3 + n + i) as u32, stream));
    }

    let mut data = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0u64; body.len() + 1];
    for (num, content) in &body {
        offsets[*num as usize] = data.len() as u64;
        data.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        data.extend_from_slice(content);
        data.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = data.len();
    data.extend_from_slice(format!("xref\n0 {}\n", body.len() + 1).as_bytes());
    data.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets[1..] {
        data.extend_from_slice(format!("{:010} 00000 n \n", offset).as_bytes());
    }
    data.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            body.len() + 1,
            xref_pos
        )
        .as_bytes(),
    );
    data
}

fn merge(base: Vec<u8>, others: &[Vec<u8>]) -> Vec<u8> {
    let mut writer = IncrementalWriter::new(base).expect("writer");
    for other in others {
        let file = PdfFile::parse(other.clone()).expect("parse source");
        writer.append_document_pages(&file).expect("append");
    }
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");
    out.into_inner()
}

#[test]
fn merge_two_documents_page_count_and_order() {
    let a = pdf_with_pages(2, 600);
    let b = pdf_with_pages(3, 700);
    let merged = merge(a, &[b]);

    let doc = PdfDocument::open(merged).expect("open merged");
    assert_eq!(doc.page_count(), 5);

    // Pages 0-1 from A (widths 600, 601), pages 2-4 from B (700, 701, 702).
    for (i, w) in [600.0, 601.0, 700.0, 701.0, 702.0].iter().enumerate() {
        let page = doc.page(i).expect("page");
        assert_eq!(page.width(), *w, "page {i} width");
    }
}

#[test]
fn merged_pages_keep_their_content_streams() {
    let a = pdf_with_pages(1, 600);
    let b = pdf_with_pages(1, 700);
    let merged = merge(a, &[b]);

    let doc = PdfDocument::open(merged).expect("open merged");
    for i in 0..2 {
        let page = doc.page(i).expect("page");
        let content = doc.page_content_bytes(&page).expect("content");
        assert!(
            String::from_utf8_lossy(&content).contains("re f"),
            "page {i} content stream survived the copy"
        );
    }
}

#[test]
fn merge_three_documents() {
    let a = pdf_with_pages(1, 600);
    let b = pdf_with_pages(1, 700);
    let c = pdf_with_pages(2, 800);
    let merged = merge(a, &[b, c]);

    let doc = PdfDocument::open(merged).expect("open merged");
    assert_eq!(doc.page_count(), 4);
    assert_eq!(doc.page(3).expect("page").width(), 801.0);
}

#[test]
fn repeated_deletion_is_idempotent_and_cannot_delete_the_last_pages() {
    let mut writer = IncrementalWriter::new(pdf_with_pages(3, 600)).unwrap();
    writer.delete_pages(&[0]).unwrap();
    writer.delete_pages(&[0, 0]).unwrap();
    assert_eq!(writer.page_count(), 2);
    assert_eq!(writer.page_indices(), &[1, 2]);
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).unwrap();
    let doc = PdfDocument::open(out.into_inner()).unwrap();
    assert_eq!(doc.page_count(), 2);
    assert_eq!(
        doc.file()
            .resolve(zpdf_core::ObjectId(2, 0))
            .unwrap()
            .as_dict()
            .unwrap()
            .get_i64("Count")
            .unwrap(),
        2
    );
    assert!(writer.delete_pages(&[1, 2]).is_err());
    assert!(writer.rotate_page(0, 90).is_err());
    assert_eq!(writer.page_count(), 2);
}

#[test]
fn duplicate_source_pages_are_rejected_before_the_page_tree_changes() {
    let mut writer = IncrementalWriter::new(pdf_with_pages(1, 600)).unwrap();
    let source = PdfFile::parse(pdf_with_pages(1, 700)).unwrap();
    let mut before = Cursor::new(Vec::new());
    writer.write(&mut before).unwrap();
    assert!(writer.append_pages(&source, &[0, 0]).is_err());
    assert_eq!(writer.page_indices(), &[0]);
    let mut after = Cursor::new(Vec::new());
    writer.write(&mut after).unwrap();
    assert_eq!(before.into_inner(), after.into_inner());
    assert!(zpdf_writer::extract_pages(&source, &[0, 0]).is_err());
}

#[test]
fn reorder_uses_only_surviving_stable_indices_including_appended_pages() {
    let mut writer = IncrementalWriter::new(pdf_with_pages(3, 600)).unwrap();
    writer.delete_pages(&[0]).unwrap();
    assert!(writer.reorder_pages(&[2, 1, 0]).is_err());
    writer.reorder_pages(&[2, 1]).unwrap();
    writer
        .append_document_pages(&PdfFile::parse(pdf_with_pages(1, 700)).unwrap())
        .unwrap();
    assert_eq!(writer.page_indices(), &[2, 1, 3]);
    writer.reorder_pages(&[3, 1, 2]).unwrap();
    writer.rotate_page(3, 90).unwrap();
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).unwrap();
    let doc = PdfDocument::open(out.into_inner()).unwrap();
    assert_eq!(doc.page_count(), 3);
    for (index, width) in [700.0, 601.0, 602.0].into_iter().enumerate() {
        assert_eq!(doc.page(index).unwrap().width(), width);
    }
    assert_eq!(doc.page(0).unwrap().rotate, 90);
}

#[test]
fn append_selected_pages_in_custom_order() {
    let a = pdf_with_pages(1, 600);
    let b = pdf_with_pages(3, 700);

    let mut writer = IncrementalWriter::new(a).expect("writer");
    let file = PdfFile::parse(b).expect("parse");
    // Append page 2 then page 0 of B.
    writer.append_pages(&file, &[2, 0]).expect("append");
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");

    let doc = PdfDocument::open(out.into_inner()).expect("open");
    assert_eq!(doc.page_count(), 3);
    assert_eq!(doc.page(1).expect("page").width(), 702.0);
    assert_eq!(doc.page(2).expect("page").width(), 700.0);
}

#[test]
fn append_out_of_range_page_is_an_error() {
    let a = pdf_with_pages(1, 600);
    let b = pdf_with_pages(1, 700);
    let mut writer = IncrementalWriter::new(a).expect("writer");
    let file = PdfFile::parse(b).expect("parse");
    assert!(writer.append_pages(&file, &[1]).is_err());
}

#[test]
fn inherited_attributes_are_materialized() {
    // Source: MediaBox on the Pages node (inherited), not on the leaf.
    let mut data = b"%PDF-1.4\n".to_vec();
    let objs: Vec<(u32, &[u8])> = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>"),
        (
            2,
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 555 792] /Rotate 90 >>",
        ),
        (3, b"<< /Type /Page /Parent 2 0 R >>"),
    ];
    let mut offsets = vec![0u64; objs.len() + 1];
    for (num, content) in &objs {
        offsets[*num as usize] = data.len() as u64;
        data.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        data.extend_from_slice(content);
        data.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = data.len();
    data.extend_from_slice(format!("xref\n0 {}\n", objs.len() + 1).as_bytes());
    data.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets[1..] {
        data.extend_from_slice(format!("{:010} 00000 n \n", offset).as_bytes());
    }
    data.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );

    let base = pdf_with_pages(1, 600);
    let merged = merge(base, &[data]);
    let doc = PdfDocument::open(merged).expect("open");
    assert_eq!(doc.page_count(), 2);
    let page = doc.page(1).expect("page");
    assert_eq!(page.width(), 555.0, "inherited MediaBox materialized");
    assert_eq!(page.rotate, 90, "inherited Rotate materialized");
}

// ---------------------------------------------------------------------------
// append_document (full merge: outlines, AcroForm, OCGs)
// ---------------------------------------------------------------------------

/// A PDF with one page, a two-item outline, one text field, and one OCG.
fn rich_pdf(field_name: &str, title_prefix: &str) -> Vec<u8> {
    let objects = [
        // 1: catalog
        "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R /AcroForm << /Fields [7 0 R] >> \
           /OCProperties << /OCGs [8 0 R] /D << /ON [8 0 R] /OFF [] >> >> >>"
            .to_string(),
        // 2: pages root
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        // 3: page (also the widget's /P target)
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [7 0 R] >>".to_string(),
        // 4: outlines root
        "<< /Type /Outlines /First 5 0 R /Last 6 0 R /Count 2 >>".to_string(),
        // 5: outline item 1
        format!("<< /Title ({title_prefix} One) /Parent 4 0 R /Next 6 0 R /Dest [3 0 R /Fit] >>"),
        // 6: outline item 2
        format!("<< /Title ({title_prefix} Two) /Parent 4 0 R /Prev 5 0 R /Dest [3 0 R /Fit] >>"),
        // 7: text field doubling as its own widget
        format!(
            "<< /FT /Tx /T ({field_name}) /V (hello) /Type /Annot /Subtype /Widget \
               /Rect [100 700 300 720] /P 3 0 R >>"
        ),
        // 8: an OCG
        "<< /Type /OCG /Name (Layer A) >>".to_string(),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", i + 1, obj).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for ofs in offsets {
        pdf.extend_from_slice(format!("{ofs:010} 00000 n \n").as_bytes());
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

#[test]
fn append_document_merges_outlines_fields_and_ocgs() {
    let base = rich_pdf("name", "Base");
    let other = rich_pdf("name", "Other"); // deliberately colliding field name

    let mut writer = IncrementalWriter::new(base).expect("writer");
    let src = PdfFile::parse(other).expect("parse source");
    let appended = writer.append_document(&src).expect("append_document");
    assert_eq!(appended, 1);

    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");
    let bytes = out.into_inner();
    let doc = PdfDocument::open(bytes).expect("open merged");
    assert_eq!(doc.page_count(), 2);

    // Outline: four top-level items in order Base One, Base Two, Other One, Other Two.
    let outline = doc.outline();
    let titles: Vec<String> = outline.iter().map(|i| i.title.clone()).collect();
    assert_eq!(
        titles,
        vec!["Base One", "Base Two", "Other One", "Other Two"],
        "merged outline order"
    );

    // AcroForm: two fields, the second renamed on collision.
    let form = zpdf_document::AcroForm::parse(doc.file()).expect("acroform");
    let mut names: Vec<String> = form.fields.iter().map(|f| f.name.clone()).collect();
    names.sort();
    assert_eq!(names, vec!["name", "name_2"], "collision renaming");
}

#[test]
fn append_document_without_extras_still_works() {
    // Sources without outlines/forms/OCGs go through the same path.
    let base = pdf_with_pages(1, 600);
    let mut writer = IncrementalWriter::new(base).expect("writer");
    let src_bytes = pdf_with_pages(1, 700);
    let src = PdfFile::parse(src_bytes).expect("parse");
    let n = writer.append_document(&src).expect("append");
    assert_eq!(n, 1);
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");
    let doc = PdfDocument::open(out.into_inner()).expect("open");
    assert_eq!(doc.page_count(), 2);
}

/// Build a PDF from `(object number, body)` pairs with a classic xref.
fn pdf_from_objects(objects: &[(u32, String)]) -> Vec<u8> {
    let max_num = objects.iter().map(|(n, _)| *n).max().unwrap_or(0);
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0u64; max_num as usize + 1];
    for (num, body) in objects {
        offsets[*num as usize] = pdf.len() as u64;
        pdf.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", max_num + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets[1..] {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            max_num + 1
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn merged_named_links_and_outlines_keep_source_targets_despite_collisions() {
    use zpdf_core::PdfObject;
    let base = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Dests << /chapter [3 0 R /Fit] >> >>".into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Annots [4 0 R] >>".into(),
        ),
        (
            4,
            "<< /Subtype /Link /Rect [0 0 50 20] /Dest /chapter >>".into(),
        ),
    ]);
    for registry in [
        "/Names << /Dests 7 0 R >>",
        "/Dests << /chapter [4 0 R /Fit] /alias /chapter >>",
    ] {
        let source = pdf_from_objects(&[
            (1, format!("<< /Type /Catalog /Pages 2 0 R {registry} /Outlines 8 0 R >>")),
            (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 700 792] >>".into()),
            (3, "<< /Type /Page /Parent 2 0 R /Annots [5 0 R 10 0 R] >>".into()),
            (4, "<< /Type /Page /Parent 2 0 R /Annots [6 0 R] >>".into()),
            (5, "<< /Subtype /Link /Rect [0 0 50 20] /Dest (chapter) >>".into()),
            (6, "<< /Subtype /Link /Rect [0 0 50 20] /A << /S /GoToR /F (other.pdf) /D (chapter) >> >>".into()),
            (7, "<< /Names [(alias) (chapter) (chapter) << /D [4 0 R /Fit] >>] >>".into()),
            (8, "<< /Type /Outlines /First 9 0 R /Last 9 0 R /Count 1 >>".into()),
            (9, "<< /Title (chapter) /Parent 8 0 R /Dest (chapter) >>".into()),
            (10, "<< /Subtype /Link /Rect [0 20 50 40] /A << /S /GoTo /D /alias >> >>".into()),
        ]);
        let mut writer = IncrementalWriter::new(base.clone()).unwrap();
        writer
            .append_document(&PdfFile::parse(source).unwrap())
            .unwrap();
        let mut out = Cursor::new(Vec::new());
        writer.write(&mut out).unwrap();
        let doc = PdfDocument::open(out.into_inner()).unwrap();
        assert_eq!(doc.page_count(), 3);
        assert_eq!(
            doc.page_annotations(&doc.page(0).unwrap())[0]
                .dest
                .as_ref()
                .unwrap()
                .page,
            Some(0)
        );
        for link in doc.page_annotations(&doc.page(1).unwrap()) {
            assert_eq!(link.dest.unwrap().page, Some(2));
        }
        assert_eq!(doc.outline()[0].dest.as_ref().unwrap().page, Some(2));
        let target = doc.page(2).unwrap();
        assert_eq!(
            target.width(),
            700.0,
            "linked page keeps inherited dimensions"
        );
        let remote = doc.file().resolve(target.annots[0]).unwrap();
        let action = remote
            .as_dict()
            .unwrap()
            .get("A")
            .unwrap()
            .as_dict()
            .unwrap();
        assert!(
            matches!(action.get("D"), Some(PdfObject::String(s)) if s.as_bytes() == b"chapter")
        );
    }
}

#[test]
fn cyclic_named_destination_does_not_bind_to_destination_catalog() {
    use zpdf_core::PdfObject;
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Dests << /cycle /cycle >> >>".into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R] >>".into(),
        ),
        (
            4,
            "<< /Subtype /Link /Rect [0 0 50 20] /Dest /cycle >>".into(),
        ),
    ]);
    let bytes = merge(pdf_with_pages(1, 600), &[source]);
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(1).unwrap();
    let link = doc.file().resolve(page.annots[0]).unwrap();
    assert!(matches!(
        link.as_dict().unwrap().get("Dest"),
        Some(PdfObject::Null)
    ));
}

#[test]
fn extracted_form_keeps_hierarchy_defaults_and_only_selected_widgets() {
    use zpdf_core::PdfObject;
    use zpdf_document::FieldValue;
    let source = pdf_from_objects(&[
        (1,"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [7 0 R 9 0 R] /DA (/Helv 12 Tf 0 g) /DR << /Font << /Helv 10 0 R >> >> >> >>".into()),
        (2,"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (3,"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R] >>".into()),
        (4,"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [6 0 R 9 0 R] >>".into()),
        (5,"<< /Subtype /Widget /Rect [10 10 100 30] /Parent 8 0 R /P 3 0 R >>".into()),
        (6,"<< /Subtype /Widget /Rect [10 10 100 30] /Parent 8 0 R /P 4 0 R >>".into()),
        (7,"<< /T (group) /FT /Tx /Kids [8 0 R] >>".into()),
        (8,"<< /T (name) /Parent 7 0 R /V (old) /Kids [5 0 R 6 0 R] >>".into()),
        (9,"<< /Subtype /Widget /FT /Tx /T (excluded) /V (EXCLUDED_VALUE) /Rect [10 40 100 60] /P 4 0 R >>".into()),
        (10,"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into()),
    ]);
    let source = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&source, &[0]).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("EXCLUDED_VALUE"));
    let doc = PdfDocument::open(bytes.clone()).unwrap();
    assert_eq!(doc.page_count(), 1);
    let fields = &doc.acro_form().unwrap().fields;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].name, "group.name");
    assert_eq!(fields[0].widgets.len(), 1);
    let widget = doc.file().resolve(fields[0].widgets[0]).unwrap();
    assert_eq!(
        widget.as_dict().unwrap().get_ref("Parent").unwrap(),
        fields[0].field_id
    );
    assert_eq!(
        widget.as_dict().unwrap().get_ref("P").unwrap(),
        doc.page(0).unwrap().id
    );
    assert!(doc.page_annotations(&doc.page(0).unwrap())[0]
        .generated
        .is_some());
    let mut writer = IncrementalWriter::new(bytes).unwrap();
    let mut filler = zpdf_writer::FormFiller::new(&mut writer).unwrap();
    filler.set("group.name", "updated").unwrap();
    filler.finish().unwrap();
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).unwrap();
    let doc = PdfDocument::open(out.into_inner()).unwrap();
    assert!(
        matches!(&doc.acro_form().unwrap().fields[0].value,Some(FieldValue::Text(s)) if s=="updated")
    );
    assert!(matches!(
        doc.file()
            .resolve(doc.acro_form().unwrap().fields[0].field_id)
            .unwrap(),
        PdfObject::Dict(_)
    ));
}

#[test]
fn extracted_merged_widget_remains_fillable() {
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
        ),
        (
            4,
            "<< /Subtype /Widget /FT /Tx /T (name) /V (old) /Rect [10 10 100 30] /P 3 0 R >>"
                .into(),
        ),
    ]);
    let source = PdfFile::parse(source).unwrap();
    let doc = PdfDocument::open(zpdf_writer::extract_pages(&source, &[0]).unwrap()).unwrap();
    let field = &doc.acro_form().unwrap().fields[0];
    assert_eq!(field.field_id, field.widgets[0]);
    assert_eq!(field.name, "name");
}

#[test]
fn extraction_rejects_cyclic_field_trees() {
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
        ),
        (
            4,
            "<< /Subtype /Widget /FT /Tx /T (name) /Kids [4 0 R] /Rect [10 10 100 30] >>".into(),
        ),
    ]);
    let source = PdfFile::parse(source).unwrap();
    assert!(zpdf_writer::extract_pages(&source, &[0]).is_err());
}

#[test]
fn merge_recurses_through_pages_nodes_without_type() {
    // Interior nodes carrying /Kids but no /Type must still be walked; some
    // producers omit /Type on one level of the page tree.
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
        (2, "<< /Kids [3 0 R] /Count 2 >>".to_string()),
        (3, "<< /Kids [4 0 R 5 0 R] /Count 2 >>".to_string()),
        (
            4,
            "<< /Type /Page /Parent 3 0 R /MediaBox [0 0 700 792] >>".to_string(),
        ),
        (
            5,
            "<< /Type /Page /Parent 3 0 R /MediaBox [0 0 701 792] >>".to_string(),
        ),
    ]);

    let mut writer = IncrementalWriter::new(pdf_with_pages(1, 600)).expect("writer");
    let src = PdfFile::parse(source).expect("parse source");
    assert_eq!(writer.append_document(&src).expect("append"), 2);

    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");
    let doc = PdfDocument::open(out.into_inner()).expect("open merged");
    assert_eq!(doc.page_count(), 3);
    assert_eq!(doc.page(1).expect("page").width(), 700.0);
    assert_eq!(doc.page(2).expect("page").width(), 701.0);
}

#[test]
fn merged_separate_widgets_get_their_parent_back() {
    use zpdf_core::PdfObject;

    // Field 6 has a separate widget kid 7 (the layout produced by most form
    // designers). Page copying drops the widget's /Parent; the AcroForm merge
    // must restore it.
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] >> >>".to_string(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [7 0 R] >>".to_string(),
        ),
        (6, "<< /FT /Tx /T (name) /Kids [7 0 R] >>".to_string()),
        (
            7,
            "<< /Type /Annot /Subtype /Widget /Parent 6 0 R /Rect [100 700 300 720] /P 3 0 R >>"
                .to_string(),
        ),
    ]);

    let mut writer = IncrementalWriter::new(pdf_with_pages(1, 600)).expect("writer");
    let src = PdfFile::parse(source).expect("parse source");
    writer.append_document(&src).expect("append");

    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");
    let doc = PdfDocument::open(out.into_inner()).expect("open merged");

    let form = zpdf_document::AcroForm::parse(doc.file()).expect("acroform");
    let field = form
        .fields
        .iter()
        .find(|f| f.name == "name")
        .expect("merged field");
    assert_ne!(field.field_id, field.widgets[0], "separate widget");
    let widget = doc
        .file()
        .resolve(field.widgets[0])
        .expect("widget")
        .as_dict()
        .expect("widget dict")
        .clone();
    let parent = match widget.get("Parent") {
        Some(PdfObject::Ref(r)) => Some(*r),
        _ => None,
    };
    assert_eq!(
        parent,
        Some(field.field_id),
        "widget /Parent must point at the copied field"
    );
}

#[test]
fn page_with_stray_kids_is_still_a_page() {
    // An explicit /Type /Page wins over a bogus /Kids, exactly as the reader
    // classifies it, so the merge appends the pages the source shows.
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
        (
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /Kids [] /MediaBox [0 0 700 792] >>".to_string(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 701 792] >>".to_string(),
        ),
    ]);
    assert_eq!(PdfDocument::open(source.clone()).unwrap().page_count(), 2);

    let mut writer = IncrementalWriter::new(pdf_with_pages(1, 600)).expect("writer");
    let src = PdfFile::parse(source).expect("parse source");
    assert_eq!(writer.append_document(&src).expect("append"), 2);
}

/// The `/Parent` of `id` in `doc`, if it is a reference.
fn parent_of(doc: &PdfDocument, id: zpdf_core::ObjectId) -> Option<zpdf_core::ObjectId> {
    match doc.file().resolve(id).ok()?.as_dict().ok()?.get("Parent") {
        Some(zpdf_core::PdfObject::Ref(r)) => Some(*r),
        _ => None,
    }
}

#[test]
fn deep_cyclic_and_broken_field_trees_still_reparent_widgets() {
    // A 40-level field chain 10 → 11 → … → 49 ends in widget 7 on the page.
    // Field 10 also lists itself (a cycle) and a non-dictionary kid (99).
    let mut objects = vec![
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [10 0 R] >> >>".to_string(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [7 0 R] >>".to_string(),
        ),
        (
            7,
            "<< /Type /Annot /Subtype /Widget /FT /Tx /Parent 49 0 R \
             /Rect [100 700 300 720] /P 3 0 R >>"
                .to_string(),
        ),
        (99, "42".to_string()),
    ];
    for n in 10..50u32 {
        let kids = match n {
            10 => "[11 0 R 10 0 R 99 0 R 10 0 R]".to_string(),
            49 => "[7 0 R]".to_string(),
            _ => format!("[{} 0 R]", n + 1),
        };
        let parent = if n == 10 {
            String::new()
        } else {
            format!("/Parent {} 0 R", n - 1)
        };
        objects.push((n, format!("<< /T (f{n}) {parent} /Kids {kids} >>")));
    }
    objects.sort_by_key(|(n, _)| *n);

    let mut writer = IncrementalWriter::new(pdf_with_pages(1, 600)).expect("writer");
    let src = PdfFile::parse(pdf_from_objects(&objects)).expect("parse source");
    assert_eq!(writer.append_document(&src).expect("append"), 1);
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).expect("write");
    let doc = PdfDocument::open(out.into_inner()).expect("open merged");

    // From the merged widget, /Parent climbs all 40 field levels to f10.
    let page = doc.page(1).expect("merged page");
    let widget = match page.annots.first() {
        Some(id) => *id,
        None => panic!("merged page lost its widget"),
    };
    let mut at = widget;
    for _ in 0..40 {
        at = parent_of(&doc, at).expect("unbroken /Parent chain");
    }
    let root = doc.file().resolve(at).unwrap();
    let title = root.as_dict().unwrap().get("T").cloned();
    assert_eq!(
        title,
        Some(zpdf_core::PdfObject::String(zpdf_core::PdfString(
            b"f10".to_vec()
        )))
    );
}

/// Count indirect objects in `doc` that resolve to a dictionary with `/Type /Page`.
fn count_page_objects(doc: &PdfDocument) -> usize {
    doc.file()
        .all_object_ids()
        .into_iter()
        .filter(|&id| {
            doc.file()
                .resolve(id)
                .ok()
                .and_then(|obj| {
                    obj.as_dict()
                        .ok()
                        .and_then(|d| d.get_name("Type").ok())
                        .map(str::to_owned)
                })
                .as_deref()
                == Some("Page")
        })
        .count()
}

fn stream_object(body: &str) -> String {
    format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len())
}

#[test]
fn indirect_next_array_removes_its_back_edge_in_full_and_selective_copies() {
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [5 0 R 6 0 R] >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".into(),
        ),
        (
            5,
            "<< /Subtype /Link /A << /S /Named /N /FirstPage /Next 7 0 R >> >>".into(),
        ),
        (
            6,
            "<< /Subtype /Link /A << /S /Named /N /LastPage /Next 7 0 R >> >>".into(),
        ),
        (
            7,
            "[<< /S /URI /URI (https://example.com/) /Next 7 0 R >> \
              << /S /GoTo /D [4 0 R /Fit] >>]"
                .into(),
        ),
    ]);
    let src = PdfFile::parse(source.clone()).unwrap();
    let full = merge(pdf_with_pages(1, 600), &[source]);
    let selected = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    for (pdf, page_index, action_count) in [(full, 1, 2), (selected, 0, 1)] {
        let doc = PdfDocument::open(pdf).unwrap();
        let page = doc.page(page_index).unwrap();
        let next = |i: usize| {
            let link = doc.file().resolve(page.annots[i]).unwrap();
            link.as_dict()
                .unwrap()
                .get_dict("A")
                .unwrap()
                .get_ref("Next")
                .unwrap()
        };
        assert_eq!(next(0), next(1));
        let array = doc.file().resolve(next(0)).unwrap();
        let actions = array.as_array().unwrap();
        assert_eq!(actions.len(), action_count);
        let uri = actions[0].as_dict().unwrap();
        assert_eq!(uri.get_name("S").unwrap(), "URI");
        assert!(uri.get("Next").is_none());
    }
}

fn aliased_link_source(kid: u32, dest: u32, page_type: &str) -> PdfFile {
    PdfFile::parse(pdf_from_objects(&[
        (
            1,
            format!("<< /Type /Catalog /Pages 2 0 R /Dests << /chapter [{dest} 0 R /Fit] >> >>"),
        ),
        (
            2,
            format!("<< /Type /Pages /Kids [3 0 R {kid} 0 R] /Count 2 >>"),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [5 0 R] >>".into(),
        ),
        (
            4,
            format!("<< {page_type} /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 6 0 R >>"),
        ),
        (
            5,
            "<< /Subtype /Link /Rect [0 0 20 20] /Dest 7 0 R >>".into(),
        ),
        (6, stream_object("% SECOND_PAGE_CONTENT")),
        (7, "/chapter".into()),
        (8, "4 0 R".into()),
    ]))
    .unwrap()
}

#[test]
fn extract_pages_checks_aliases_on_both_sides_of_named_destinations() {
    // Either the page-tree kid or the named destination can be the alias.
    for (kid, dest, ty) in [(4, 8, "/Type null"), (8, 4, ""), (8, 4, "/Type /Other")] {
        let src = aliased_link_source(kid, dest, ty);
        let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("SECOND_PAGE_CONTENT"),
            "{kid} {ty}"
        );
        let doc = PdfDocument::open(bytes).unwrap();
        assert!(doc.page(0).unwrap().annots.is_empty());
    }
}

#[test]
fn extract_pages_maps_resolved_kid_to_reserved_selected_page() {
    for (kid, dest, ty) in [(8, 4, ""), (4, 8, "/Type null"), (8, 4, "/Type /Page")] {
        let src = aliased_link_source(kid, dest, ty);
        let bytes = zpdf_writer::extract_pages(&src, &[1, 0]).unwrap();
        let doc = PdfDocument::open(bytes).unwrap();
        let page = doc.page(1).unwrap();
        let annot = doc.file().resolve(page.annots[0]).unwrap();
        let target = &annot.as_dict().unwrap().get_array("Dest").unwrap()[0];
        assert_eq!(target, &zpdf_core::PdfObject::Ref(doc.page(0).unwrap().id));
    }
}

#[test]
fn extract_pages_preserves_dest_as_a_color_space_resource_name() {
    let src = PdfFile::parse(pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
              /Resources << /ColorSpace << /Dest 5 0 R /Title 5 0 R /Parent 5 0 R >> >> >>"
                .into(),
        ),
        (4, stream_object("/Dest cs 1 0 0 sc 0 0 20 20 re f")),
        (5, "/DeviceRGB".into()),
    ]))
    .unwrap();
    let doc = PdfDocument::open(zpdf_writer::extract_pages(&src, &[0]).unwrap()).unwrap();
    let page = doc.file().resolve(doc.page(0).unwrap().id).unwrap();
    let resources = page.as_dict().unwrap().get_dict("Resources").unwrap();
    let id = resources
        .get_dict("ColorSpace")
        .unwrap()
        .get_ref("Dest")
        .unwrap();
    assert_eq!(
        doc.file().resolve(id).unwrap().as_name().unwrap(),
        "DeviceRGB"
    );
}

#[test]
fn append_pages_discards_every_reservation_after_a_pruning_error() {
    // A wide list trips the promotion budget without requiring deep nesting.
    let next = "9 0 R ".repeat(257);
    let src = PdfFile::parse(pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 6 0 R >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [7 0 R] >>".into(),
        ),
        (
            5,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 8 0 R >>".into(),
        ),
        (6, stream_object("% FAILED_APPEND_CONTENT")),
        (
            7,
            format!("<< /Subtype /Link /A << /S /GoTo /D [5 0 R /Fit] /Next [{next}] >> >>"),
        ),
        (8, stream_object("% RETRIED_PAGE")),
        (
            9,
            "<< /S /GoTo /D [5 0 R /Fit] /Next << /S /Named /N /NextPage >> >>".into(),
        ),
    ]))
    .unwrap();
    let build = |fail_first| {
        let mut writer = IncrementalWriter::new(pdf_with_pages(1, 600)).unwrap();
        writer.append_pages(&src, &[2]).unwrap();
        if fail_first {
            let err = writer.append_pages(&src, &[0, 1]).unwrap_err();
            assert!(err.to_string().contains("expansion limit"));
            assert_eq!(writer.page_count(), 2);
        }
        writer.append_pages(&src, &[2]).unwrap();
        let mut out = Cursor::new(Vec::new());
        writer.write(&mut out).unwrap();
        out.into_inner()
    };
    let bytes = build(true);
    assert!(!String::from_utf8_lossy(&bytes).contains("FAILED_APPEND_CONTENT"));
    assert_eq!(bytes, build(false));
}

#[test]
fn promoted_action_keeps_repeated_sibling_invocations() {
    let src = PdfFile::parse(pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [5 0 R] >>".into()),
        (4, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".into()),
        (5, "<< /Subtype /Link /Rect [0 0 10 10] /A << /S /GoTo /D [4 0 R /Fit] /Next [6 0 R 6 0 R] >> >>".into()),
        (6, "<< /S /Named /N /NextPage >>".into()),
    ])).unwrap();
    let doc = PdfDocument::open(zpdf_writer::extract_pages(&src, &[0]).unwrap()).unwrap();
    let annot = doc.file().resolve(doc.page(0).unwrap().annots[0]).unwrap();
    let head = annot.as_dict().unwrap().get_dict("A").unwrap();
    assert_eq!(head.get_name("N").unwrap(), "NextPage");
    let tail = doc.file().resolve(head.get_ref("Next").unwrap()).unwrap();
    assert_eq!(tail.as_dict().unwrap().get_name("N").unwrap(), "NextPage");
}

#[test]
fn extract_pages_preserves_sharing_of_indirect_next_arrays() {
    let src = PdfFile::parse(pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R 5 0 R] >>".into()),
        (4, "<< /Subtype /Link /A << /S /Named /N /FirstPage /Next 6 0 R >> >>".into()),
        (5, "<< /Subtype /Link /A << /S /Named /N /LastPage /Next 6 0 R >> >>".into()),
        (6, "[<< /S /URI /URI (https://example.com/a) >> << /S /URI /URI (https://example.com/b) >>]".into()),
    ])).unwrap();
    let doc = PdfDocument::open(zpdf_writer::extract_pages(&src, &[0]).unwrap()).unwrap();
    let page = doc.page(0).unwrap();
    let next = |i: usize| {
        let link = doc.file().resolve(page.annots[i]).unwrap();
        link.as_dict()
            .unwrap()
            .get_dict("A")
            .unwrap()
            .get_ref("Next")
            .unwrap()
    };
    assert_eq!(next(0), next(1));
    assert_eq!(
        doc.file()
            .resolve(next(0))
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn extract_pages_does_not_copy_unselected_pages_or_content_via_links() {
    use zpdf_core::PdfObject;

    // 4-page source: page 0 links to excluded page 1 in five different ways
    // (explicit /Dest, indirect /Dest, named /Dest, /GoTo explicit, /GoTo named),
    // to page 3 in three ways, plus external /URI and /GoToR links.
    // Excluded page 1 also links to excluded page 2 to verify transitive
    // propagation is completely blocked.
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Names << /Dests 20 0 R >> >>".into(),
        ),
        (
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R] /Count 4 >>".into(),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 7 0 R \
               /Annots [11 0 R 12 0 R 13 0 R 14 0 R 15 0 R 16 0 R 17 0 R 18 0 R 19 0 R 21 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 8 0 R \
               /Annots [22 0 R] >>"
                .into(),
        ),
        (
            5,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 602 792] /Contents 9 0 R >>".into(),
        ),
        (
            6,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 603 792] /Contents 10 0 R >>".into(),
        ),
        (7, stream_object("% PAGE_0_MARKER")),
        (8, stream_object("% SECRET_PAGE_1_MARKER")),
        (9, stream_object("% SECRET_PAGE_2_MARKER")),
        (10, stream_object("% PAGE_3_MARKER")),
        // Links to excluded page 1 (obj 4):
        (
            11,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest [4 0 R /Fit] >>".into(),
        ),
        (
            12,
            "<< /Type /Annot /Subtype /Link /Rect [0 10 10 20] /Dest 23 0 R >>".into(),
        ),
        (
            13,
            "<< /Type /Annot /Subtype /Link /Rect [0 20 10 30] /Dest (secret_chap) >>".into(),
        ),
        (
            14,
            "<< /Type /Annot /Subtype /Link /Rect [0 30 10 40] /A << /S /GoTo /D [4 0 R /Fit] >> >>"
                .into(),
        ),
        (
            15,
            "<< /Type /Annot /Subtype /Link /Rect [0 40 10 50] /A 24 0 R >>".into(),
        ),
        // Links to page 3 (obj 6):
        (
            16,
            "<< /Type /Annot /Subtype /Link /Rect [0 50 10 60] /Dest [6 0 R /Fit] >>".into(),
        ),
        (
            17,
            "<< /Type /Annot /Subtype /Link /Rect [0 60 10 70] /Dest (selected_chap) >>".into(),
        ),
        (
            18,
            "<< /Type /Annot /Subtype /Link /Rect [0 70 10 80] /A << /S /GoTo /D [6 0 R /Fit] >> >>"
                .into(),
        ),
        // External links:
        (
            19,
            "<< /Type /Annot /Subtype /Link /Rect [0 80 10 90] /A << /S /URI /URI (https://example.com) >> >>"
                .into(),
        ),
        (
            20,
            "<< /Names [(secret_chap) << /D [4 0 R /Fit] >> (selected_chap) [6 0 R /Fit]] >>"
                .into(),
        ),
        (
            21,
            "<< /Type /Annot /Subtype /Link /Rect [0 90 10 100] /A << /S /GoToR /F (other.pdf) /D (secret_chap) >> >>"
                .into(),
        ),
        // Transitive link on excluded page 1 -> excluded page 2:
        (
            22,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest [5 0 R /Fit] >>".into(),
        ),
        (23, "[4 0 R /XYZ 0 700 0]".into()),
        (24, "<< /S /GoTo /D (secret_chap) >>".into()),
    ]);
    let source = PdfFile::parse(source).unwrap();

    // 1. Single-page extraction: only page 0 selected.
    let single_bytes = zpdf_writer::extract_pages(&source, &[0]).unwrap();
    let single_text = String::from_utf8_lossy(&single_bytes);
    assert!(single_text.contains("PAGE_0_MARKER"));
    assert!(!single_text.contains("SECRET_PAGE_1_MARKER"));
    assert!(!single_text.contains("SECRET_PAGE_2_MARKER"));
    assert!(!single_text.contains("PAGE_3_MARKER"));

    let single_doc = PdfDocument::open(single_bytes).unwrap();
    assert_eq!(single_doc.page_count(), 1);
    assert_eq!(count_page_objects(&single_doc), 1);
    let annots = single_doc.page_annotations(&single_doc.page(0).unwrap());
    assert_eq!(
        annots.len(),
        2,
        "only /URI and /GoToR links survive when all internal targets are excluded"
    );
    assert_eq!(annots[0].uri.as_deref(), Some("https://example.com"));
    assert_eq!(annots[1].uri.as_deref(), Some("other.pdf"));
    let remote = single_doc
        .file()
        .resolve(single_doc.page(0).unwrap().annots[1])
        .unwrap();
    let remote_action = remote
        .as_dict()
        .unwrap()
        .get("A")
        .unwrap()
        .as_dict()
        .unwrap();
    assert!(
        matches!(remote_action.get("D"), Some(PdfObject::String(s)) if s.as_bytes() == b"secret_chap")
    );

    // 2. Multi-page extraction in reversed order &[3, 0]: page 3 is output 0,
    //    page 0 is output 1; links to page 3 must resolve to output page 0.
    let multi_bytes = zpdf_writer::extract_pages(&source, &[3, 0]).unwrap();
    let multi_text = String::from_utf8_lossy(&multi_bytes);
    assert!(multi_text.contains("PAGE_0_MARKER"));
    assert!(multi_text.contains("PAGE_3_MARKER"));
    assert!(!multi_text.contains("SECRET_PAGE_1_MARKER"));
    assert!(!multi_text.contains("SECRET_PAGE_2_MARKER"));

    let multi_doc = PdfDocument::open(multi_bytes).unwrap();
    assert_eq!(multi_doc.page_count(), 2);
    assert_eq!(count_page_objects(&multi_doc), 2);
    let p1_annots = multi_doc.page_annotations(&multi_doc.page(1).unwrap());
    assert_eq!(
        p1_annots.len(),
        5,
        "3 links to selected page 3 + 2 external links survive"
    );
    for link in &p1_annots[0..3] {
        assert_eq!(
            link.dest.as_ref().and_then(|d| d.page),
            Some(0),
            "internal link to selected page must resolve to its new page index"
        );
    }
    assert_eq!(p1_annots[3].uri.as_deref(), Some("https://example.com"));
    assert_eq!(p1_annots[4].uri.as_deref(), Some("other.pdf"));
}

#[test]
fn append_pages_prunes_unselected_page_links_and_actions() {
    let base = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 500 792] /Contents 4 0 R >>".into(),
        ),
        (4, stream_object("% BASE_PAGE_MARKER")),
    ]);
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Dests << /excl [4 0 R /Fit] /kept [5 0 R /Fit] >> >>"
                .into(),
        ),
        (
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 6 0 R \
               /Annots [9 0 R 10 0 R 11 0 R 12 0 R 13 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 7 0 R >>".into(),
        ),
        (
            5,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 602 792] /Contents 8 0 R >>".into(),
        ),
        (6, stream_object("% SRC_PAGE_0")),
        (7, stream_object("% SRC_EXCLUDED_PAGE_1")),
        (8, stream_object("% SRC_PAGE_2")),
        (
            9,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest [4 0 R /Fit] >>".into(),
        ),
        (
            10,
            "<< /Type /Annot /Subtype /Link /Rect [0 10 10 20] /A << /S /GoTo /D /excl >> >>"
                .into(),
        ),
        (
            11,
            "<< /Type /Annot /Subtype /Link /Rect [0 20 10 30] /Dest /kept >>".into(),
        ),
        (
            12,
            "<< /Type /Annot /Subtype /Link /Rect [0 30 10 40] /A << /S /GoTo /D [5 0 R /Fit] >> >>"
                .into(),
        ),
        (
            13,
            "<< /Type /Annot /Subtype /Link /Rect [0 40 10 50] /A << /S /URI /URI (https://keep.example) >> >>"
                .into(),
        ),
    ]);

    let mut writer = IncrementalWriter::new(base).unwrap();
    let src = PdfFile::parse(source).unwrap();
    writer.append_pages(&src, &[0, 2]).unwrap();
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).unwrap();
    let bytes = out.into_inner();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("BASE_PAGE_MARKER"));
    assert!(text.contains("SRC_PAGE_0"));
    assert!(text.contains("SRC_PAGE_2"));
    assert!(!text.contains("SRC_EXCLUDED_PAGE_1"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 3);
    assert_eq!(count_page_objects(&doc), 3);

    let annots = doc.page_annotations(&doc.page(1).unwrap());
    assert_eq!(annots.len(), 3);
    assert_eq!(annots[0].dest.as_ref().and_then(|d| d.page), Some(2));
    assert_eq!(annots[1].dest.as_ref().and_then(|d| d.page), Some(2));
    assert_eq!(annots[2].uri.as_deref(), Some("https://keep.example"));
}

#[test]
fn extract_pages_cleans_action_chains_aa_widgets_and_direct_page_refs() {
    use zpdf_core::PdfObject;

    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [18 0 R] >> >>".into(),
        ),
        (
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 5 0 R \
               /AA 19 0 R /CustomPageRef 4 0 R /CustomRefs [4 0 R 42] \
               /Annots [10 0 R 11 0 R 12 0 R 13 0 R 16 0 R 18 0 R 25 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 6 0 R >>".into(),
        ),
        (5, stream_object("% KEPT_PAGE_CONTENT")),
        (6, stream_object("% EXCLUDED_PAGE_CONTENT")),
        // Orphaned /Type /Page not in /Pages /Kids, with its own content stream:
        (
            7,
            "<< /Type /Page /MediaBox [0 0 602 792] /Contents 8 0 R >>".into(),
        ),
        (8, stream_object("% ORPHAN_PAGE_CONTENT")),
        // 10: /GoTo excluded with /Next URI -> promote URI to /A.
        (
            10,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] \
               /A << /S /GoTo /D [4 0 R /Fit] /Next << /S /URI /URI (https://promoted.example) >> >> >>"
                .into(),
        ),
        // 11: /URI with /Next /GoTo excluded -> keep URI, drop /Next.
        (
            11,
            "<< /Type /Annot /Subtype /Link /Rect [0 10 10 20] \
               /A << /S /URI /URI (https://head.example) /Next << /S /GoTo /D [4 0 R /Fit] >> >> >>"
                .into(),
        ),
        // 12: /GoTo excluded with /Next array of two surviving URIs -> promote first, keep second in /Next.
        (
            12,
            "<< /Type /Annot /Subtype /Link /Rect [0 20 10 30] \
               /A << /S /GoTo /D [4 0 R /Fit] /Next [20 0 R 21 0 R] >> >>"
                .into(),
        ),
        // 13: Cyclic /Next chain of excluded /GoTo actions (14 <-> 15) -> link dropped cleanly.
        (
            13,
            "<< /Type /Annot /Subtype /Link /Rect [0 30 10 40] /A 14 0 R >>".into(),
        ),
        (14, "<< /S /GoTo /D [4 0 R /Fit] /Next 15 0 R >>".into()),
        (15, "<< /S /GoTo /D [4 0 R /Fit] /Next 14 0 R >>".into()),
        // 16: Cyclic /Next through surviving URI (17 -> 22 -> 17) -> promote 22, strip 22's /Next.
        (
            16,
            "<< /Type /Annot /Subtype /Link /Rect [0 40 10 50] /A 17 0 R >>".into(),
        ),
        (17, "<< /S /GoTo /D [4 0 R /Fit] /Next 22 0 R >>".into()),
        // 18: Widget button with excluded /A and mixed /AA -> keep widget, drop /A & /AA /D, keep /AA /U.
        (
            18,
            "<< /Type /Annot /Subtype /Widget /FT /Btn /T (go_btn) /Rect [0 50 40 70] /P 3 0 R \
               /A << /S /GoTo /D [4 0 R /Fit] >> \
               /AA << /D << /S /GoTo /D [4 0 R /Fit] >> /U << /S /JavaScript /JS (ok()) >> >> >>"
                .into(),
        ),
        // 19: Indirect page /AA with excluded /O and surviving /C.
        (
            19,
            "<< /O << /S /GoTo /D [4 0 R /Fit] >> /C << /S /JavaScript /JS (close()) >> >>".into(),
        ),
        (20, "<< /S /URI /URI (https://first.example) >>".into()),
        (21, "<< /S /URI /URI (https://second.example) >>".into()),
        (
            22,
            "<< /S /URI /URI (https://cycle-break.example) /Next 17 0 R >>".into(),
        ),
        // 25: Link pointing to orphaned /Type /Page 7 0 R -> dropped cleanly.
        (
            25,
            "<< /Type /Annot /Subtype /Link /Rect [0 60 10 70] /Dest [7 0 R /Fit] >>".into(),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("KEPT_PAGE_CONTENT"));
    assert!(!text.contains("EXCLUDED_PAGE_CONTENT"));
    assert!(!text.contains("ORPHAN_PAGE_CONTENT"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert_eq!(count_page_objects(&doc), 1);

    // Page-level checks: /CustomPageRef omitted, /CustomRefs[0] null, /AA keeps only /C.
    let page = doc.page(0).unwrap();
    let page_dict = doc.file().resolve(page.id).unwrap();
    let page_dict = page_dict.as_dict().unwrap();
    assert!(page_dict.get("CustomPageRef").is_none());
    let custom_refs = page_dict.get("CustomRefs").unwrap().as_array().unwrap();
    assert!(matches!(custom_refs[0], PdfObject::Null));
    assert!(matches!(custom_refs[1], PdfObject::Integer(42)));
    let page_aa = match page_dict.get("AA").unwrap() {
        PdfObject::Ref(r) => doc.file().resolve(*r).unwrap().as_dict().unwrap().clone(),
        PdfObject::Dict(d) => d.clone(),
        other => panic!("unexpected /AA: {other:?}"),
    };
    assert!(page_aa.get("O").is_none());
    assert!(page_aa.get("C").is_some());

    // Surviving annotations: links 10, 11, 12, 16 + widget 18 (links 13 and 25 dropped).
    assert_eq!(page.annots.len(), 5);
    let parsed_annots = doc.page_annotations(&page);
    assert_eq!(
        parsed_annots[0].uri.as_deref(),
        Some("https://promoted.example")
    );
    assert_eq!(
        parsed_annots[1].uri.as_deref(),
        Some("https://head.example")
    );
    assert_eq!(
        parsed_annots[2].uri.as_deref(),
        Some("https://first.example")
    );
    assert_eq!(
        parsed_annots[3].uri.as_deref(),
        Some("https://cycle-break.example")
    );

    // Link 11's /Next was stripped.
    let link11 = doc.file().resolve(page.annots[1]).unwrap();
    assert!(link11
        .as_dict()
        .unwrap()
        .get("A")
        .unwrap()
        .as_dict()
        .unwrap()
        .get("Next")
        .is_none());

    // Link 12 promoted first.example and kept second.example as its /Next.
    let link12 = doc.file().resolve(page.annots[2]).unwrap();
    let link12_next = match link12
        .as_dict()
        .unwrap()
        .get("A")
        .unwrap()
        .as_dict()
        .unwrap()
        .get("Next")
        .unwrap()
    {
        PdfObject::Ref(r) => doc.file().resolve(*r).unwrap().as_dict().unwrap().clone(),
        PdfObject::Dict(d) => d.clone(),
        other => panic!("unexpected /Next: {other:?}"),
    };
    assert!(
        matches!(link12_next.get("URI"), Some(PdfObject::String(s)) if s.as_bytes() == b"https://second.example")
    );

    // Link 16 promoted cycle-break.example and broke the cyclic /Next.
    let link16 = doc.file().resolve(page.annots[3]).unwrap();
    let link16_a = match link16.as_dict().unwrap().get("A").unwrap() {
        PdfObject::Ref(r) => doc.file().resolve(*r).unwrap().as_dict().unwrap().clone(),
        PdfObject::Dict(d) => d.clone(),
        other => panic!("unexpected /A: {other:?}"),
    };
    assert!(link16_a.get("Next").is_none());

    // Widget 18 survived in both /Annots and /AcroForm, with /A removed and /AA keeping only /U.
    let widget = doc.file().resolve(page.annots[4]).unwrap();
    let widget = widget.as_dict().unwrap();
    assert_eq!(widget.get_name("Subtype").unwrap(), "Widget");
    assert!(widget.get("A").is_none());
    let widget_aa = match widget.get("AA").unwrap() {
        PdfObject::Ref(r) => doc.file().resolve(*r).unwrap().as_dict().unwrap().clone(),
        PdfObject::Dict(d) => d.clone(),
        other => panic!("unexpected widget /AA: {other:?}"),
    };
    assert!(widget_aa.get("D").is_none());
    assert!(widget_aa.get("U").is_some());
    let form = doc.acro_form().unwrap();
    assert_eq!(form.fields.len(), 1);
    assert_eq!(form.fields[0].name, "go_btn");
}

#[test]
fn extract_pages_removes_empty_annots_and_aa_and_blocks_page_aliases() {
    // Page 0 has only links to excluded page 1 (one via indirect alias 8 -> 4,
    // one via /AA only) and an indirect /AA that only runs an excluded /GoTo.
    // All of them must be pruned, leaving no /Annots or /AA and no copied
    // content from page 1.
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 5 0 R \
               /Annots 7 0 R /AA 11 0 R >>"
                .into(),
        ),
        (
            4,
            "<< /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 6 0 R >>".into(),
        ),
        (5, stream_object("% ONLY_SELECTED")),
        (6, stream_object("% TYPELESS_EXCLUDED_SECRET")),
        (7, "[9 0 R 10 0 R]".into()),
        // Indirect alias to typeless excluded page 4:
        (8, "4 0 R".into()),
        (
            9,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest [8 0 R /Fit] >>".into(),
        ),
        (
            10,
            "<< /Type /Annot /Subtype /Link /Rect [0 10 10 20] \
               /AA << /U << /S /GoTo /D [4 0 R /Fit] >> >> >>"
                .into(),
        ),
        (11, "<< /O << /S /GoTo /D [8 0 R /Fit] >> >>".into()),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("ONLY_SELECTED"));
    assert!(!text.contains("TYPELESS_EXCLUDED_SECRET"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert_eq!(count_page_objects(&doc), 1);
    let page = doc.page(0).unwrap();
    assert!(page.annots.is_empty());
    let page_dict = doc.file().resolve(page.id).unwrap();
    let page_dict = page_dict.as_dict().unwrap();
    assert!(page_dict.get("Annots").is_none());
    assert!(page_dict.get("AA").is_none());
}

#[test]
fn extract_pages_maps_selected_page_aliases_without_duplicating_page_objects() {
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 5 0 R \
               /Annots [8 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 6 0 R >>".into(),
        ),
        (5, stream_object("% SELECTED_PAGE")),
        (6, stream_object("% EXCLUDED_PAGE")),
        // Indirect alias pointing to selected page 3 0 R:
        (7, "3 0 R".into()),
        (
            8,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest [7 0 R /Fit] >>".into(),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert_eq!(
        count_page_objects(&doc),
        1,
        "selected-page alias must reuse the selected page's output ID instead of duplicating /Type /Page"
    );
    let annots = doc.page_annotations(&doc.page(0).unwrap());
    assert_eq!(annots.len(), 1);
    assert_eq!(annots[0].dest.as_ref().and_then(|d| d.page), Some(0));
}

#[test]
fn extract_pages_prunes_deeply_wrapped_excluded_destinations_and_keeps_selected() {
    let mut objects = vec![
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 5 0 R \
               /Annots [7 0 R 8 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 6 0 R >>".into(),
        ),
        (5, stream_object("% SELECTED_DEEP")),
        (6, stream_object("% EXCLUDED_DEEP")),
        (
            7,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest 10 0 R >>".into(),
        ),
        (
            8,
            "<< /Type /Annot /Subtype /Link /Rect [0 10 10 20] /Dest 60 0 R >>".into(),
        ),
    ];
    // 40-deep indirect /D wrapper chain pointing to excluded page 4 0 R (10..=50):
    for n in 10..50u32 {
        objects.push((n, format!("<< /D {} 0 R >>", n + 1)));
    }
    objects.push((50, "[4 0 R /Fit]".into()));
    // 40-deep indirect /D wrapper chain pointing to selected page 3 0 R (60..=100):
    for n in 60..100u32 {
        objects.push((n, format!("<< /D {} 0 R >>", n + 1)));
    }
    objects.push((100, "[3 0 R /Fit]".into()));

    let src = PdfFile::parse(pdf_from_objects(&objects)).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("SELECTED_DEEP"));
    assert!(!text.contains("EXCLUDED_DEEP"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert_eq!(count_page_objects(&doc), 1);
    let page = doc.page(0).unwrap();
    assert_eq!(
        page.annots.len(),
        1,
        "40-deep excluded link is dropped while 40-deep selected link survives"
    );
}

#[test]
fn extract_pages_preserves_large_flat_surviving_next_action_arrays() {
    let count = 300usize;
    let next_entries: String = (0..count)
        .map(|i| format!("<< /S /URI /URI (https://example.com/{i}) >>"))
        .collect::<Vec<_>>()
        .join(" ");
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Annots [5 0 R] >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] >>".into(),
        ),
        (
            5,
            format!(
                "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] \
                 /A << /S /URI /URI (https://head.example) /Next [{next_entries}] >> >>"
            ),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let link = doc.file().resolve(doc.page(0).unwrap().annots[0]).unwrap();
    let next = link
        .as_dict()
        .unwrap()
        .get("A")
        .unwrap()
        .as_dict()
        .unwrap()
        .get("Next")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        next.len(),
        count,
        "flat /Next array of surviving /URI actions must not be truncated"
    );
}

#[test]
fn extract_pages_terminates_on_cyclic_promoted_action_and_aa_replacements() {
    use zpdf_core::PdfObject;

    // Excluded /GoTo E (obj 11) has /Next [H (12), T (13)].
    // H is a surviving /URI action with cyclic /A 11 0 R and /AA 14 0 R (whose /O is 11 0 R).
    // Promoting H inline must keep E, H, and AA guarded so remapping terminates cleanly.
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 5 0 R \
               /Annots [10 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 6 0 R >>".into(),
        ),
        (5, stream_object("% CYCLIC_PROMOTE_KEPT")),
        (6, stream_object("% CYCLIC_PROMOTE_EXCLUDED")),
        (
            10,
            "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /A 11 0 R >>".into(),
        ),
        (
            11,
            "<< /S /GoTo /D [4 0 R /Fit] /Next [12 0 R 13 0 R] >>".into(),
        ),
        (
            12,
            "<< /S /URI /URI (https://promoted-head.example) /A 11 0 R /AA 14 0 R >>".into(),
        ),
        (
            13,
            "<< /S /URI /URI (https://promoted-tail.example) >>".into(),
        ),
        (14, "<< /O 11 0 R >>".into()),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("CYCLIC_PROMOTE_KEPT"));
    assert!(!text.contains("CYCLIC_PROMOTE_EXCLUDED"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 1);
    assert_eq!(count_page_objects(&doc), 1);
    let page = doc.page(0).unwrap();
    let parsed = doc.page_annotations(&page);
    assert_eq!(parsed.len(), 1);
    assert_eq!(
        parsed[0].uri.as_deref(),
        Some("https://promoted-head.example")
    );
    let link = doc.file().resolve(page.annots[0]).unwrap();
    let action = link.as_dict().unwrap().get("A").unwrap().as_dict().unwrap();
    assert!(action.get("A").is_none());
    assert!(action.get("AA").is_none());
    let tail = match action.get("Next").unwrap() {
        PdfObject::Ref(r) => doc.file().resolve(*r).unwrap().as_dict().unwrap().clone(),
        PdfObject::Dict(d) => d.clone(),
        other => panic!("unexpected /Next: {other:?}"),
    };
    assert!(
        matches!(tail.get("URI"), Some(PdfObject::String(s)) if s.as_bytes() == b"https://promoted-tail.example")
    );
}

#[test]
fn extract_pages_preserves_selected_outlines_and_prunes_excluded() {
    use zpdf_core::PdfObject;

    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R /Outlines 20 0 R >>".into()),
        (
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R] /Count 4 >>".into(),
        ),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 10 0 R >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 11 0 R >>".into(),
        ),
        (
            5,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 602 792] /Contents 12 0 R >>".into(),
        ),
        (
            6,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 603 792] /Contents 13 0 R >>".into(),
        ),
        (10, stream_object("% OUTLINE_PAGE_0")),
        (11, stream_object("% OUTLINE_PAGE_1_EXCLUDED")),
        (12, stream_object("% OUTLINE_PAGE_2")),
        (13, stream_object("% OUTLINE_PAGE_3_EXCLUDED")),
        // Outlines root
        (
            20,
            "<< /Type /Outlines /First 21 0 R /Last 27 0 R /Count 7 >>".into(),
        ),
        // Top 1: targets page 0 (selected), styled with /C and /F
        (
            21,
            "<< /Title (Title) /Parent 20 0 R /Next 22 0 R /Dest [3 0 R /Fit] /C [1 0 0] /F 2 >>"
                .into(),
        ),
        // Top 2: targets page 1 (excluded), but child 24 targets page 2 (selected)
        (
            22,
            "<< /Title (Part I) /Parent 20 0 R /Prev 21 0 R /Next 25 0 R \
               /First 23 0 R /Last 24 0 R /Count 2 /Dest [4 0 R /Fit] >>"
                .into(),
        ),
        // Child 2.1: targets page 1 (excluded -> pruned)
        (
            23,
            "<< /Title (Section 1.1) /Parent 22 0 R /Next 24 0 R /Dest [4 0 R /Fit] >>".into(),
        ),
        // Child 2.2: targets page 2 (selected -> kept)
        (
            24,
            "<< /Title (Section 1.2) /Parent 22 0 R /Prev 23 0 R /Dest [5 0 R /XYZ 0 700 null] >>"
                .into(),
        ),
        // Top 3: targets page 3 (excluded), child also targets page 3 -> whole subtree pruned
        (
            25,
            "<< /Title (Part II) /Parent 20 0 R /Prev 22 0 R /Next 27 0 R \
               /First 26 0 R /Last 26 0 R /Count 1 /Dest [6 0 R /Fit] >>"
                .into(),
        ),
        (
            26,
            "<< /Title (Section 2.1) /Parent 25 0 R /Dest [6 0 R /Fit] >>".into(),
        ),
        // Top 4: targetless heading whose only child targets page 3 -> pruned
        (
            27,
            "<< /Title (Appendix) /Parent 20 0 R /Prev 25 0 R /First 28 0 R /Last 28 0 R /Count 1 >>"
                .into(),
        ),
        (
            28,
            "<< /Title (Appendix A) /Parent 27 0 R /Dest [6 0 R /Fit] >>".into(),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    // Extract page 2 then page 0 (reordered & non-contiguous).
    let bytes = zpdf_writer::extract_pages(&src, &[2, 0]).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("OUTLINE_PAGE_0"));
    assert!(text.contains("OUTLINE_PAGE_2"));
    assert!(!text.contains("OUTLINE_PAGE_1_EXCLUDED"));
    assert!(!text.contains("OUTLINE_PAGE_3_EXCLUDED"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 2);
    assert_eq!(count_page_objects(&doc), 2);

    let outline = doc.outline();
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].title, "Title");
    assert_eq!(outline[0].dest.as_ref().unwrap().page, Some(1));
    assert!(outline[0].children.is_empty());

    assert_eq!(outline[1].title, "Part I");
    assert!(
        outline[1].dest.is_none(),
        "ancestor's excluded /Dest must be stripped"
    );
    assert!(outline[1].open);
    assert_eq!(outline[1].children.len(), 1);
    assert_eq!(outline[1].children[0].title, "Section 1.2");
    assert_eq!(outline[1].children[0].dest.as_ref().unwrap().page, Some(0));

    // Verify raw /Outlines structure, /Count, and /C & /F preservation.
    let root_id = doc.file().trailer.get_ref("Root").unwrap();
    let catalog = doc.file().resolve(root_id).unwrap();
    let outlines_id = catalog.as_dict().unwrap().get_ref("Outlines").unwrap();
    let outlines_obj = doc.file().resolve(outlines_id).unwrap();
    let outlines_dict = outlines_obj.as_dict().unwrap();
    assert_eq!(outlines_dict.get_i64("Count").unwrap(), 3);

    let first_id = outlines_dict.get_ref("First").unwrap();
    let first_obj = doc.file().resolve(first_id).unwrap();
    let first_dict = first_obj.as_dict().unwrap();
    assert_eq!(first_dict.get_i64("F").unwrap(), 2);
    assert!(matches!(first_dict.get("C"), Some(PdfObject::Array(a)) if a.len() == 3));
    assert!(first_dict.get("Prev").is_none());
    let second_id = first_dict.get_ref("Next").unwrap();
    assert_eq!(outlines_dict.get_ref("Last").unwrap(), second_id);

    let second_obj = doc.file().resolve(second_id).unwrap();
    let second_dict = second_obj.as_dict().unwrap();
    assert_eq!(second_dict.get_ref("Prev").unwrap(), first_id);
    assert!(second_dict.get("Next").is_none());
    assert!(second_dict.get("Dest").is_none());
    assert_eq!(second_dict.get_i64("Count").unwrap(), 1);
}

#[test]
fn extract_pages_outlines_preserve_closed_and_nested_counts() {
    // Verify ISO 32000-1 §12.3.3 /Count signs and totals across nested open/closed items.
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Outlines 20 0 R >>".into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] >>".into(),
        ),
        (
            20,
            "<< /Type /Outlines /First 21 0 R /Last 25 0 R /Count 5 >>".into(),
        ),
        // Open A: 2 kept children (22, 23) + 1 pruned child (24) -> /Count 2
        (
            21,
            "<< /Title (A) /Parent 20 0 R /Next 25 0 R /First 22 0 R /Last 24 0 R /Count 3 >>"
                .into(),
        ),
        (
            22,
            "<< /Title (A1) /Parent 21 0 R /Next 23 0 R /Dest [3 0 R /Fit] >>".into(),
        ),
        (
            23,
            "<< /Title (A2) /Parent 21 0 R /Prev 22 0 R /Next 24 0 R /Dest [3 0 R /Fit] >>".into(),
        ),
        (
            24,
            "<< /Title (A3) /Parent 21 0 R /Prev 23 0 R /Dest [4 0 R /Fit] >>".into(),
        ),
        // Closed B: open child B1 (26, has 1 kept + 1 pruned) + closed child B2 (29, has 1 kept)
        // If B is opened, visible items are B1, B1a, B2 -> /Count -3.
        (
            25,
            "<< /Title (B) /Parent 20 0 R /Prev 21 0 R /First 26 0 R /Last 29 0 R /Count -4 >>"
                .into(),
        ),
        (
            26,
            "<< /Title (B1) /Parent 25 0 R /Next 29 0 R /First 27 0 R /Last 28 0 R /Count 2 >>"
                .into(),
        ),
        (
            27,
            "<< /Title (B1a) /Parent 26 0 R /Next 28 0 R /Dest [3 0 R /Fit] >>".into(),
        ),
        (
            28,
            "<< /Title (B1b) /Parent 26 0 R /Prev 27 0 R /Dest [4 0 R /Fit] >>".into(),
        ),
        (
            29,
            "<< /Title (B2) /Parent 25 0 R /Prev 26 0 R /First 30 0 R /Last 30 0 R /Count -1 >>"
                .into(),
        ),
        (
            30,
            "<< /Title (B2a) /Parent 29 0 R /Dest [3 0 R /Fit] >>".into(),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(count_page_objects(&doc), 1);

    let root_id = doc.file().trailer.get_ref("Root").unwrap();
    let catalog = doc.file().resolve(root_id).unwrap();
    let outlines_id = catalog.as_dict().unwrap().get_ref("Outlines").unwrap();
    let outlines = doc.file().resolve(outlines_id).unwrap();
    let outlines_dict = outlines.as_dict().unwrap();
    // Visible at root: A, A1, A2, B = 4 (B is closed)
    assert_eq!(outlines_dict.get_i64("Count").unwrap(), 4);

    let a_id = outlines_dict.get_ref("First").unwrap();
    let a = doc.file().resolve(a_id).unwrap();
    assert_eq!(a.as_dict().unwrap().get_i64("Count").unwrap(), 2);

    let b_id = outlines_dict.get_ref("Last").unwrap();
    let b = doc.file().resolve(b_id).unwrap();
    let b_dict = b.as_dict().unwrap();
    assert_eq!(b_dict.get_i64("Count").unwrap(), -3);

    let b1_id = b_dict.get_ref("First").unwrap();
    let b1 = doc.file().resolve(b1_id).unwrap();
    assert_eq!(b1.as_dict().unwrap().get_i64("Count").unwrap(), 1);

    let b2_id = b_dict.get_ref("Last").unwrap();
    let b2 = doc.file().resolve(b2_id).unwrap();
    assert_eq!(b2.as_dict().unwrap().get_i64("Count").unwrap(), -1);
}

#[test]
fn extract_pages_outlines_named_dests_actions_se_and_empty_omission() {
    let source = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Outlines 20 0 R /Names << /Dests 15 0 R >> \
               /Dests << /legacy_sec [3 0 R /Fit] >> >>"
                .into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] /Contents 10 0 R >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] /Contents 11 0 R >>".into(),
        ),
        (10, stream_object("% NAMED_OUTLINE_KEPT")),
        (11, stream_object("% NAMED_OUTLINE_EXCLUDED")),
        (15, "<< /Names [(sec1) [3 0 R /Fit] (sec_excl) [4 0 R /Fit]] >>".into()),
        (
            20,
            "<< /Type /Outlines /First 21 0 R /Last 26 0 R /Count 6 >>".into(),
        ),
        // Named /Dest targeting selected page
        (
            21,
            "<< /Title (Named Dest) /Parent 20 0 R /Next 22 0 R /Dest (sec1) >>".into(),
        ),
        // /A /GoTo with legacy /Dests name targeting selected page
        (
            22,
            "<< /Title (GoTo Legacy) /Parent 20 0 R /Prev 21 0 R /Next 23 0 R \
               /A << /S /GoTo /D /legacy_sec >> >>"
                .into(),
        ),
        // /A /GoTo targeting excluded page, with surviving /Next /URI promoted
        (
            23,
            "<< /Title (Promoted URI) /Parent 20 0 R /Prev 22 0 R /Next 24 0 R \
               /A << /S /GoTo /D (sec_excl) /Next << /S /URI /URI (https://fallback.example) >> >> >>"
                .into(),
        ),
        // /SE referencing structure element pointing at excluded page 4 -> /SE must be stripped
        (
            24,
            "<< /Title (With SE) /Parent 20 0 R /Prev 23 0 R /Next 25 0 R \
               /Dest [3 0 R /Fit] /SE 30 0 R >>"
                .into(),
        ),
        // Missing named destination -> pruned
        (
            25,
            "<< /Title (Broken Named) /Parent 20 0 R /Prev 24 0 R /Next 26 0 R /Dest (missing) >>"
                .into(),
        ),
        // Named /Dest targeting excluded page -> pruned
        (
            26,
            "<< /Title (Excluded Named) /Parent 20 0 R /Prev 25 0 R /Dest (sec_excl) >>".into(),
        ),
        // Structure element pointing to excluded page 4
        (
            30,
            "<< /Type /StructElem /S /H1 /Pg 4 0 R /K 0 >>".into(),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("NAMED_OUTLINE_KEPT"));
    assert!(!text.contains("NAMED_OUTLINE_EXCLUDED"));
    assert!(!text.contains("/StructElem"));

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(count_page_objects(&doc), 1);
    let outline = doc.outline();
    let titles: Vec<&str> = outline.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(
        titles,
        vec!["Named Dest", "GoTo Legacy", "Promoted URI", "With SE"]
    );
    assert_eq!(outline[0].dest.as_ref().unwrap().page, Some(0));
    assert_eq!(outline[1].dest.as_ref().unwrap().page, Some(0));
    assert_eq!(outline[2].uri.as_deref(), Some("https://fallback.example"));
    assert_eq!(outline[3].dest.as_ref().unwrap().page, Some(0));

    // When extracting page 1 from a PDF whose only bookmark points to page 0,
    // no /Outlines entry should be created in the catalog.
    let only_p0 = pdf_from_objects(&[
        (
            1,
            "<< /Type /Catalog /Pages 2 0 R /Outlines 20 0 R >>".into(),
        ),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] >>".into(),
        ),
        (
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] >>".into(),
        ),
        (
            20,
            "<< /Type /Outlines /First 21 0 R /Last 21 0 R /Count 1 >>".into(),
        ),
        (
            21,
            "<< /Title (Page 0 Only) /Parent 20 0 R /Dest [3 0 R /Fit] >>".into(),
        ),
    ]);
    let src2 = PdfFile::parse(only_p0).unwrap();
    let bytes2 = zpdf_writer::extract_pages(&src2, &[1]).unwrap();
    let doc2 = PdfDocument::open(bytes2).unwrap();
    let root2 = doc2.file().trailer.get_ref("Root").unwrap();
    let cat2 = doc2.file().resolve(root2).unwrap();
    assert!(cat2.as_dict().unwrap().get("Outlines").is_none());
    assert!(doc2.outline().is_empty());
}

#[test]
fn extract_pages_outlines_terminates_on_cyclic_and_parentless_items() {
    // 21 has no /Parent (malformed) and /Next -> 22; 22 cycles /Next -> 21 and /First -> 20 (root).
    let source = pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R /Outlines 20 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 792] >>".into()),
        (4, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 601 792] >>".into()),
        (20, "<< /Type /Outlines /First 21 0 R /Last 22 0 R /Count 2 >>".into()),
        (
            21,
            "<< /Title (Parentless Valid) /Next 22 0 R /Dest [3 0 R /Fit] >>".into(),
        ),
        (
            22,
            "<< /Title (Cyclic Excluded) /Parent 20 0 R /Next 21 0 R /First 20 0 R /Dest [4 0 R /Fit] >>"
                .into(),
        ),
    ]);

    let src = PdfFile::parse(source).unwrap();
    let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(count_page_objects(&doc), 1);
    let outline = doc.outline();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].title, "Parentless Valid");
    assert_eq!(outline[0].dest.as_ref().unwrap().page, Some(0));
}

#[test]
fn extract_pages_promotes_children_of_unreadable_outline_titles() {
    let src = PdfFile::parse(pdf_from_objects(&[
        (1, "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 20 30] >>".into()),
        (4, "<< /Type /Outlines /First 5 0 R /Last 7 0 R /Count 3 >>".into()),
        (5, "<< /Title 8 0 R /Parent 4 0 R /First 6 0 R /Last 6 0 R /Count 1 /Dest [3 0 R /Fit] /Next 7 0 R >>".into()),
        (6, "<< /Title 9 0 R /Parent 5 0 R /Dest [3 0 R /Fit] >>".into()),
        (7, "<< /Title (Sibling) /Parent 4 0 R /Prev 5 0 R /Dest [3 0 R /Fit] >>".into()),
        (8, "@".into()), (9, "(Child)".into()),
    ])).unwrap();
    let doc = PdfDocument::open(zpdf_writer::extract_pages(&src, &[0]).unwrap()).unwrap();
    assert_eq!(doc.page_count(), 1);
    let outline = doc.outline();
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].title, "Child");
    assert_eq!(outline[1].title, "Sibling");
    let f = doc.file();
    let catalog = f.resolve(f.trailer.get_ref("Root").unwrap()).unwrap();
    let root = f
        .resolve(catalog.as_dict().unwrap().get_ref("Outlines").unwrap())
        .unwrap();
    assert_eq!(root.as_dict().unwrap().get_i64("Count").unwrap(), 2);
}

#[test]
fn extract_pages_filters_invalid_gotos_at_every_action_position() {
    for (base, uri) in [
        ("<< /Base (https://example.com/manual/) >>", "null"),
        ("9 0 R", "<< /Base 10 0 R /Other 11 0 R >>"),
    ] {
        let src=PdfFile::parse(pdf_from_objects(&[
            (1, format!("<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /URI {base} >>")),
            (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
            (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 20 30] >>".into()),
            (4, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 30] >>".into()),
            (5, "<< /Type /Outlines /First 6 0 R /Last 7 0 R /Count 2 >>".into()),
            (6, "<< /Title (Kept) /Parent 5 0 R /Next 7 0 R /A << /S /GoTo /D (missing) /Next [8 0 R << /S /URI /URI (guide.html) >>] >> >>".into()),
            (7, "<< /Title (Pruned) /Parent 5 0 R /Prev 6 0 R /A << /S /GoTo /D [4 0 R /Fit] /Next 8 0 R >> >>".into()),
            (8, "<< /S /GoTo /D (missing) >>".into()),
            (9, uri.into()),(10, "(https://example.com/manual/)".into()),(11,"@".into()),
        ])).unwrap();
        let bytes = zpdf_writer::extract_pages(&src, &[0]).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("/D null"));
        let doc = PdfDocument::open(bytes).unwrap();
        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Kept");
        assert_eq!(outline[0].uri.as_deref(), Some("guide.html"));
        let f = doc.file();
        let catalog = f.resolve(f.trailer.get_ref("Root").unwrap()).unwrap();
        let uri = catalog.as_dict().unwrap().get_dict("URI").unwrap();
        assert!(
            matches!(uri.get("Base"),Some(zpdf_core::PdfObject::String(s)) if s.as_bytes()==b"https://example.com/manual/")
        );
        assert!(uri.get("Other").is_none());
    }
}
