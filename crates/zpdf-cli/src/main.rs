use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;

#[macro_use]
mod output;
mod convert;

use output::StdoutWriter;

fn main() {
    // RUST_LOG-controlled diagnostics (e.g. RUST_LOG=zpdf_font=warn). Defaults to
    // silent so normal CLI output stays clean.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = env::args().collect();

    if args.len() < 2 {
        statusln!("Usage: zpdf <command> [args...]");
        statusln!(
            "Commands: info, dump, render, text, search, convert, tables, forms, outline, links, struct, signatures, attachments, compare, debug-stream, fill, merge, split, optimize, annotate, sign, pages, set-meta, stamp, tag, export-pptx, export-svg"
        );
        process::exit(1);
    }

    let mut out = StdoutWriter::new();
    let result = match args[1].as_str() {
        "info" => cmd_info(&args[2..], &mut out),
        "dump" => cmd_dump(&args[2..], &mut out),
        "render" => cmd_render(&args[2..]),
        "text" => cmd_text(&args[2..], &mut out),
        "search" => cmd_search(&args[2..], &mut out),
        "convert" => convert::run(&args[2..]),
        "tables" => cmd_tables(&args[2..], &mut out),
        "forms" => cmd_forms(&args[2..], &mut out),
        "outline" => cmd_outline(&args[2..], &mut out),
        "links" => cmd_links(&args[2..], &mut out),
        "struct" => cmd_struct(&args[2..], &mut out),
        "signatures" => cmd_signatures(&args[2..], &mut out),
        "attachments" => cmd_attachments(&args[2..], &mut out),
        "compare" => cmd_compare(&args[2..], &mut out),
        "debug-stream" => cmd_debug_stream(&args[2..], &mut out),
        "fill" => cmd_fill(&args[2..], &mut out),
        "merge" => cmd_merge(&args[2..]),
        "split" => cmd_split(&args[2..]),
        "optimize" => cmd_optimize(&args[2..]),
        "annotate" => cmd_annotate(&args[2..]),
        "redact" => cmd_redact(&args[2..]),
        "validate" => cmd_validate(&args[2..], &mut out),
        "sign" => cmd_sign(&args[2..]),
        "pages" => cmd_pages(&args[2..]),
        "set-meta" => cmd_set_meta(&args[2..]),
        "stamp" => cmd_stamp(&args[2..]),
        "tag" => cmd_tag(&args[2..]),
        "export-pptx" => cmd_export_pptx(&args[2..], &mut out),
        "export-svg" => cmd_export_svg(&args[2..]),
        other => {
            statusln!("Unknown command: {other}");
            process::exit(1);
        }
    };

    let result = result.and_then(|()| out.flush().map_err(zpdf::Error::Io));

    match result {
        Ok(()) => {}
        Err(zpdf::Error::Io(ref e)) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            // Downstream closed stdout (e.g. `zpdf ... | head`); stop quietly.
        }
        Err(e) => {
            statusln!("Error: {e}");
            process::exit(1);
        }
    }
}

/// Pull an optional `--password <pw>` out of an argument list, returning the
/// remaining args and the password. Lets every document command accept it
/// uniformly without each flag loop having to know about it.
pub(crate) fn extract_password(args: &[String]) -> (Vec<String>, Option<String>) {
    let mut rest = Vec::new();
    let mut password = None;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = args[i].strip_prefix("--password=") {
            // The `=` form is unambiguous, so any value — including one that
            // starts with '-' — is taken verbatim.
            password = Some(v.to_string());
            i += 1;
        } else if args[i] == "--password" {
            // Require a value that is not itself a flag, so a forgotten value
            // (`--password -o out.png`) does not silently swallow the next flag.
            match args.get(i + 1) {
                Some(v) if !v.starts_with('-') => {
                    password = Some(v.clone());
                    i += 2;
                }
                _ => {
                    statusln!(
                        "--password requires a value; use --password=<pw> for a \
                         password starting with '-'"
                    );
                    process::exit(2);
                }
            }
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    (rest, password)
}

/// Read and open a PDF, optionally with a decryption password.
pub(crate) fn open_document(path: &str, password: Option<&str>) -> zpdf::Result<zpdf::PdfDocument> {
    let data = fs::read(path).map_err(zpdf::Error::Io)?;
    match password {
        Some(pw) => zpdf::PdfDocument::open_with_password(data, pw.as_bytes()),
        None => zpdf::PdfDocument::open(data),
    }
}

fn cmd_info(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf info <file.pdf> [--password <pw>]");
        process::exit(1);
    }

    let doc = open_document(&args[0], password.as_deref())?;
    let (major, minor) = doc.version();

    outln!(out, "File: {}", args[0])?;
    outln!(out, "Version: PDF-{major}.{minor}")?;
    outln!(out, "Pages: {}", doc.page_count())?;

    // Cap the per-page listing: a fuzzed/huge document can carry hundreds of
    // thousands of pages, and resolving + printing each (a fresh inheritance
    // walk per page) would make `info` appear to hang. The first N is enough to
    // characterize the file.
    const MAX_LISTED_PAGES: usize = 1000;
    let listed = doc.page_count().min(MAX_LISTED_PAGES);
    // Parse the page-label number tree once, then annotate each listed page with
    // its printed label (e.g. "iv", "A-2") when the document defines labels.
    let page_labels = doc.page_labels();
    for i in 0..listed {
        if let Ok(page) = doc.page(i) {
            let label = page_labels
                .as_ref()
                .and_then(|pl| pl.label(i))
                .filter(|l| !l.is_empty());
            let label_suffix = match label {
                Some(l) => format!(", label: {l}"),
                None => String::new(),
            };
            outln!(
                out,
                "  Page {}: {:.0} x {:.0} pt (rotate: {}{})",
                i + 1,
                page.width(),
                page.height(),
                page.rotate,
                label_suffix,
            )?;
        }
    }
    if doc.page_count() > listed {
        outln!(out, "  ... and {} more pages", doc.page_count() - listed)?;
    }

    if let Some(meta) = doc.info() {
        outln!(out, "Metadata:")?;
        for (label, value) in [
            ("Title", &meta.title),
            ("Author", &meta.author),
            ("Subject", &meta.subject),
            ("Keywords", &meta.keywords),
            ("Creator", &meta.creator),
            ("Producer", &meta.producer),
            ("Created", &meta.creation_date),
            ("Modified", &meta.mod_date),
            ("Trapped", &meta.trapped),
        ] {
            if let Some(v) = value {
                outln!(out, "  {label}: {v}")?;
            }
        }
    }

    if let Some(xmp) = doc.xmp_metadata() {
        outln!(out, "XMP Metadata:")?;
        if let Some(v) = &xmp.title {
            outln!(out, "  Title: {v}")?;
        }
        if !xmp.creators.is_empty() {
            outln!(out, "  Creators: {}", xmp.creators.join(", "))?;
        }
        if let Some(v) = &xmp.description {
            outln!(out, "  Description: {v}")?;
        }
        if !xmp.subjects.is_empty() {
            outln!(out, "  Subjects: {}", xmp.subjects.join(", "))?;
        }
        for (label, value) in [
            ("Keywords", &xmp.keywords),
            ("Creator Tool", &xmp.creator_tool),
            ("Producer", &xmp.producer),
            ("Created", &xmp.create_date),
            ("Modified", &xmp.modify_date),
        ] {
            if let Some(v) = value {
                outln!(out, "  {label}: {v}")?;
            }
        }
    }

    let outline = doc.outline();
    if !outline.is_empty() {
        let total = count_outline(&outline);
        outln!(
            out,
            "Outline: {} top-level bookmark(s), {total} total",
            outline.len()
        )?;
    }

    // Logical structure / Tagged PDF. Report tagged-ness, and the structure tree
    // summary when present (use `zpdf struct` for the full tree).
    if doc.is_tagged() {
        outln!(out, "Tagged PDF: yes (/MarkInfo /Marked)")?;
    }
    if let Some(tree) = doc.struct_tree() {
        outln!(
            out,
            "Structure tree: {} element(s), {} top-level",
            tree.element_count(),
            tree.children.len()
        )?;
    }

    let intents = doc.output_intents();
    if !intents.is_empty() {
        outln!(out, "Output Intents: {}", intents.len())?;
        for (i, oi) in intents.iter().enumerate() {
            let subtype = if oi.subtype.is_empty() {
                "(none)"
            } else {
                &oi.subtype
            };
            let condition = oi
                .output_condition_identifier
                .as_deref()
                .unwrap_or("(none)");
            let profile = match oi.dest_output_profile {
                Some(id) => {
                    let n = oi
                        .dest_profile_components
                        .map_or_else(|| "?".to_string(), |n| n.to_string());
                    // `has_cmyk_profile` mirrors the render-time gate: an /N-absent
                    // embedded profile may still resolve to CMYK and be managed.
                    let managed = if oi.has_cmyk_profile() {
                        " (DeviceCMYK colour-managed)"
                    } else {
                        ""
                    };
                    format!("DestOutputProfile {id} N={n}{managed}")
                }
                None => "external profile".to_string(),
            };
            outln!(
                out,
                "  [{}] /S {subtype} | OutputConditionIdentifier: {condition} | {profile}",
                i + 1
            )?;
        }
    }

    let embedded = doc.embedded_files();
    let embedded_streams: HashSet<zpdf::ObjectId> =
        embedded.iter().filter_map(|e| e.stream).collect();
    if !embedded.is_empty() {
        outln!(out, "Embedded files: {}", embedded.len())?;
        for ef in &embedded {
            outln!(out, "  {}", describe_embedded_file(ef))?;
        }
    }
    let associated = doc.associated_files();
    if !associated.is_empty() {
        outln!(out, "Associated files (PDF 2.0): {}", associated.len())?;
        for af in &associated {
            // A PDF 2.0 associated file is normally also in the name tree above;
            // flag the overlap so the two counts are not misread as distinct files.
            let also = match af.stream {
                Some(id) if embedded_streams.contains(&id) => "  (also listed above)",
                _ => "",
            };
            outln!(out, "  {}{also}", describe_embedded_file(af))?;
        }
    }

    Ok(())
}

/// One-line description of an embedded/associated file for listings: name, then
/// the metadata that is actually present (relationship, MIME subtype, size).
fn describe_embedded_file(ef: &zpdf::EmbeddedFile) -> String {
    let name = if ef.name.is_empty() {
        "(unnamed)"
    } else {
        &ef.name
    };
    let mut parts = Vec::new();
    if let Some(rel) = &ef.relationship {
        parts.push(format!("rel={rel}"));
    }
    if let Some(st) = &ef.subtype {
        parts.push(st.clone());
    }
    if let Some(sz) = ef.size {
        parts.push(format!("{sz} bytes"));
    }
    if !ef.is_embedded() {
        parts.push("external (no /EF)".to_string());
    }
    if parts.is_empty() {
        name.to_string()
    } else {
        format!("{name}  [{}]", parts.join(", "))
    }
}

/// List the document's interactive-form (AcroForm) fields, types, and values.
fn cmd_forms(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf forms <file.pdf> [--password <pw>]");
        process::exit(1);
    }

    let doc = open_document(&args[0], password.as_deref())?;

    let Some(form) = doc.acro_form() else {
        outln!(out, "No AcroForm (no interactive form fields).")?;
        return Ok(());
    };

    outln!(
        out,
        "AcroForm: {} field(s), NeedAppearances: {}",
        form.fields.len(),
        form.need_appearances
    )?;
    for f in &form.fields {
        let value = match &f.value {
            Some(zpdf::FieldValue::Text(s)) => format!(" = {s:?}"),
            Some(zpdf::FieldValue::Name(n)) => format!(" = /{n}"),
            Some(zpdf::FieldValue::List(v)) => format!(" = {v:?}"),
            None => String::new(),
        };
        let flags = if f.flags != 0 {
            format!(" (Ff {:#x})", f.flags)
        } else {
            String::new()
        };
        outln!(out, "  [{}] {}{}{}", f.kind.as_str(), f.name, value, flags)?;
    }

    Ok(())
}

/// Print the document outline (bookmarks) as an indented tree, each line ending
/// in its resolved target (`p.<N>` for an in-document page, `uri:<…>` for a
/// link). Bookmarks with no resolvable target print just their title.
fn cmd_outline(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf outline <file.pdf> [--password <pw>]");
        process::exit(1);
    }

    let doc = open_document(&args[0], password.as_deref())?;
    let outline = doc.outline();
    if outline.is_empty() {
        outln!(out, "No document outline (bookmarks).")?;
        return Ok(());
    }
    print_outline(out, &outline, 0)?;
    Ok(())
}

/// Recursively print outline items with two-space indentation per level.
fn print_outline(
    out: &mut StdoutWriter,
    items: &[zpdf::OutlineItem],
    depth: usize,
) -> zpdf::Result<()> {
    for item in items {
        let indent = "  ".repeat(depth);
        let title = if item.title.is_empty() {
            "(untitled)"
        } else {
            &item.title
        };
        let target = match (&item.dest, &item.uri) {
            (Some(d), _) => match d.page {
                Some(p) => format!("  -> p.{}", p + 1),
                None => "  -> (external page)".to_string(),
            },
            (None, Some(uri)) => format!("  -> uri:{uri}"),
            (None, None) => String::new(),
        };
        outln!(out, "{indent}{title}{target}")?;
        print_outline(out, &item.children, depth + 1)?;
    }
    Ok(())
}

/// Total number of bookmarks in an outline tree (for the `info` summary).
fn count_outline(items: &[zpdf::OutlineItem]) -> usize {
    items.iter().map(|i| 1 + count_outline(&i.children)).sum()
}

/// List link annotations and their resolved targets, page by page. Each line
/// gives the link rectangle and where it points — an in-document page
/// (`-> p.<N>`), an external page reference (`-> (external page)`), or an
/// external URI / remote file (`-> uri:<…>`).
fn cmd_links(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf links <file.pdf> [--password <pw>]");
        process::exit(1);
    }

    let doc = open_document(&args[0], password.as_deref())?;

    // Cap the page scan so a fuzzed/huge document can't make `links` hang
    // (each page re-parses its annotations); the first N characterizes the file.
    const MAX_SCANNED_PAGES: usize = 5000;
    let scanned = doc.page_count().min(MAX_SCANNED_PAGES);
    let mut found = 0usize;
    for i in 0..scanned {
        let Ok(page) = doc.page(i) else { continue };
        for a in doc.page_annotations(&page) {
            let target = match (&a.dest, &a.uri) {
                (Some(d), _) => match d.page {
                    Some(p) => format!("-> p.{}", p + 1),
                    None => "-> (external page)".to_string(),
                },
                (None, Some(uri)) => format!("-> uri:{uri}"),
                (None, None) => {
                    // Not a link/navigational annotation - but if it has measure info, show it
                    if let Some(measure) = &a.measure {
                        let mut info = format!("[Measure: {}]", measure.subtype);
                        if let Some(epsg) = measure.gcs.as_ref().and_then(|g| g.epsg) {
                            info.push_str(&format!(" EPSG:{}", epsg));
                        }
                        found += 1;
                        outln!(
                            out,
                            "Page {}: [{:.0} {:.0} {:.0} {:.0}] {}",
                            i + 1,
                            a.rect.x0,
                            a.rect.y0,
                            a.rect.x1,
                            a.rect.y1,
                            info
                        )?;
                    }
                    continue;
                }
            };
            found += 1;
            outln!(
                out,
                "Page {}: [{:.0} {:.0} {:.0} {:.0}] {target}",
                i + 1,
                a.rect.x0,
                a.rect.y0,
                a.rect.x1,
                a.rect.y1,
            )?;
        }
    }
    if found == 0 {
        outln!(out, "No link annotations.")?;
    }
    if doc.page_count() > scanned {
        outln!(
            out,
            "(scanned the first {scanned} of {} pages)",
            doc.page_count()
        )?;
    }
    Ok(())
}

/// Print the document's logical structure tree (Tagged PDF, ISO 32000-1
/// §14.7–14.8): the nested structure elements with their roles, page
/// associations, titles, and accessibility text. Marked-content (`mcid`) and
/// object (`obj`) leaves are shown under their owning element.
fn cmd_struct(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf struct <file.pdf> [--password <pw>]");
        process::exit(1);
    }

    let doc = open_document(&args[0], password.as_deref())?;
    outln!(
        out,
        "Tagged (/MarkInfo /Marked): {}",
        if doc.is_tagged() { "yes" } else { "no" }
    )?;
    match doc.struct_tree() {
        None => outln!(out, "No logical structure tree (/StructTreeRoot).")?,
        Some(tree) => {
            outln!(
                out,
                "Structure tree: {} element(s), {} top-level",
                tree.element_count(),
                tree.children.len()
            )?;
            for elem in &tree.children {
                print_struct_elem(out, elem, 0)?;
            }
        }
    }
    Ok(())
}

/// Recursively print a structure element and its kids, two-space indented per
/// level. An element line shows its role, optional title / accessibility text,
/// and page; marked-content and object kids are shown as `·` leaves.
fn print_struct_elem(
    out: &mut StdoutWriter,
    elem: &zpdf::StructElem,
    depth: usize,
) -> zpdf::Result<()> {
    let indent = "  ".repeat(depth);
    let mut line = format!("{indent}{}", elem.role.as_str());
    if let Some(t) = &elem.title {
        line.push_str(&format!("  \"{}\"", truncate_display(t)));
    }
    if let Some(alt) = &elem.alt {
        line.push_str(&format!("  alt:\"{}\"", truncate_display(alt)));
    }
    if let Some(at) = &elem.actual_text {
        line.push_str(&format!("  text:\"{}\"", truncate_display(at)));
    }
    if let Some(p) = elem.page {
        line.push_str(&format!("  (p.{})", p + 1));
    }
    outln!(out, "{line}")?;

    let child_indent = "  ".repeat(depth + 1);
    for kid in &elem.kids {
        match kid {
            zpdf::StructKid::Element(e) => print_struct_elem(out, e, depth + 1)?,
            zpdf::StructKid::MarkedContent { page, mcid } => {
                let pg = page.map_or_else(String::new, |p| format!(" p.{}", p + 1));
                outln!(out, "{child_indent}· mcid {mcid}{pg}")?;
            }
            zpdf::StructKid::Object { page, obj } => {
                let pg = page.map_or_else(String::new, |p| format!(" p.{}", p + 1));
                outln!(out, "{child_indent}· obj {} {} R{pg}", obj.0, obj.1)?;
            }
        }
    }
    Ok(())
}

/// List the document's digital signatures, with each signature's declared
/// metadata, its `/ByteRange` coverage, and the byte-range integrity verdict.
///
/// The verdict reports whether the *signed bytes are intact* (their digest
/// matches the one embedded in the CMS blob); it does NOT verify the signer's
/// cryptographic signature or certificate trust. The output labels this
/// explicitly so it is never read as full validation.
fn cmd_signatures(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);

    // Optional --trust <roots.pem>: also verify each signature's certificate
    // chain against the provided anchors.
    let mut input: Option<&str> = None;
    let mut trust_path: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--trust" => {
                trust_path = args.get(i + 1).map(String::as_str);
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    let Some(input) = input else {
        statusln!("Usage: zpdf signatures <file.pdf> [--password <pw>] [--trust <roots.pem>]");
        process::exit(1);
    };
    let anchors = match trust_path {
        Some(path) => {
            let data = fs::read(path).map_err(zpdf::Error::Io)?;
            let anchors = zpdf::trust::parse_trust_anchors(&data);
            if anchors.is_empty() {
                statusln!("No certificates found in {path}");
                process::exit(1);
            }
            Some(anchors)
        }
        None => None,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .ok();

    let doc = open_document(input, password.as_deref())?;
    let sigs = doc.signatures();
    if sigs.is_empty() {
        outln!(out, "No digital signatures (/Sig fields).")?;
        return Ok(());
    }

    outln!(out, "Digital signatures: {}", sigs.len())?;
    outln!(
        out,
        "(integrity = signed bytes match the CMS digest; signature = signer's public-key \
         signature verifies; neither validates certificate trust or revocation)"
    )?;
    for (i, s) in sigs.iter().enumerate() {
        outln!(out, "\n[{}] field: {}", i + 1, s.field_name)?;
        for (label, value) in [
            ("Signer (/Name)", &s.name),
            ("Signer CN (cert)", &s.signer_common_name),
            ("Reason", &s.reason),
            ("Location", &s.location),
            ("Contact", &s.contact_info),
            ("Signing time", &s.signing_time),
            ("Filter", &s.filter),
            ("SubFilter", &s.sub_filter),
        ] {
            if let Some(v) = value {
                outln!(out, "    {label}: {}", truncate_display(v))?;
            }
        }
        if let Some(alg) = &s.digest_algorithm {
            outln!(out, "    Digest algorithm: {alg}")?;
        }
        if let Some(alg) = &s.signature_algorithm {
            outln!(out, "    Signature algorithm: {alg}")?;
        }

        let cov = &s.coverage;
        outln!(
            out,
            "    Coverage: {} span(s), whole document: {}{}",
            cov.ranges.len(),
            if cov.covers_whole_document {
                "yes"
            } else {
                "no"
            },
            if cov.bytes_after_signature > 0 {
                format!(
                    " ({} byte(s) added after signing — later incremental update)",
                    cov.bytes_after_signature
                )
            } else {
                String::new()
            }
        )?;

        let integrity = match s.digest {
            zpdf::DigestStatus::Verified => "VERIFIED — signed bytes are intact",
            zpdf::DigestStatus::Mismatch => "MISMATCH — signed bytes were altered",
            zpdf::DigestStatus::Unsupported => "unsupported — no comparable digest",
        };
        outln!(out, "    Integrity: {integrity}")?;

        let signature = match s.crypto {
            zpdf::CryptoStatus::Valid => {
                "VALID — signature verifies (certificate trust NOT checked)"
            }
            zpdf::CryptoStatus::Invalid => "INVALID — signature does not verify",
            zpdf::CryptoStatus::Unsupported => "unsupported — algorithm/key not verifiable",
        };
        outln!(out, "    Signature: {signature}")?;

        if s.is_cryptographically_valid() {
            outln!(out, "    => Cryptographically sound (bytes intact + signature valid); trust anchor NOT validated")?;
        }

        // Production-grade metadata: embedded timestamp, DSS, cert count, revocation.
        outln!(
            out,
            "    Timestamp: {}",
            if s.has_timestamp {
                "present (RFC 3161 unsignedAttr)"
            } else {
                "none"
            }
        )?;
        outln!(out, "    Embedded certs: {}", s.cert_count)?;
        outln!(
            out,
            "    /DSS (LTV): {}",
            if s.has_dss { "present" } else { "absent" }
        )?;
        outln!(
            out,
            "    Revocation: {}",
            match s.revocation {
                zpdf::RevocationStatus::Unknown => "unknown (no CRL embedded)",
                zpdf::RevocationStatus::NotRevoked => "not revoked (per embedded CRL)",
                zpdf::RevocationStatus::Revoked => "REVOKED (per embedded CRL)",
            }
        )?;

        // Certificate-chain verification against the provided anchors.
        if let Some(anchors) = &anchors {
            let verdict = match &s.cms_blob {
                Some(blob) => zpdf::trust::verify_certificate_chain(blob, anchors, now),
                None => zpdf::trust::ChainStatus::Unsupported("no CMS blob in signature".into()),
            };
            match verdict {
                zpdf::trust::ChainStatus::Trusted(names) => {
                    outln!(out, "    Trust chain: TRUSTED ({})", names.join(" → "))?;
                }
                zpdf::trust::ChainStatus::Untrusted(why) => {
                    outln!(out, "    Trust chain: UNTRUSTED — {why}")?;
                }
                zpdf::trust::ChainStatus::Unsupported(why) => {
                    outln!(out, "    Trust chain: unsupported — {why}")?;
                }
            }
        }
    }

    Ok(())
}

/// Truncate a string for single-line display, appending `…` when shortened.
fn truncate_display(s: &str) -> String {
    const MAX: usize = 60;
    if s.chars().count() > MAX {
        let mut out: String = s.chars().take(MAX).collect();
        out.push('…');
        out
    } else {
        s.to_string()
    }
}

/// List the document's embedded & associated files, and optionally extract them
/// to disk. Extraction sanitizes file names (a `/UF` like `../../etc/passwd` is
/// reduced to its basename) so a malicious attachment cannot escape `--out-dir`,
/// and never overwrites an existing file — a colliding name gets a ` (n)` suffix.
fn cmd_attachments(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!(
            "Usage: zpdf attachments <file.pdf> [--extract <index|name|all>] [--out-dir <dir>] [--password <pw>]"
        );
        process::exit(1);
    }

    let pdf_path = &args[0];
    let mut extract: Option<String> = None;
    let mut out_dir = String::from(".");

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--extract" => {
                i += 1;
                extract = Some(args.get(i).cloned().unwrap_or_else(|| {
                    statusln!("--extract requires a value (an index, a file name, or 'all')");
                    process::exit(2);
                }));
            }
            "--out-dir" => {
                i += 1;
                if let Some(s) = args.get(i) {
                    out_dir = s.clone();
                }
            }
            _ => {}
        }
        i += 1;
    }

    let doc = open_document(pdf_path, password.as_deref())?;
    let all = collect_attachments(&doc);

    if all.is_empty() {
        outln!(out, "No embedded or associated files.")?;
        return Ok(());
    }

    // When extracting, a closed stdout pipe must not prevent extraction.
    let mut emit_listing = |args: std::fmt::Arguments<'_>| -> zpdf::Result<()> {
        if extract.is_some() {
            out.write_line_ignore_broken_pipe(args)
                .map_err(zpdf::Error::Io)
        } else {
            out.write_fmt(args)
                .and_then(|()| out.write_all(b"\n"))
                .map_err(zpdf::Error::Io)
        }
    };

    emit_listing(format_args!("{} embedded/associated file(s):", all.len()))?;
    for (idx, ef) in all.iter().enumerate() {
        emit_listing(format_args!("  [{idx}] {}", describe_embedded_file(ef)))?;
        if let Some(d) = &ef.description {
            emit_listing(format_args!("        description: {d}"))?;
        }
        if let Some(c) = &ef.creation_date {
            emit_listing(format_args!("        created: {c}"))?;
        }
        if let Some(m) = &ef.mod_date {
            emit_listing(format_args!("        modified: {m}"))?;
        }
    }

    let Some(target) = extract else {
        return Ok(());
    };

    // Flush the buffered listing before extraction starts so `create_dir_all`
    // errors, stderr progress lines, or `process::exit(1)` on an unmatched
    // selector cannot drop or reorder ahead of stdout. Ignore `BrokenPipe` so
    // a closed stdout pipe never prevents extraction.
    out.flush_ignore_broken_pipe().map_err(zpdf::Error::Io)?;

    // `--extract` selects all files (`all`), one listing index, or every file
    // whose name matches exactly (so unnamed/duplicate files are reachable by
    // index, names by name).
    let by_index = target.parse::<usize>().ok().filter(|&n| n < all.len());

    fs::create_dir_all(&out_dir).map_err(zpdf::Error::Io)?;
    let mut extracted = 0usize;
    let mut matched = 0usize;
    for (idx, ef) in all.iter().enumerate() {
        let selected =
            target == "all" || by_index == Some(idx) || (by_index.is_none() && ef.name == target);
        if !selected {
            continue;
        }
        matched += 1;
        if !ef.is_embedded() {
            statusln!(
                "  skip {:?}: external reference, no embedded bytes",
                ef.name
            );
            continue;
        }
        let bytes = match doc.embedded_file_bytes(ef) {
            Ok(b) => b,
            Err(e) => {
                statusln!("  skip {:?}: {e}", ef.name);
                continue;
            }
        };
        let base = sanitize_filename(&ef.name).unwrap_or_else(|| format!("attachment_{extracted}"));
        // create_unique never clobbers an existing file (atomic create_new),
        // which also folds run-internal uniqueness into the on-disk check.
        let (path, mut file) = match create_unique(&out_dir, &base) {
            Ok(pair) => pair,
            Err(e) => {
                statusln!("  skip {:?}: {e}", ef.name);
                continue;
            }
        };
        if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            drop(file);
            if let Err(cleanup) = fs::remove_file(&path) {
                statusln!(
                    "  warning: could not remove partial extraction {}: {cleanup}",
                    path.display()
                );
            }
            statusln!("  skip {:?}: {e}", ef.name);
            continue;
        }
        statusln!(
            "  extracted {:?} -> {} ({} bytes)",
            ef.name,
            path.display(),
            bytes.len()
        );
        extracted += 1;
    }

    if matched == 0 && target != "all" {
        statusln!("No attachment matched {target:?}. Use --extract all to extract everything.");
        process::exit(1);
    }

    Ok(())
}

/// Pages scanned for page-level `/AF`, and the overall attachment cap — bound the
/// gather so an adversarial multi-page document cannot explode it.
const MAX_PAGES_SCANNED: usize = 1000;
const MAX_ATTACHMENTS: usize = 16_384;

/// Gather every embedded/associated file into one deduplicated list: name-tree
/// embedded files first, then catalog- and page-level associated files. Entries
/// are collapsed by embedded-stream object id (merging in the `/AF` relationship
/// and description from the associated-file copy), so a file present in both the
/// name tree and an `/AF` array — the PDF 2.0 norm — is reported once. A *named*
/// external (no-`/EF`) spec collapses with an identically-named one; unnamed
/// externals never merge. O(n) via hash indices and bounded against hostile input.
fn collect_attachments(doc: &zpdf::PdfDocument) -> Vec<zpdf::EmbeddedFile> {
    let mut all = doc.embedded_files();
    all.truncate(MAX_ATTACHMENTS);
    let mut stream_index: HashMap<(u32, u16), usize> = all
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.stream.map(|id| ((id.0, id.1), i)))
        .collect();
    let mut seen_named: HashSet<String> = all
        .iter()
        .filter(|e| e.stream.is_none() && !e.name.is_empty())
        .map(|e| e.name.clone())
        .collect();

    let mut associated = doc.associated_files();
    associated.truncate(MAX_ATTACHMENTS);
    let pages = doc.page_count().min(MAX_PAGES_SCANNED);
    for pi in 0..pages {
        if associated.len() >= MAX_ATTACHMENTS {
            break;
        }
        if let Ok(page) = doc.page(pi) {
            let remaining = MAX_ATTACHMENTS - associated.len();
            associated.extend(doc.page_associated_files(&page).into_iter().take(remaining));
        }
    }

    for af in associated {
        if all.len() >= MAX_ATTACHMENTS {
            break;
        }
        if let Some(id) = af.stream {
            let key = (id.0, id.1);
            if let Some(&idx) = stream_index.get(&key) {
                // Same embedded stream already listed: enrich missing metadata.
                let existing = &mut all[idx];
                if existing.relationship.is_none() {
                    existing.relationship = af.relationship.clone();
                }
                if existing.description.is_none() {
                    existing.description = af.description.clone();
                }
                continue;
            }
            stream_index.insert(key, all.len());
        } else if !af.name.is_empty() && !seen_named.insert(af.name.clone()) {
            continue;
        }
        all.push(af);
    }
    all
}

/// Reduce a PDF-declared file name to a safe, single-component output file name.
/// Strips directory components (defeating `../` traversal and absolute paths),
/// replaces path/Windows-reserved and control characters, strips trailing dots
/// and spaces (which Windows silently drops, otherwise re-enabling collisions),
/// and dodges Windows reserved device names. Returns `None` if nothing usable
/// remains.
fn sanitize_filename(name: &str) -> Option<String> {
    // Keep only the final path component — defeats `../` and absolute paths
    // regardless of which separator the producer used.
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .take(200)
        .collect();
    // Windows strips trailing dots/spaces at create time, so "x.txt" and "x.txt."
    // would collide on disk despite being distinct strings; normalize them away.
    let cleaned = cleaned.trim_end_matches([' ', '.']);
    // An emptied name, or one of only dots/spaces/underscores, is hidden or
    // trims to nothing on some platforms; treat it as unusable.
    if cleaned.is_empty() || cleaned.chars().all(|c| matches!(c, '.' | ' ' | '_')) {
        return None;
    }
    // Windows reserved device names (apply to the stem, any extension).
    let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    Some(if reserved {
        format!("_{cleaned}")
    } else {
        cleaned.to_string()
    })
}

/// Create a new file under `dir` named `base`, never overwriting an existing one:
/// on collision it tries `stem (1).ext`, `stem (2).ext`, … until an unused name
/// opens. `create_new` makes the existence check and creation one atomic step
/// (no TOCTOU; a pre-existing file in `dir` is preserved, and same-run name
/// collisions are disambiguated by the same mechanism).
fn create_unique(dir: &str, base: &str) -> std::io::Result<(std::path::PathBuf, fs::File)> {
    use std::io::ErrorKind;
    let (stem, ext) = match base.rfind('.') {
        Some(dot) if dot > 0 => (&base[..dot], &base[dot..]),
        _ => (base, ""),
    };
    for n in 0u64.. {
        let name = if n == 0 {
            base.to_string()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let path = Path::new(dir).join(&name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!("a u64 counter always finds a free name")
}

fn cmd_dump(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.len() < 3 {
        statusln!("Usage: zpdf dump <file.pdf> <obj_num> <gen_num> [--password <pw>]");
        process::exit(1);
    }

    let doc = open_document(&args[0], password.as_deref())?;

    let obj_num: u32 = args[1].parse().unwrap_or(0);
    let gen_num: u16 = args[2].parse().unwrap_or(0);
    let id = zpdf::ObjectId(obj_num, gen_num);

    let obj = doc.file().resolve(id)?;
    outln!(out, "{obj}")?;

    Ok(())
}

/// Pixel-compare two PNGs and report difference metrics. Serves as the
/// CPU↔reference (and, in Phase 3, GPU↔CPU) rendering comparison harness.
fn cmd_compare(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    if args.len() < 2 {
        statusln!("Usage: zpdf compare <a.png> <b.png> [--out <diff.png>] [--threshold <0-255>]");
        process::exit(1);
    }
    let a_path = &args[0];
    let b_path = &args[1];
    let mut out_path: Option<String> = None;
    let mut threshold: u8 = 16;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                out_path = args.get(i).cloned();
            }
            "--threshold" => {
                i += 1;
                threshold = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(16);
            }
            _ => {}
        }
        i += 1;
    }

    if let Some(op) = &out_path {
        let op_path = Path::new(op);
        if output::paths_refer_to_same_file(Path::new(a_path), op_path)
            || output::paths_refer_to_same_file(Path::new(b_path), op_path)
        {
            statusln!("Output path must differ from input");
            process::exit(1);
        }
    }

    let load = |p: &str| {
        image::open(p)
            .map(|img| img.to_rgba8())
            .map_err(|e| zpdf::Error::StreamDecode(format!("open {p}: {e}")))
    };
    let a = load(a_path)?;
    let b = load(b_path)?;

    if a.dimensions() != b.dimensions() {
        outln!(
            out,
            "DIMENSION MISMATCH: {:?} ({a_path}) vs {:?} ({b_path})",
            a.dimensions(),
            b.dimensions()
        )?;
        out.flush().map_err(zpdf::Error::Io)?;
        process::exit(2);
    }

    let (w, h) = a.dimensions();
    let total = w as u64 * h as u64;
    let mut diff_pixels: u64 = 0;
    let mut sum_abs: u64 = 0;
    let mut sum_sq: u64 = 0;
    let mut max_diff: u8 = 0;
    let mut heatmap = out_path.as_ref().map(|_| image::RgbaImage::new(w, h));

    for y in 0..h {
        for x in 0..w {
            let pa = a.get_pixel(x, y).0;
            let pb = b.get_pixel(x, y).0;
            let mut pix_max = 0u8;
            for c in 0..3 {
                let d = (pa[c] as i32 - pb[c] as i32).unsigned_abs() as u8;
                sum_abs += d as u64;
                sum_sq += d as u64 * d as u64;
                pix_max = pix_max.max(d);
            }
            max_diff = max_diff.max(pix_max);
            if pix_max > threshold {
                diff_pixels += 1;
            }
            if let Some(hm) = heatmap.as_mut() {
                // Dim grayscale of A, with differing pixels glowing red.
                let base = ((pa[0] as u16 + pa[1] as u16 + pa[2] as u16) / 3) as u8;
                let dim = base / 3 + 30;
                let r = (pix_max as u16 * 4).min(255) as u8;
                let other = if pix_max > threshold { dim / 2 } else { dim };
                hm.put_pixel(
                    x,
                    y,
                    image::Rgba([dim.saturating_add(r), other, other, 255]),
                );
            }
        }
    }

    if let (Some(hm), Some(op)) = (heatmap, out_path.as_deref()) {
        save_rgba(op, true, hm.width(), hm.height(), hm.as_raw())?;
    }

    let (mae, rmse, pct) = if total == 0 {
        (0.0, 0.0, 0.0)
    } else {
        let channels = total as f64 * 3.0;
        (
            sum_abs as f64 / channels,
            (sum_sq as f64 / channels).sqrt(),
            diff_pixels as f64 / total as f64 * 100.0,
        )
    };

    outln!(out, "Compare: {a_path}  vs  {b_path}")?;
    outln!(out, "  Size: {w}x{h} ({total} px)")?;
    outln!(
        out,
        "  Differing pixels (>{threshold}/channel): {diff_pixels} ({pct:.3}%)"
    )?;
    outln!(
        out,
        "  MAE: {mae:.3}/255    RMSE: {rmse:.3}/255    Max channel diff: {max_diff}/255"
    )?;
    if let Some(op) = out_path {
        outln!(out, "  Diff heatmap: {op}")?;
    }

    Ok(())
}

fn cmd_text(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf text <file.pdf> [-p <page>] [--all] [--struct] [--password <pw>]");
        process::exit(1);
    }

    let pdf_path = &args[0];
    let mut page_num: usize = 1;
    let mut all = false;
    // --struct: emit text in the Tagged-PDF structure tree's reading order
    // (with /ActualText / /Alt) instead of the geometric XY-cut.
    let mut use_struct = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                i += 1;
                page_num = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .filter(|&page| page > 0)
                    .unwrap_or_else(|| {
                        statusln!("-p requires a positive page number");
                        process::exit(2);
                    });
            }
            "--all" => all = true,
            "--struct" => use_struct = true,
            _ => {}
        }
        i += 1;
    }

    let doc = open_document(pdf_path, password.as_deref())?;

    // The structure tree (whole document) drives `--struct` ordering; each page's
    // marked content is selected by page index inside `struct_ordered_text`.
    let (struct_tree, struct_streams) = if use_struct {
        match doc.struct_tree_with_streams() {
            Some((tree, streams)) => (Some(tree), streams),
            None => (None, zpdf::StructTreeStreams::default()),
        }
    } else {
        (None, zpdf::StructTreeStreams::default())
    };
    if use_struct && struct_tree.is_none() {
        statusln!("(no structure tree; falling back to geometric reading order)");
    }

    let (first_page, end_page) = if all {
        (0, doc.page_count())
    } else {
        let page_index = page_num - 1;
        // Validate once before constructing the one-page range.
        let _ = doc.page(page_index)?;
        (page_index, page_index + 1)
    };

    // ICC transforms are per-document; share the cache across pages.
    let mut icc_cache = zpdf::IccCache::new();

    for pi in first_page..end_page {
        let page = doc.page(pi)?;
        let mut font_cache = doc.load_page_fonts(&page);
        let content_bytes = doc.page_content_bytes(&page)?;

        let mut spans: Vec<zpdf::TextSpan> = Vec::new();
        let mut span_streams: Vec<zpdf::SpanStreamBinding> = Vec::new();
        {
            let oc_config = doc.oc_config().unwrap_or_default();
            let mut interpreter = zpdf::ContentInterpreter::new(page.effective_box())
                .with_page_user_unit(page.user_unit)
                .with_fonts(&mut font_cache)
                .with_document(doc.file(), &page.resources)
                .with_shared_fonts(&doc)
                .with_colors(&mut icc_cache)
                .with_optional_content(&oc_config)
                .with_text_sink(&mut spans)
                .with_skip_images(true)
                .with_skip_type3_painting(true)
                .with_operand_stack_limit(doc.file().limits().max_operand_stack_depth as usize);
            if struct_tree.is_some() {
                interpreter = interpreter.with_span_streams(&mut span_streams);
            }
            if let Some(mcids) = struct_streams.actual_text_mcids.get(&pi) {
                interpreter = interpreter.with_struct_actual_text_mcids(mcids.clone());
            }
            let (_, mut stats) = interpreter.interpret_with_stats(&content_bytes);
            stats.diagnostics.set_page(pi);
            stats.diagnostics.ensure_text_complete()?;
        }

        if all {
            outln!(out, "===== Page {} =====", pi + 1)?;
        }
        let text = match &struct_tree {
            Some(tree) => zpdf::struct_ordered_text_with_streams(
                &spans,
                &span_streams,
                pi,
                tree,
                &struct_streams.kid_streams,
            ),
            None => zpdf::spans_to_text(spans, 2.0),
        };
        outln!(out, "{text}")?;
        out.flush().map_err(zpdf::Error::Io)?;
    }

    Ok(())
}

/// Search for a text string across pages, printing page number, match
/// rectangle (PDF user space, y-up) and the matched line as context.
fn cmd_search(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.len() < 2 {
        statusln!(
            "Usage: zpdf search <file.pdf> <query> [-p <page>] [--case-sensitive] [--password <pw>]"
        );
        process::exit(1);
    }

    let pdf_path = &args[0];
    let query = &args[1];
    let mut page_num: Option<usize> = None;
    let mut case_sensitive = false;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                i += 1;
                page_num = Some(
                    args.get(i)
                        .and_then(|s| s.parse().ok())
                        .filter(|&page: &usize| page > 0)
                        .unwrap_or_else(|| {
                            statusln!("-p requires a positive page number");
                            process::exit(2);
                        }),
                );
            }
            "--case-sensitive" => case_sensitive = true,
            _ => {}
        }
        i += 1;
    }

    let doc = open_document(pdf_path, password.as_deref())?;
    let (first_page, end_page) = match page_num {
        Some(p) => {
            let page_index = p - 1;
            let _ = doc.page(page_index)?;
            (page_index, page_index + 1)
        }
        None => (0, doc.page_count()),
    };

    // ICC transforms are per-document; share the cache across pages.
    let mut icc_cache = zpdf::IccCache::new();
    let mut total = 0usize;

    for pi in first_page..end_page {
        let page = doc.page(pi)?;
        let mut font_cache = doc.load_page_fonts(&page);
        let content_bytes = doc.page_content_bytes(&page)?;

        let mut spans: Vec<zpdf::TextSpan> = Vec::new();
        {
            let oc_config = doc.oc_config().unwrap_or_default();
            let interpreter = zpdf::ContentInterpreter::new(page.effective_box())
                .with_page_user_unit(page.user_unit)
                .with_fonts(&mut font_cache)
                .with_document(doc.file(), &page.resources)
                .with_shared_fonts(&doc)
                .with_colors(&mut icc_cache)
                .with_optional_content(&oc_config)
                .with_text_sink(&mut spans)
                .with_skip_images(true)
                .with_skip_type3_painting(true)
                // Hit rectangles follow the glyphs actually matched.
                .with_text_geometry(true)
                .with_operand_stack_limit(doc.file().limits().max_operand_stack_depth as usize);
            let (_, mut stats) = interpreter.interpret_with_stats(&content_bytes);
            stats.diagnostics.set_page(pi);
            stats.diagnostics.ensure_text_complete()?;
        }

        let mut page_hits = false;
        for hit in zpdf::search_spans(&spans, query, case_sensitive) {
            match hit.bounds() {
                Some(r) => outln!(
                    out,
                    "p.{} [{:.1},{:.1} {:.1},{:.1}]  {}",
                    pi + 1,
                    r.x0,
                    r.y0,
                    r.x1,
                    r.y1,
                    hit.line.trim()
                )?,
                None => outln!(out, "p.{}  {}", pi + 1, hit.line.trim())?,
            }
            total += 1;
            page_hits = true;
        }
        if page_hits {
            out.flush().map_err(zpdf::Error::Io)?;
        }
    }

    if total == 0 {
        statusln!("No matches for {query:?}.");
    } else {
        statusln!("{total} match(es).");
    }
    Ok(())
}

fn cmd_tables(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf tables <file.pdf> [-p <page>] [--all] [--csv] [--password <pw>]");
        process::exit(1);
    }

    let pdf_path = &args[0];
    let mut page_num: usize = 1;
    let mut all = false;
    let mut csv = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                i += 1;
                page_num = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .filter(|&page| page > 0)
                    .unwrap_or_else(|| {
                        statusln!("-p requires a positive page number");
                        process::exit(2);
                    });
            }
            "--all" => all = true,
            "--csv" => csv = true,
            _ => {}
        }
        i += 1;
    }

    let doc = open_document(pdf_path, password.as_deref())?;
    let (first_page, end_page) = if all {
        (0, doc.page_count())
    } else {
        let page_index = page_num - 1;
        let _ = doc.page(page_index)?;
        (page_index, page_index + 1)
    };

    // ICC transforms are per-document; share the cache across pages.
    let mut icc_cache = zpdf::IccCache::new();

    for pi in first_page..end_page {
        let page = doc.page(pi)?;
        let mut font_cache = doc.load_page_fonts(&page);
        let content_bytes = doc.page_content_bytes(&page)?;

        let mut spans: Vec<zpdf::TextSpan> = Vec::new();
        let mut rules: Vec<zpdf::RuleLine> = Vec::new();
        {
            let oc_config = doc.oc_config().unwrap_or_default();
            let interpreter = zpdf::ContentInterpreter::new(page.effective_box())
                .with_page_user_unit(page.user_unit)
                .with_fonts(&mut font_cache)
                .with_document(doc.file(), &page.resources)
                .with_shared_fonts(&doc)
                .with_colors(&mut icc_cache)
                .with_optional_content(&oc_config)
                .with_text_sink(&mut spans)
                .with_rule_sink(&mut rules)
                .with_skip_images(true)
                .with_skip_type3_painting(true)
                .with_operand_stack_limit(doc.file().limits().max_operand_stack_depth as usize);
            let (_, mut stats) = interpreter.interpret_with_stats(&content_bytes);
            stats.diagnostics.set_page(pi);
            stats.diagnostics.ensure_text_complete()?;
        }

        let tables = zpdf::detect_tables_with_rules(&spans, &rules);
        if all {
            outln!(
                out,
                "===== Page {} ({} table(s)) =====",
                pi + 1,
                tables.len()
            )?;
        }
        for (ti, t) in tables.iter().enumerate() {
            outln!(out, "--- Table {} ({}x{}) ---", ti + 1, t.rows(), t.cols())?;
            outln!(out, "{}", if csv { t.to_csv() } else { t.to_tsv() })?;
        }
        if tables.is_empty() && !all {
            statusln!("No tables detected on page {}.", pi + 1);
        }
        out.flush().map_err(zpdf::Error::Io)?;
    }

    Ok(())
}

fn cmd_render(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!(
            "Usage: zpdf render <file.pdf> [-p <page>] [-o <output.png>] [--dpi <dpi>] [--backend cpu|wgpu] [--aliasing-threshold <0..=255>] [--stats] [--force] [--password <pw>]"
        );
        process::exit(1);
    }

    let pdf_path = &args[0];
    let mut page_num: usize = 1;
    let mut output: Option<String> = None;
    let mut dpi: f32 = 150.0;
    let mut backend = String::from("cpu");
    let mut aliasing_threshold: Option<u8> = None;
    let mut stats = false;
    let mut force = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                i += 1;
                page_num = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .filter(|&page| page > 0)
                    .unwrap_or_else(|| {
                        statusln!("-p requires a positive page number");
                        process::exit(2);
                    });
            }
            "-o" => {
                i += 1;
                if let Some(s) = args.get(i) {
                    output = Some(s.clone());
                }
            }
            "--dpi" => {
                i += 1;
                dpi = args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| {
                    statusln!("--dpi requires a number");
                    process::exit(2);
                });
            }
            "--backend" => {
                i += 1;
                // The `_ => {}` arm below silently ignores unknown flags, so an
                // unparsed/typo'd backend value would otherwise render CPU silently.
                // Capture and validate explicitly at render time.
                backend = args.get(i).cloned().unwrap_or_else(|| {
                    statusln!("--backend requires a value (cpu|wgpu)");
                    process::exit(2);
                });
            }
            "--aliasing-threshold" => {
                i += 1;
                aliasing_threshold = Some(
                    args.get(i)
                        .and_then(|s| s.parse::<u8>().ok())
                        .unwrap_or_else(|| {
                            statusln!("--aliasing-threshold requires an integer in 0..=255");
                            process::exit(2);
                        }),
                );
            }
            "--stats" => stats = true,
            "--force" => force = true,
            arg if arg.starts_with("--aliasing-threshold=") => {
                let raw = &arg["--aliasing-threshold=".len()..];
                aliasing_threshold = Some(raw.parse::<u8>().unwrap_or_else(|_| {
                    statusln!("--aliasing-threshold requires an integer in 0..=255");
                    process::exit(2);
                }));
            }
            _ => {}
        }
        i += 1;
    }

    if !dpi.is_finite() || dpi <= 0.0 {
        statusln!("--dpi must be a finite number greater than zero");
        process::exit(2);
    }
    if aliasing_threshold.is_some() && backend != "cpu" {
        statusln!("--aliasing-threshold is only supported with --backend cpu");
        process::exit(2);
    }

    let is_derived = output.is_none();
    let output = output.unwrap_or_else(|| String::from("output.png"));
    let out_path = Path::new(&output);
    if output::paths_refer_to_same_file(Path::new(pdf_path), out_path) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }
    let allow_overwrite = !is_derived || force;
    if !allow_overwrite {
        output::check_derived_overwrite(out_path, false).map_err(zpdf::Error::Io)?;
    }

    let doc = open_document(pdf_path, password.as_deref())?;

    let page_index = page_num.saturating_sub(1);
    let page = doc.page(page_index)?;

    // CropBox ∩ MediaBox: the rect actually rendered (falls back to MediaBox).
    let page_box = page.effective_box_points();

    statusln!(
        "Rendering page {} ({:.0}x{:.0} pt) at {} DPI...",
        page_num,
        page_box.width(),
        page_box.height(),
        dpi
    );

    let scale = dpi / 72.0;
    let image_downscale = {
        #[cfg(feature = "cpu")]
        {
            if backend == "cpu" {
                zpdf::cpu::CpuRenderer::new()
                    .with_limits(doc.file().limits())
                    .raster_scale(page_box, scale)
            } else {
                None
            }
        }
        #[cfg(not(feature = "cpu"))]
        {
            None
        }
    };
    let options = zpdf::PageInterpretOptions::for_cpu_raster(image_downscale, scale);
    let zpdf::InterpretedPage {
        stats: interpretation_stats,
        display_list,
        fonts: font_cache,
        images: image_cache,
        content_bytes,
        ..
    } = zpdf::interpret_page(&doc, page_index, options)?;
    interpretation_stats.diagnostics.ensure_complete()?;
    statusln!("  Fonts loaded: {}", font_cache.len());
    statusln!("  Content stream: {content_bytes} bytes decoded");

    statusln!("  Display list: {} commands", display_list.commands.len());

    // Count command types
    let mut fills = 0;
    let mut strokes = 0;
    let mut glyphs = 0;
    let mut clips = 0;
    let mut images = 0;
    for cmd in &display_list.commands {
        match cmd {
            zpdf::display_list::RenderCommand::FillPath { .. } => fills += 1,
            zpdf::display_list::RenderCommand::StrokePath { .. } => strokes += 1,
            zpdf::display_list::RenderCommand::DrawGlyphRun(_) => glyphs += 1,
            zpdf::display_list::RenderCommand::PushClip { .. } => clips += 1,
            zpdf::display_list::RenderCommand::DrawImage(_)
            | zpdf::display_list::RenderCommand::DrawInlineImage(_) => images += 1,
            _ => {}
        }
    }
    statusln!("    Fills: {fills}, Strokes: {strokes}, Glyph runs: {glyphs}, Clips: {clips}, Images: {images}");

    // Render with the selected backend. The DisplayList above is backend-agnostic;
    // we branch only here. Both arms route through `save_rgba` for one encoder path.
    #[allow(unused_imports)]
    use zpdf::RenderBackend;

    match backend.as_str() {
        #[cfg(feature = "cpu")]
        "cpu" => {
            let mut renderer = zpdf::cpu::CpuRenderer::new()
                .with_limits(doc.file().limits())
                .with_aliasing_threshold(aliasing_threshold)
                .with_fonts(&font_cache)
                .with_images(&image_cache);
            let start = std::time::Instant::now();
            let rendered: zpdf::cpu::RenderedPage = renderer
                .render_display_list(&display_list, scale)
                .map_err(|e| zpdf::Error::StreamDecode(e.to_string()))?;
            let wall = start.elapsed();
            statusln!(
                "  Rendered (cpu): {}x{} pixels",
                rendered.width,
                rendered.height
            );
            if stats {
                statusln!("  Stats: cpu wall {:.2}ms", wall.as_secs_f64() * 1000.0);
            }
            save_rgba(
                &output,
                allow_overwrite,
                rendered.width,
                rendered.height,
                &rendered.data,
            )?;
        }
        #[cfg(not(feature = "cpu"))]
        "cpu" => {
            statusln!("--backend cpu requires building with --features cpu");
            process::exit(1);
        }
        #[cfg(feature = "gpu")]
        "wgpu" => {
            let mut renderer = zpdf::gpu::WgpuRenderer::new()
                .with_limits(doc.file().limits())
                .with_fonts(&font_cache)
                .with_images(&image_cache)
                .with_gpu_timing(stats);
            let start = std::time::Instant::now();
            let rendered = renderer
                .render_display_list(&display_list, scale)
                .map_err(|e| zpdf::Error::StreamDecode(e.to_string()))?;
            let wall = start.elapsed();
            statusln!(
                "  Rendered (wgpu): {}x{} pixels",
                rendered.width,
                rendered.height
            );
            if stats {
                match renderer.last_gpu_time_ns() {
                    Some(ns) => statusln!(
                        "  Stats: wall {:.2}ms, gpu pass {:.2}ms",
                        wall.as_secs_f64() * 1000.0,
                        ns as f64 / 1_000_000.0
                    ),
                    None => statusln!(
                        "  Stats: wall {:.2}ms, gpu pass time unavailable (adapter lacks timestamp queries)",
                        wall.as_secs_f64() * 1000.0
                    ),
                }
            }
            save_rgba(
                &output,
                allow_overwrite,
                rendered.width,
                rendered.height,
                &rendered.data,
            )?;
        }
        #[cfg(not(feature = "gpu"))]
        "wgpu" => {
            statusln!("--backend wgpu requires building with --features gpu");
            process::exit(1);
        }
        other => {
            statusln!("unknown --backend '{other}' (expected cpu|wgpu)");
            process::exit(2);
        }
    }

    statusln!("  Saved to: {output}");

    Ok(())
}

/// Save a tight RGBA8 buffer (top-left origin, `len == w*h*4`) atomically as
/// an image (inferred from `path`, e.g. PNG). Shared by both render backends
/// and `compare` so output goes through a single atomic encoder path.
fn save_rgba(path: &str, allow_overwrite: bool, w: u32, h: u32, data: &[u8]) -> zpdf::Result<()> {
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| zpdf::Error::StreamDecode("rgba dimensions overflow".into()))?;
    if data.len() != expected {
        return Err(zpdf::Error::StreamDecode(
            "rgba buffer size mismatch".into(),
        ));
    }
    let format = image::ImageFormat::from_path(path)
        .map_err(|e| zpdf::Error::StreamDecode(format!("save {path}: {e}")))?;
    output::write_atomic_image(Path::new(path), allow_overwrite, w, h, data, format)
        .map_err(zpdf::Error::Io)
}

fn cmd_debug_stream(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    if args.len() < 3 {
        statusln!("Usage: zpdf debug-stream <file.pdf> <obj_num> <gen_num>");
        process::exit(1);
    }
    let data = fs::read(&args[0]).map_err(zpdf::Error::Io)?;
    let doc = zpdf::PdfDocument::open(data)?;
    let obj_num: u32 = args[1].parse().unwrap_or(0);
    let gen_num: u16 = args[2].parse().unwrap_or(0);
    let id = zpdf::ObjectId(obj_num, gen_num);
    let decoded = doc.file().resolve_stream_data(id)?;
    let text = String::from_utf8_lossy(&decoded);
    outln!(out, "{text}")?;
    Ok(())
}

/// Shared: build an IncrementalWriter from a file path. An encrypted input is
/// opened with `password` (user or owner); without one, only a document whose
/// user password is empty opens, and the update is written with its key.
fn build_writer(
    path: &str,
    password: Option<&str>,
) -> zpdf::Result<zpdf_writer::IncrementalWriter> {
    let data = fs::read(path).map_err(zpdf::Error::Io)?;
    match password {
        Some(pw) => zpdf_writer::IncrementalWriter::new_with_password(data, pw.as_bytes()),
        None => zpdf_writer::IncrementalWriter::new(data),
    }
}

/// Shared: write the incremental update atomically to disk, refusing when
/// `out_path` refers to any of `input_paths`.
fn write_output(
    writer: &zpdf_writer::IncrementalWriter,
    input_paths: &[&Path],
    out_path: &Path,
) -> zpdf::Result<()> {
    for input in input_paths {
        if output::paths_refer_to_same_file(input, out_path) {
            return Err(zpdf::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Output path must differ from input",
            )));
        }
    }
    output::write_atomic(out_path, |w| writer.write(w)).map_err(zpdf::Error::Io)
}

/// Warn when the document has signatures (edits may invalidate them).
fn warn_signatures(doc: &zpdf::PdfDocument) {
    if !doc.signatures().is_empty() {
        statusln!("Warning: document is digitally signed; this edit may invalidate signatures.");
    }
}

/// Load explicitly supplied authoring fonts; a configured provider never
/// falls back to machine-specific fonts.
fn extract_font_files(
    args: &[String],
) -> zpdf::Result<(Vec<String>, Option<std::sync::Arc<zpdf::FontProvider>>)> {
    let mut rest = Vec::new();
    let mut provider = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--font-file" {
            let path = args
                .get(i + 1)
                .filter(|s| !s.starts_with('-'))
                .ok_or_else(|| {
                    zpdf::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "--font-file requires a path",
                    ))
                })?;
            let p = provider
                .get_or_insert_with(|| std::sync::Arc::new(zpdf::FontProvider::memory_only()));
            p.register(fs::read(path).map_err(zpdf::Error::Io)?, 0)?;
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    Ok((rest, provider))
}

fn cmd_fill(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let (args, font_provider) = extract_font_files(&args)?;
    let mut input = None;
    let mut output = None;
    let mut sets: Vec<(String, String)> = Vec::new();
    let mut list = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--set" => {
                if let Some(val) = args.get(i + 1) {
                    if let Some(pos) = val.find('=') {
                        let (name, value) = val.split_at(pos);
                        sets.push((name.to_string(), value[1..].to_string()));
                        i += 2;
                    } else {
                        statusln!("--set requires NAME=VALUE");
                        process::exit(1);
                    }
                } else {
                    statusln!("--set requires a value");
                    process::exit(1);
                }
            }
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            "--list" => {
                list = true;
                i += 1;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(input_path) = input else {
        statusln!(
            "Usage: zpdf fill <file.pdf> --set NAME=VALUE [--set ...] [--list] [--font-file font.ttf] [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    };

    if list {
        let doc = open_document(&input_path, password.as_deref())?;
        if let Some(form) = doc.acro_form() {
            outln!(out, "Fields:")?;
            for field in &form.fields {
                let val = field
                    .value
                    .as_ref()
                    .map(|v| format!("{:?}", v))
                    .unwrap_or_else(|| "None".to_string());
                outln!(out, "  {} ({:?}): {}", field.name, field.kind, val)?;
            }
        } else {
            outln!(out, "No AcroForm.")?;
        }
        return Ok(());
    }

    let Some(out_path) = output else {
        statusln!("-o <out.pdf> required");
        process::exit(1);
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }

    let mut writer = build_writer(&input_path, password.as_deref())?;
    if let Some(provider) = font_provider {
        writer.set_font_provider(provider);
    }
    warn_signatures(writer.document());
    let mut filler = zpdf_writer::FormFiller::new(&mut writer)?;
    for (name, value) in &sets {
        filler.set(name, value)?;
    }
    filler.finish()?;
    write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
    statusln!("Filled {} fields → {}", sets.len(), out_path);
    Ok(())
}

/// Concatenate two or more PDFs: the first file is the base, the pages of
/// every following file are appended (deep-copied with renumbering).
fn cmd_merge(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut inputs: Vec<String> = Vec::new();
    let mut output = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                inputs.push(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }

    if inputs.len() < 2 {
        statusln!(
            "Usage: zpdf merge <a.pdf> <b.pdf> [more.pdf ...] [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    }
    let Some(out_path) = output else {
        statusln!("-o <out.pdf> required");
        process::exit(1);
    };
    let out_ref = Path::new(&out_path);
    if inputs
        .iter()
        .any(|inp| output::paths_refer_to_same_file(Path::new(inp), out_ref))
    {
        statusln!("Output path must differ from every input");
        process::exit(1);
    }

    // One --password serves every input: an input that opens without it
    // (unencrypted, or encrypted with an empty user password) must not fail
    // on a password meant for another input.
    let mut writer = match build_writer(&inputs[0], password.as_deref()) {
        Err(zpdf::Error::WrongPassword) if password.is_some() => {
            build_writer(&inputs[0], None).map_err(|_| zpdf::Error::WrongPassword)?
        }
        other => other?,
    };
    warn_signatures(writer.document());
    let mut total = writer.document().page_count();
    for path in &inputs[1..] {
        let data: std::sync::Arc<[u8]> = fs::read(path).map_err(zpdf::Error::Io)?.into();
        let source = match password.as_deref() {
            Some(pw) => match zpdf::PdfDocument::open_with_password(data.clone(), pw.as_bytes()) {
                Err(zpdf::Error::WrongPassword) => {
                    zpdf::PdfDocument::open(data).map_err(|_| zpdf::Error::WrongPassword)?
                }
                other => other?,
            },
            None => zpdf::PdfDocument::open(data)?,
        };
        let appended = writer.append_document(source.file())?;
        total += appended;
        statusln!("{path}: {appended} page(s) appended");
    }
    let input_paths: Vec<&Path> = inputs.iter().map(|p| Path::new(p.as_str())).collect();
    write_output(&writer, &input_paths, out_ref)?;
    statusln!(
        "Merged {} file(s), {total} page(s) → {out_path}",
        inputs.len()
    );
    Ok(())
}

/// Split a PDF into per-range files. With no --pages, writes one file per
/// page (`<stem>-N.pdf`); with `--pages`, extracts one file with those pages.
fn cmd_split(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output: Option<String> = None;
    let mut pages_spec: Option<String> = None;
    let mut force = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            "--pages" => {
                pages_spec = args.get(i + 1).cloned();
                i += 2;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    let Some(input_path) = input else {
        statusln!(
            "Usage: zpdf split <file.pdf> [--pages 1,3-5] [-o <out.pdf|out-dir>] [--force] [--password <pw>]"
        );
        process::exit(1);
    };

    let doc = open_document(&input_path, password.as_deref())?;
    let total = doc.page_count();

    match pages_spec {
        // One output containing the selected pages.
        Some(spec) => {
            let pages = parse_page_list(&spec).unwrap_or_else(|error| {
                statusln!("invalid page list: {error}");
                process::exit(1);
            });
            if pages.iter().any(|&p| p >= total) {
                statusln!("page out of range (document has {total} pages)");
                process::exit(1);
            }
            let is_derived = output.is_none();
            let out_path = output.unwrap_or_else(|| derive_split_name(&input_path, None));
            let out_ref = Path::new(&out_path);
            if output::paths_refer_to_same_file(Path::new(&input_path), out_ref) {
                statusln!("Output path must differ from input");
                process::exit(1);
            }
            let allow_overwrite = !is_derived || force;
            if !allow_overwrite {
                output::check_derived_overwrite(out_ref, false).map_err(zpdf::Error::Io)?;
            }
            let bytes = zpdf_writer::extract_pages(doc.file(), &pages)?;
            output::write_atomic_bytes_checked(out_ref, &bytes, allow_overwrite)
                .map_err(zpdf::Error::Io)?;
            statusln!("{} page(s) → {out_path}", pages.len());
        }
        // One output per page: <stem>-<N>.pdf next to the input (or in -o dir).
        None => {
            let stem = Path::new(&input_path)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "page".to_string());
            let out_paths: Vec<String> = (0..total)
                .map(|p| match &output {
                    Some(dir) => {
                        format!("{}/{stem}-{}.pdf", dir.trim_end_matches(['/', '\\']), p + 1)
                    }
                    None => derive_split_name(&input_path, Some(p + 1)),
                })
                .collect();
            for out_path in &out_paths {
                let out_ref = Path::new(out_path);
                if output::paths_refer_to_same_file(Path::new(&input_path), out_ref) {
                    statusln!("Output path must differ from input");
                    process::exit(1);
                }
                if !force {
                    output::check_derived_overwrite(out_ref, false).map_err(zpdf::Error::Io)?;
                }
            }
            for (p, out_path) in out_paths.iter().enumerate() {
                let bytes = zpdf_writer::extract_pages(doc.file(), &[p])?;
                output::write_atomic_bytes_checked(Path::new(out_path), &bytes, force)
                    .map_err(zpdf::Error::Io)?;
                statusln!("page {} → {out_path}", p + 1);
            }
        }
    }
    Ok(())
}

/// Rewrite a PDF from its object graph: garbage-collect unreachable objects,
/// renumber densely, decrypt (when opened with a password) and optionally
/// compress bare streams.
fn cmd_optimize(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut no_compress = false;
    let mut encrypt_algo = None;
    let mut user_pw = None;
    let mut owner_pw = None;
    let mut max_image_dim: Option<u32> = None;
    let mut linearize = false;
    let mut pdfa: Option<String> = None;
    let mut fallback_font_path: Option<String> = None;
    let mut icc_path: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        // Keep omitted options distinct from explicitly empty passwords. As for
        // --password, use the inline form for values beginning with a dash.
        let arg = args[i].as_str();
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(flag, value)| (flag, Some(value)));
        let encryption_option = match flag {
            "--encrypt" => Some(&mut encrypt_algo),
            "--user-password" => Some(&mut user_pw),
            "--owner-password" => Some(&mut owner_pw),
            _ => None,
        };
        if let Some(option) = encryption_option {
            if let Some(value) = inline {
                *option = Some(value);
                i += 1;
            } else if let Some(value) = args.get(i + 1).filter(|v| !v.starts_with('-')) {
                *option = Some(value.as_str());
                i += 2;
            } else {
                statusln!("{flag} requires a value; use {flag}=<value> for a leading dash");
                process::exit(2);
            }
            continue;
        }
        match arg {
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            "--no-compress" => {
                no_compress = true;
                i += 1;
            }
            "--max-image-dim" => {
                max_image_dim = args.get(i + 1).and_then(|s| s.parse().ok());
                if max_image_dim.is_none() {
                    statusln!("--max-image-dim requires a positive pixel count");
                    process::exit(1);
                }
                i += 2;
            }
            "--linearize" => {
                linearize = true;
                i += 1;
            }
            "--pdfa" => {
                pdfa = args.get(i + 1).cloned();
                i += 2;
            }
            "--fallback-font" => {
                fallback_font_path = args.get(i + 1).cloned();
                i += 2;
            }
            "--icc" => {
                icc_path = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    let (Some(input_path), Some(out_path)) = (input, output) else {
        statusln!(
            "Usage: zpdf optimize <file.pdf> -o <out.pdf> [--no-compress] [--password <pw>]\n       \
             [--max-image-dim N] [--encrypt aes256|rc4 --user-password <pw> --owner-password <pw>]"
        );
        process::exit(1);
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }

    if encrypt_algo.is_none() && (user_pw.is_some() || owner_pw.is_some()) {
        statusln!("--user-password and --owner-password require --encrypt aes256 or rc4");
        process::exit(2);
    }
    let user_pw = user_pw.unwrap_or_default();
    let owner_pw = owner_pw.unwrap_or_default();
    let encrypt = match encrypt_algo {
        None => None,
        Some("aes256") => Some(zpdf_writer::EncryptionConfig::aes256(user_pw, owner_pw)),
        Some("rc4") => Some(zpdf_writer::EncryptionConfig::rc4_128(user_pw, owner_pw)),
        Some(other) => {
            statusln!("Unknown --encrypt algorithm: {other} (use aes256 or rc4)");
            process::exit(1);
        }
    };

    let pdfa = match pdfa.as_deref() {
        None => None,
        Some("pdfa-1b") | Some("a-1b") => Some(zpdf_writer::PdfaProfile::A1b),
        Some("pdfa-2b") | Some("a-2b") => Some(zpdf_writer::PdfaProfile::A2b),
        Some("pdfa-3b") | Some("a-3b") => Some(zpdf_writer::PdfaProfile::A3b),
        Some(other) => {
            statusln!("Unknown --pdfa profile: {other} (use pdfa-1b, pdfa-2b, or pdfa-3b)");
            process::exit(1);
        }
    };
    if pdfa.is_some() && encrypt.is_some() {
        statusln!("--pdfa cannot be combined with --encrypt (PDF/A forbids encryption)");
        process::exit(1);
    }
    if pdfa.is_some() && linearize {
        statusln!("--pdfa cannot be combined with --linearize (use one or the other)");
        process::exit(1);
    }
    let pdfa = match pdfa {
        None => None,
        Some(profile) => {
            let icc = match icc_path.as_deref() {
                Some(p) => Some(std::fs::read(p).map_err(zpdf::Error::Io)?),
                None => None,
            };
            let fallback_font = match fallback_font_path.as_deref() {
                Some(p) => Some(std::fs::read(p).map_err(zpdf::Error::Io)?),
                None => None,
            };
            Some(zpdf_writer::PdfaConvertConfig {
                profile,
                icc,
                fallback_font,
            })
        }
    };

    let doc = open_document(&input_path, password.as_deref())?;
    warn_signatures(&doc);
    if doc.is_encrypted() && encrypt.is_none() && pdfa.is_none() {
        statusln!("Note: output will be decrypted (rewrite drops /Encrypt).");
    }
    let options = zpdf_writer::RewriteOptions {
        compress_uncompressed: !no_compress,
        encrypt,
        max_image_dimension: max_image_dim,
        pdfa,
    };
    let bytes = if linearize {
        if encrypt_algo.is_some() {
            statusln!("--linearize cannot be combined with --encrypt");
            process::exit(1);
        }
        zpdf_writer::linearize_pdf(doc.file())?
    } else {
        zpdf_writer::rewrite_pdf(doc.file(), &options)?
    };

    let in_size = fs::metadata(&input_path).map_err(zpdf::Error::Io)?.len();
    let out_size = bytes.len() as u64;
    output::write_atomic_bytes(Path::new(&out_path), &bytes).map_err(zpdf::Error::Io)?;
    statusln!(
        "{input_path} ({in_size} B) → {out_path} ({out_size} B, {:+.1}%)",
        (out_size as f64 - in_size as f64) / in_size as f64 * 100.0
    );
    Ok(())
}

/// Author an annotation onto a page: highlight/underline/strikeout/squiggly
/// (from a rect), note, free text, square, circle or line.
fn cmd_annotate(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut page_num: usize = 1;
    let mut kind: Option<String> = None;
    let mut rect: Option<zpdf::Rect> = None;
    let mut at: Option<(f64, f64)> = None;
    let mut to: Option<(f64, f64)> = None;
    let mut text: Option<String> = None;
    let mut color: Option<(f64, f64, f64)> = None;
    let mut interior: Option<(f64, f64, f64)> = None;
    let mut width: f64 = 1.0;
    let mut size: Option<f64> = None;
    let mut icon: Option<String> = None;

    let usage = || {
        statusln!(
            "Usage: zpdf annotate <file.pdf> -p <page> --kind <highlight|underline|strikeout|squiggly|note|freetext|square|circle|line>\n       [--rect X0,Y0,X1,Y1] [--at X,Y] [--to X,Y] [--text STR] [--color R,G,B] [--interior R,G,B]\n       [--width W] [--size S] [--icon NAME] [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    };

    let parse_nums = |s: &str, n: usize, what: &str| -> Vec<f64> {
        let vals: Vec<f64> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        if vals.len() != n {
            statusln!("{what} requires {n} comma-separated numbers");
            process::exit(1);
        }
        vals
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                page_num = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .filter(|&p: &usize| p > 0)
                    .unwrap_or_else(|| {
                        statusln!("-p requires a positive page number");
                        process::exit(2);
                    });
                i += 2;
            }
            "--kind" => {
                kind = args.get(i + 1).cloned();
                i += 2;
            }
            "--rect" => {
                let v = parse_nums(
                    args.get(i + 1).map(String::as_str).unwrap_or(""),
                    4,
                    "--rect",
                );
                rect = Some(zpdf::Rect::new(v[0], v[1], v[2], v[3]));
                i += 2;
            }
            "--at" => {
                let v = parse_nums(args.get(i + 1).map(String::as_str).unwrap_or(""), 2, "--at");
                at = Some((v[0], v[1]));
                i += 2;
            }
            "--to" => {
                let v = parse_nums(args.get(i + 1).map(String::as_str).unwrap_or(""), 2, "--to");
                to = Some((v[0], v[1]));
                i += 2;
            }
            "--text" => {
                text = args.get(i + 1).cloned();
                i += 2;
            }
            "--color" => {
                let v = parse_nums(
                    args.get(i + 1).map(String::as_str).unwrap_or(""),
                    3,
                    "--color",
                );
                color = Some((v[0], v[1], v[2]));
                i += 2;
            }
            "--interior" => {
                let v = parse_nums(
                    args.get(i + 1).map(String::as_str).unwrap_or(""),
                    3,
                    "--interior",
                );
                interior = Some((v[0], v[1], v[2]));
                i += 2;
            }
            "--width" => {
                width = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(1.0);
                i += 2;
            }
            "--size" => {
                size = args.get(i + 1).and_then(|s| s.parse().ok());
                i += 2;
            }
            "--icon" => {
                icon = args.get(i + 1).cloned();
                i += 2;
            }
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    let (Some(input_path), Some(out_path), Some(kind)) = (input, output, kind) else {
        usage();
        unreachable!()
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }

    let markup = |mk: zpdf::MarkupKind| -> zpdf::AnnotationSpec {
        let Some(r) = rect else {
            statusln!("--rect X0,Y0,X1,Y1 required for text markup");
            process::exit(1);
        };
        zpdf::AnnotationSpec::markup_from_rects(
            mk,
            &[r],
            color.unwrap_or((1.0, 1.0, 0.0)),
            text.clone(),
        )
    };

    let spec = match kind.as_str() {
        "highlight" => markup(zpdf::MarkupKind::Highlight),
        "underline" => markup(zpdf::MarkupKind::Underline),
        "strikeout" => markup(zpdf::MarkupKind::StrikeOut),
        "squiggly" => markup(zpdf::MarkupKind::Squiggly),
        "note" => {
            let Some((x, y)) = at else {
                statusln!("--at X,Y required for note");
                process::exit(1);
            };
            zpdf::AnnotationSpec::Note {
                x,
                y,
                contents: text.clone().unwrap_or_default(),
                color,
                icon: icon.clone(),
            }
        }
        "freetext" => {
            let Some(r) = rect else {
                statusln!("--rect X0,Y0,X1,Y1 required for freetext");
                process::exit(1);
            };
            zpdf::AnnotationSpec::FreeText {
                rect: r,
                contents: text.clone().unwrap_or_default(),
                size,
                color,
            }
        }
        "square" | "circle" => {
            let Some(r) = rect else {
                statusln!("--rect X0,Y0,X1,Y1 required for square/circle");
                process::exit(1);
            };
            let c = color.unwrap_or((1.0, 0.0, 0.0));
            if kind == "square" {
                zpdf::AnnotationSpec::Square {
                    rect: r,
                    color: c,
                    interior,
                    width,
                }
            } else {
                zpdf::AnnotationSpec::Circle {
                    rect: r,
                    color: c,
                    interior,
                    width,
                }
            }
        }
        "line" => {
            let (Some((x1, y1)), Some((x2, y2))) = (at, to) else {
                statusln!("--at X,Y and --to X,Y required for line");
                process::exit(1);
            };
            zpdf::AnnotationSpec::Line {
                x1,
                y1,
                x2,
                y2,
                color: color.unwrap_or((1.0, 0.0, 0.0)),
                width,
            }
        }
        other => {
            statusln!("Unknown annotation kind: {other}");
            process::exit(1);
        }
    };

    let mut writer = build_writer(&input_path, password.as_deref())?;
    warn_signatures(writer.document());
    writer.add_annotation(page_num - 1, &spec)?;
    write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
    statusln!("{kind} annotation on page {page_num} → {out_path}");
    Ok(())
}

/// Digitally sign a PDF with a PKCS#8 private key (RSA or ECDSA P-256) and
/// its DER certificate, producing an incremental signed revision.
fn cmd_sign(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut key_path: Option<String> = None;
    let mut cert_path: Option<String> = None;
    let mut name: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut location: Option<String> = None;
    let mut subfilter = zpdf_writer::SubFilter::AdbePkcs7Detached;
    let mut appearance = false;
    let mut appearance_rect: Option<String> = None;
    let mut tsa_url: Option<String> = None;
    let mut cert_chain_paths: Vec<String> = Vec::new();
    let mut crl_paths: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--key" => {
                key_path = args.get(i + 1).cloned();
                i += 2;
            }
            "--cert" => {
                cert_path = args.get(i + 1).cloned();
                i += 2;
            }
            "--name" => {
                name = args.get(i + 1).cloned();
                i += 2;
            }
            "--reason" => {
                reason = args.get(i + 1).cloned();
                i += 2;
            }
            "--location" => {
                location = args.get(i + 1).cloned();
                i += 2;
            }
            "--subfilter" => {
                subfilter = match args.get(i + 1).map(String::as_str) {
                    Some("pkcs7") | Some("adbe.pkcs7.detached") => {
                        zpdf_writer::SubFilter::AdbePkcs7Detached
                    }
                    Some("cades") | Some("ETSI.CAdES.detached") => {
                        zpdf_writer::SubFilter::EtsiCAdESDetached
                    }
                    other => {
                        statusln!(
                            "Unknown --subfilter {:?} (use pkcs7 or cades)",
                            other.unwrap_or("")
                        );
                        process::exit(1);
                    }
                };
                i += 2;
            }
            "--appearance" => {
                appearance = true;
                i += 1;
            }
            "--appearance-rect" => {
                appearance_rect = args.get(i + 1).cloned();
                i += 2;
            }
            "--tsa" => {
                tsa_url = args.get(i + 1).cloned();
                i += 2;
            }
            "--cert-chain" => {
                if let Some(p) = args.get(i + 1) {
                    cert_chain_paths.push(p.clone());
                }
                i += 2;
            }
            "--crl" => {
                if let Some(p) = args.get(i + 1) {
                    crl_paths.push(p.clone());
                }
                i += 2;
            }
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    let (Some(input_path), Some(out_path), Some(key_path), Some(cert_path)) =
        (input, output, key_path, cert_path)
    else {
        statusln!(
            "Usage: zpdf sign <file.pdf> --key <key.p8.der> --cert <cert.der> [--name S] [--reason S] [--location S] [--password <pw>] -o <out.pdf>\n  key: PKCS#8 DER (RSA or ECDSA P-256); cert: X.509 DER with the matching public key"
        );
        process::exit(1);
    };
    let out_ref = Path::new(&out_path);
    if output::paths_refer_to_same_file(Path::new(&input_path), out_ref)
        || output::paths_refer_to_same_file(Path::new(&key_path), out_ref)
        || output::paths_refer_to_same_file(Path::new(&cert_path), out_ref)
    {
        statusln!("Output path must differ from input");
        process::exit(1);
    }

    let key_bytes = fs::read(&key_path).map_err(zpdf::Error::Io)?;
    let cert_bytes = fs::read(&cert_path).map_err(zpdf::Error::Io)?;
    // Auto-detect PEM vs DER for both key and cert.
    let key = if key_bytes.starts_with(b"-----BEGIN") {
        zpdf_writer::SigningKey::from_pem(&key_bytes)?
    } else {
        zpdf_writer::SigningKey::from_pkcs8_der(&key_bytes)
            .or_else(|_| zpdf_writer::SigningKey::rsa_from_pkcs1_der(&key_bytes))?
    };
    let cert_der = if cert_bytes.starts_with(b"-----BEGIN CERTIFICATE-----") {
        zpdf_writer::sign::pem_decode(&cert_bytes, "CERTIFICATE")?
    } else {
        cert_bytes
    };

    let extra_certs: Vec<Vec<u8>> = cert_chain_paths
        .iter()
        .map(|p| {
            let b = fs::read(p).map_err(zpdf::Error::Io)?;
            if b.starts_with(b"-----BEGIN CERTIFICATE-----") {
                zpdf_writer::sign::pem_decode(&b, "CERTIFICATE")
            } else {
                Ok(b)
            }
        })
        .collect::<zpdf::Result<_>>()?;
    let crls: Vec<Vec<u8>> = crl_paths
        .iter()
        .map(|p| fs::read(p).map_err(zpdf::Error::Io))
        .collect::<zpdf::Result<_>>()?;

    let appearance = if appearance {
        let rect = match appearance_rect.as_deref() {
            Some(s) => parse_rect(s).unwrap_or_else(|| {
                statusln!("--appearance-rect X0,Y0,X1,Y1 required with --appearance");
                process::exit(1);
            }),
            None => zpdf::Rect::new(20.0, 20.0, 220.0, 60.0),
        };
        Some(zpdf_writer::AppearanceSpec {
            rect,
            ..Default::default()
        })
    } else {
        None
    };

    let timestamp = match tsa_url {
        #[cfg(feature = "timestamp")]
        Some(url) => Some(Box::new(zpdf_writer::UreqTimestampRequester::new(url))
            as Box<dyn zpdf_writer::TimestampRequester>),
        #[cfg(not(feature = "timestamp"))]
        Some(_) => {
            statusln!("--tsa requires building zpdf with the `timestamp` feature");
            process::exit(1);
        }
        None => None,
    };

    let writer = build_writer(&input_path, password.as_deref())?;
    let signed = writer.sign(
        &cert_der,
        &key,
        &zpdf_writer::SignatureOptions {
            name,
            reason,
            location,
            subfilter,
            appearance,
            extra_certs,
            crls,
            timestamp,
            ..Default::default()
        },
    )?;
    output::write_atomic_bytes(out_ref, &signed).map_err(zpdf::Error::Io)?;
    statusln!("Signed → {out_path}");
    statusln!("Note: certificate chain trust is not established by zpdf; viewers will show the signer as untrusted unless the certificate is in their trust store.");
    Ok(())
}

/// Parse a `X0,Y0,X1,Y1` rect string.
fn parse_rect(s: &str) -> Option<zpdf::Rect> {
    let parts: Vec<f64> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
    if parts.len() == 4 {
        Some(zpdf::Rect::new(parts[0], parts[1], parts[2], parts[3]))
    } else {
        None
    }
}

/// `input.pdf` → `input-split.pdf` or `input-3.pdf` for a page number.
fn derive_split_name(input: &str, page: Option<usize>) -> String {
    let path = Path::new(input);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "out".to_string());
    let dir = path.parent().map(|p| p.to_string_lossy().to_string());
    let name = match page {
        Some(n) => format!("{stem}-{n}.pdf"),
        None => format!("{stem}-split.pdf"),
    };
    match dir.as_deref() {
        Some("") | None => name,
        Some(d) => format!("{d}/{name}"),
    }
}

fn cmd_pages(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut rotates: Vec<(Vec<usize>, i32)> = Vec::new();
    let mut deletes: Vec<usize> = Vec::new();
    let mut order: Option<Vec<usize>> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rotate" => {
                if let Some(spec) = args.get(i + 1) {
                    let (page_spec, degree_spec) = spec.split_once(':').unwrap_or_else(|| {
                        statusln!("--rotate requires PAGES:DEG");
                        process::exit(1);
                    });
                    let pages = parse_page_list(page_spec).unwrap_or_else(|error| {
                        statusln!("invalid page list: {error}");
                        process::exit(1);
                    });
                    let deg: i32 = degree_spec.parse().unwrap_or_else(|_| {
                        statusln!("invalid rotation: {degree_spec}");
                        process::exit(1);
                    });
                    rotates.push((pages, deg));
                    i += 2;
                } else {
                    statusln!("--rotate requires PAGES:DEG");
                    process::exit(1);
                }
            }
            "--delete" => {
                if let Some(list) = args.get(i + 1) {
                    deletes.extend(parse_page_list(list).unwrap_or_else(|error| {
                        statusln!("invalid page list: {error}");
                        process::exit(1);
                    }));
                    i += 2;
                } else {
                    statusln!("--delete requires a page list");
                    process::exit(1);
                }
            }
            "--order" => {
                if let Some(list) = args.get(i + 1) {
                    order = Some(parse_page_list(list).unwrap_or_else(|error| {
                        statusln!("invalid page list: {error}");
                        process::exit(1);
                    }));
                    i += 2;
                } else {
                    statusln!("--order requires a page list");
                    process::exit(1);
                }
            }
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(input_path) = input else {
        statusln!(
            "Usage: zpdf pages <file.pdf> [--rotate PAGES:DEG] [--delete LIST] [--order LIST] [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    };
    let Some(out_path) = output else {
        statusln!("-o <out.pdf> required");
        process::exit(1);
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }
    if order.is_some() && !deletes.is_empty() {
        statusln!("--order and --delete are mutually exclusive in this version");
        process::exit(1);
    }

    let mut writer = build_writer(&input_path, password.as_deref())?;
    warn_signatures(writer.document());
    for (pages, deg) in &rotates {
        for &idx in pages {
            writer.rotate_page(idx, *deg)?;
        }
    }
    if let Some(ord) = order {
        writer.reorder_pages(&ord)?;
    } else if !deletes.is_empty() {
        writer.delete_pages(&deletes)?;
    }
    write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
    statusln!("Page ops applied → {}", out_path);
    Ok(())
}

fn cmd_set_meta(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut update = zpdf_writer::InfoUpdate::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--title" => {
                update.title = args.get(i + 1).map(|s| Some(s.clone()));
                i += 2;
            }
            "--author" => {
                update.author = args.get(i + 1).map(|s| Some(s.clone()));
                i += 2;
            }
            "--subject" => {
                update.subject = args.get(i + 1).map(|s| Some(s.clone()));
                i += 2;
            }
            "--keywords" => {
                update.keywords = args.get(i + 1).map(|s| Some(s.clone()));
                i += 2;
            }
            "--creator" => {
                update.creator = args.get(i + 1).map(|s| Some(s.clone()));
                i += 2;
            }
            "--producer" => {
                update.producer = args.get(i + 1).map(|s| Some(s.clone()));
                i += 2;
            }
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(input_path) = input else {
        statusln!(
            "Usage: zpdf set-meta <file.pdf> [--title S] [--author S] ... [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    };
    let Some(out_path) = output else {
        statusln!("-o <out.pdf> required");
        process::exit(1);
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }
    if update.is_empty() {
        statusln!("No metadata fields specified");
        process::exit(1);
    }

    let mut writer = build_writer(&input_path, password.as_deref())?;
    warn_signatures(writer.document());
    writer.set_info(&update)?;
    write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
    statusln!("Metadata updated → {}", out_path);
    Ok(())
}

/// Redact one or more regions of a page: remove intersecting text/image/path
/// content from the content stream, drop overlapping annotations, and draw an
/// opaque box (unless --no-fill).
fn cmd_redact(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut page_num: usize = 1;
    let mut rects: Vec<zpdf::Rect> = Vec::new();
    let mut fill: Option<(f64, f64, f64)> = Some((0.0, 0.0, 0.0));

    let parse_nums = |s: &str, n: usize, what: &str| -> Vec<f64> {
        let vals: Vec<f64> = s
            .split(',')
            .map(|p| p.trim().parse::<f64>())
            .collect::<Result<_, _>>()
            .unwrap_or_else(|_| {
                statusln!("{what} requires {n} finite comma-separated numbers");
                process::exit(2);
            });
        if vals.len() != n || vals.iter().any(|value| !value.is_finite()) {
            statusln!("{what} requires {n} comma-separated numbers");
            process::exit(1);
        }
        vals
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = Some(
                    args.get(i + 1)
                        .filter(|value| !value.starts_with('-'))
                        .unwrap_or_else(|| {
                            statusln!("-o requires an output path");
                            process::exit(2);
                        })
                        .clone(),
                );
                i += 2;
            }
            "-p" => {
                page_num = args
                    .get(i + 1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&page| page > 0)
                    .unwrap_or_else(|| {
                        statusln!("-p requires a positive page number");
                        process::exit(2);
                    });
                i += 2;
            }
            "--rect" => {
                let v = parse_nums(
                    args.get(i + 1).map(String::as_str).unwrap_or(""),
                    4,
                    "--rect",
                );
                rects.push(zpdf::Rect::new(v[0], v[1], v[2], v[3]));
                i += 2;
            }
            "--fill" => {
                let v = parse_nums(
                    args.get(i + 1).map(String::as_str).unwrap_or(""),
                    3,
                    "--fill",
                );
                fill = Some((v[0], v[1], v[2]));
                i += 2;
            }
            "--no-fill" => {
                fill = None;
                i += 1;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                } else {
                    statusln!("unexpected argument: {other}");
                    process::exit(2);
                }
                i += 1;
            }
            other => {
                statusln!("unknown redact option: {other}");
                process::exit(2);
            }
        }
    }

    let (Some(input_path), Some(out_path)) = (input, output) else {
        statusln!(
            "Usage: zpdf redact <file.pdf> -p <page> --rect X0,Y0,X1,Y1 [--rect ...]\n       \
             [--fill R,G,B | --no-fill] [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    };
    if rects.is_empty() {
        statusln!("At least one --rect X0,Y0,X1,Y1 is required");
        process::exit(1);
    }
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }

    let bytes = fs::read(&input_path).map_err(zpdf::Error::Io)?;
    // A document with an empty user password opens without --password, so
    // ask the file rather than the flag.
    if zpdf::PdfFile::parse(bytes.clone()).is_ok_and(|f| f.is_encrypted()) {
        statusln!(
            "Note: the redacted output is a full rewrite and is NOT encrypted; \
             re-encrypt it with `zpdf optimize --encrypt` if needed."
        );
    }
    let out_bytes = zpdf_writer::redact_pdf(
        bytes,
        password.as_deref().unwrap_or("").as_bytes(),
        page_num - 1,
        &rects,
        &zpdf_writer::RedactOptions { fill },
    )?;
    output::write_atomic_bytes(Path::new(&out_path), &out_bytes).map_err(zpdf::Error::Io)?;
    statusln!(
        "{} region(s) redacted on page {page_num} → {out_path}",
        rects.len()
    );
    Ok(())
}

/// Validate a document against a PDF/A profile (best-effort rule engine).
fn cmd_validate(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input: Option<&str> = None;
    enum Profile {
        Pdfa(zpdf::pdfa::Profile),
        Pdfua(zpdf::pdfua::Profile),
        Pdfx(zpdf::pdfx::Profile),
    }
    let mut profile = Profile::Pdfa(zpdf::pdfa::Profile::A2b);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                profile = match args.get(i + 1).map(String::as_str) {
                    Some("pdfa-1b") | Some("a-1b") | Some("1b") => {
                        Profile::Pdfa(zpdf::pdfa::Profile::A1b)
                    }
                    Some("pdfa-2b") | Some("a-2b") | Some("2b") => {
                        Profile::Pdfa(zpdf::pdfa::Profile::A2b)
                    }
                    Some("pdfa-3b") | Some("a-3b") | Some("3b") => {
                        Profile::Pdfa(zpdf::pdfa::Profile::A3b)
                    }
                    Some("pdfua-1") | Some("ua-1") => Profile::Pdfua(zpdf::pdfua::Profile::Ua1),
                    Some("pdfua-2") | Some("ua-2") => Profile::Pdfua(zpdf::pdfua::Profile::Ua2),
                    Some("pdfx-1a") | Some("x-1a") => Profile::Pdfx(zpdf::pdfx::Profile::X1a),
                    Some("pdfx-3") | Some("x-3") => Profile::Pdfx(zpdf::pdfx::Profile::X3),
                    Some("pdfx-4") | Some("x-4") => Profile::Pdfx(zpdf::pdfx::Profile::X4),
                    Some("pdfx-6") | Some("x-6") => Profile::Pdfx(zpdf::pdfx::Profile::X6),
                    other => {
                        statusln!(
                            "Unknown profile {:?} (use pdfa-1b, pdfa-2b, pdfa-3b, pdfua-1, pdfua-2, \
                             pdfx-1a, pdfx-3, pdfx-4, or pdfx-6)",
                            other.unwrap_or("")
                        );
                        process::exit(1);
                    }
                };
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    let Some(input) = input else {
        statusln!(
            "Usage: zpdf validate <file.pdf> [--profile pdfa-1b|pdfa-2b|pdfa-3b|pdfua-1|pdfua-2|pdfx-1a|pdfx-3|pdfx-4|pdfx-6] [--password <pw>]"
        );
        process::exit(1);
    };

    let doc = open_document(input, password.as_deref())?;
    match profile {
        Profile::Pdfa(p) => {
            let report = zpdf::pdfa::validate(doc.file(), p);
            outln!(out, "Profile: {}", report.profile.as_str())?;
            match &report.claimed {
                Some((part, conf)) => outln!(out, "Claimed: PDF/A-{part}{}", conf.to_lowercase())?,
                None => outln!(out, "Claimed: (no PDF/A identification in XMP)")?,
            }
            if report.conforms() {
                outln!(out, "Result: PASS — no violations found")?;
            } else {
                outln!(
                    out,
                    "Result: FAIL — {} violation(s)",
                    report.violations.len()
                )?;
                for v in &report.violations {
                    outln!(out, "  [{}] {}", v.rule, v.message)?;
                }
                out.flush().map_err(zpdf::Error::Io)?;
                process::exit(3);
            }
        }
        Profile::Pdfua(p) => {
            let report = zpdf::pdfua::validate(doc.file(), p);
            outln!(out, "Profile: {}", report.profile.as_str())?;
            if report.conforms() {
                outln!(out, "Result: PASS — no violations found")?;
            } else {
                outln!(
                    out,
                    "Result: FAIL — {} violation(s)",
                    report.violations.len()
                )?;
                for v in &report.violations {
                    outln!(out, "  [{}] {}", v.rule, v.message)?;
                }
                out.flush().map_err(zpdf::Error::Io)?;
                process::exit(3);
            }
        }
        Profile::Pdfx(p) => {
            let report = zpdf::pdfx::validate(doc.file(), p);
            outln!(out, "Profile: {}", report.profile.as_str())?;
            match &report.claimed {
                Some(version) => outln!(out, "Claimed: PDF/X ({version})")?,
                None => outln!(out, "Claimed: (no PDF/X identification in XMP)")?,
            }
            if report.conforms() {
                outln!(out, "Result: PASS — no violations found")?;
            } else {
                outln!(
                    out,
                    "Result: FAIL — {} violation(s)",
                    report.violations.len()
                )?;
                for v in &report.violations {
                    outln!(out, "  [{}] {}", v.rule, v.message)?;
                }
                out.flush().map_err(zpdf::Error::Io)?;
                process::exit(3);
            }
        }
    }
    Ok(())
}

fn cmd_stamp(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let (args, font_provider) = extract_font_files(&args)?;
    let mut input = None;
    let mut output = None;
    let mut page: Option<usize> = None;
    let mut items: Vec<zpdf::StampItem> = Vec::new();
    let mut current_text: Option<(String, f64, f64)> = None;
    let mut current_font = "Helvetica".to_string();
    let mut current_size = 12.0;
    let mut current_color = (0.0, 0.0, 0.0);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                if let Some(val) = args
                    .get(i + 1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .and_then(|value| value.checked_sub(1))
                {
                    page = Some(val); // 1-based → 0-based
                    i += 2;
                } else {
                    statusln!("-p requires a page number");
                    process::exit(1);
                }
            }
            "--text" => {
                if let Some(current) = current_text.take() {
                    items.push(zpdf::StampItem::Text {
                        text: current.0,
                        x: current.1,
                        y: current.2,
                        font: current_font.clone(),
                        size: current_size,
                        color: current_color,
                    });
                }
                if let Some(val) = args.get(i + 1) {
                    current_text = Some((val.clone(), 0.0, 0.0));
                    i += 2;
                } else {
                    statusln!("--text requires a string");
                    process::exit(1);
                }
            }
            "--at" if current_text.is_some() => {
                if let Some(val) = args.get(i + 1) {
                    let parts: Vec<&str> = val.split(',').collect();
                    if parts.len() == 2 {
                        let x = parts[0].parse().unwrap_or(0.0);
                        let y = parts[1].parse().unwrap_or(0.0);
                        if let Some(ref mut t) = current_text {
                            t.1 = x;
                            t.2 = y;
                        }
                    }
                    i += 2;
                } else {
                    statusln!("--at requires X,Y");
                    process::exit(1);
                }
            }
            "--font" => {
                if let Some(val) = args.get(i + 1) {
                    current_font = val.clone();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--size" => {
                if let Some(val) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                    current_size = val;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--color" => {
                if let Some(val) = args.get(i + 1) {
                    let parts: Vec<&str> = val.split(',').collect();
                    if parts.len() == 3 {
                        current_color = (
                            parts[0].parse().unwrap_or(0.0),
                            parts[1].parse().unwrap_or(0.0),
                            parts[2].parse().unwrap_or(0.0),
                        );
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    if let Some(current) = current_text {
        items.push(zpdf::StampItem::Text {
            text: current.0,
            x: current.1,
            y: current.2,
            font: current_font,
            size: current_size,
            color: current_color,
        });
    }

    let Some(input_path) = input else {
        statusln!(
            "Usage: zpdf stamp <file.pdf> -p N --text STR --at X,Y [--font F] [--size N] [--color R,G,B] [--font-file font.ttf] [--password <pw>] -o <out.pdf>"
        );
        process::exit(1);
    };
    let Some(out_path) = output else {
        statusln!("-o <out.pdf> required");
        process::exit(1);
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }
    let Some(page_idx) = page else {
        statusln!("-p <page> required");
        process::exit(1);
    };

    let mut writer = build_writer(&input_path, password.as_deref())?;
    if let Some(provider) = font_provider {
        writer.set_font_provider(provider);
    }
    warn_signatures(writer.document());
    writer.stamp_page(page_idx, &items)?;
    write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
    statusln!(
        "Stamped {} items on page {} → {}",
        items.len(),
        page_idx + 1,
        out_path
    );
    Ok(())
}

/// Add a coarse-grained tag structure to an untagged PDF: one `/Part` structure
/// element per page (wrapping the page's content as MCID 0), with a
/// `/StructTreeRoot` + `/ParentTree` + `/MarkInfo /Marked true`, and the
/// page's extracted text as the element `/Alt`. No-op when already tagged.
/// The tags are page-level only — this does not infer paragraph/heading/table
/// semantics from existing layout.
fn cmd_tag(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    let mut input = None;
    let mut output = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            other if !other.starts_with('-') => {
                if input.is_none() {
                    input = Some(other.to_string());
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    let Some(input_path) = input else {
        statusln!("Usage: zpdf tag <file.pdf> -o <out.pdf>");
        process::exit(1);
    };
    let Some(out_path) = output else {
        statusln!("-o <out.pdf> required");
        process::exit(1);
    };
    if output::paths_refer_to_same_file(Path::new(&input_path), Path::new(&out_path)) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }

    let data = fs::read(&input_path).map_err(zpdf::Error::Io)?;
    // Honour --password via the incremental writer's encrypted-document path.
    let pw: &[u8] = password.as_deref().map(|s| s.as_bytes()).unwrap_or(b"");
    let mut writer = zpdf_writer::IncrementalWriter::new_with_password(data, pw)?;
    if writer.document().is_tagged() {
        statusln!("Document is already tagged; nothing to do.");
        // Still copy through so the caller gets a valid output file.
        write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
        return Ok(());
    }
    warn_signatures(writer.document());
    writer.tag_pdf()?;
    write_output(&writer, &[Path::new(&input_path)], Path::new(&out_path))?;
    statusln!("Tagged PDF (coarse, per-page /Part) → {}", out_path);
    Ok(())
}

/// Parse "1,3-5,8" into 0-based indices [0,2,3,4,7]. "all" is not supported.
pub(crate) fn parse_page_list(s: &str) -> std::result::Result<Vec<usize>, String> {
    const MAX_SELECTED_PAGES: usize = 1_000_000;
    let mut result = Vec::new();
    for raw_part in s.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            return Err("empty page number".to_string());
        }
        if let Some((start, end)) = part.split_once('-') {
            let start = start
                .parse::<usize>()
                .map_err(|_| format!("invalid page number: {start}"))?;
            let end = end
                .parse::<usize>()
                .map_err(|_| format!("invalid page number: {end}"))?;
            if start == 0 || end == 0 {
                return Err("page numbers are 1-based".to_string());
            }
            if end < start {
                return Err(format!("reversed page range: {part}"));
            }
            let count = end
                .checked_sub(start)
                .and_then(|span| span.checked_add(1))
                .ok_or_else(|| format!("page range is too large: {part}"))?;
            if count > MAX_SELECTED_PAGES.saturating_sub(result.len()) {
                return Err(format!(
                    "page list exceeds the {MAX_SELECTED_PAGES}-page limit"
                ));
            }
            result.extend((start - 1)..=(end - 1));
        } else {
            let page = part
                .parse::<usize>()
                .map_err(|_| format!("invalid page number: {part}"))?;
            if page == 0 {
                return Err("page numbers are 1-based".to_string());
            }
            if result.len() == MAX_SELECTED_PAGES {
                return Err(format!(
                    "page list exceeds the {MAX_SELECTED_PAGES}-page limit"
                ));
            }
            result.push(page - 1);
        }
    }
    Ok(result)
}

/// Export PDF pages to PowerPoint (.pptx) with editable content.
fn cmd_export_pptx(args: &[String], out: &mut StdoutWriter) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf export-pptx <file.pdf> [-o <output.pptx>] [-p <page>|--pages <list>|--all] [--force] [--password <pw>]");
        process::exit(1);
    }

    let pdf_path = &args[0];
    let mut output: Option<String> = None;
    let mut pages_spec: Option<String> = None;
    let mut all = false;
    let mut force = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            "-p" => {
                pages_spec = args.get(i + 1).map(|s| s.to_string());
                i += 2;
            }
            "--pages" => {
                pages_spec = args.get(i + 1).cloned();
                i += 2;
            }
            "--all" => {
                all = true;
                i += 1;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let is_derived = output.is_none();
    let out_path = output.unwrap_or_else(|| {
        let base = std::path::Path::new(pdf_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        format!("{}.pptx", base)
    });

    let out_ref = Path::new(&out_path);
    if output::paths_refer_to_same_file(Path::new(pdf_path), out_ref) {
        statusln!("Output path must differ from input");
        process::exit(1);
    }
    let allow_overwrite = !is_derived || force;
    if !allow_overwrite {
        output::check_derived_overwrite(out_ref, false).map_err(zpdf::Error::Io)?;
    }

    let doc = open_document(pdf_path, password.as_deref())?;
    let total_pages = doc.page_count();

    // Determine which pages to export
    let page_indices: Vec<usize> = if let Some(spec) = pages_spec {
        parse_page_list(&spec).unwrap_or_else(|error| {
            statusln!("invalid page list: {error}");
            process::exit(1);
        })
    } else if all {
        (0..total_pages).collect()
    } else {
        vec![0] // Default: first page
    };

    let Some(&first_index) = page_indices.first() else {
        statusln!("no pages to export to PowerPoint");
        process::exit(1);
    };

    // Validate page indices
    for &idx in &page_indices {
        if idx >= total_pages {
            statusln!(
                "page {} is out of range; document has {total_pages} pages",
                idx + 1
            );
            process::exit(1);
        }
    }

    out.write_line_ignore_broken_pipe(format_args!(
        "Exporting {} page(s) to PowerPoint...",
        page_indices.len()
    ))
    .map_err(zpdf::Error::Io)?;

    // Process each page
    let mut icc_cache = zpdf::IccCache::new();
    let mut pptx_slides = Vec::new();

    // Determine slide size from first page
    let first_page = doc.page(first_index)?;
    let page_box = first_page.effective_box_points();
    let (width_pt, height_pt) = if first_page.rotate.rem_euclid(180) == 90 {
        (page_box.height(), page_box.width())
    } else {
        (page_box.width(), page_box.height())
    };
    let width_emu = ((width_pt / 72.0) * 914400.0) as i64;
    let height_emu = ((height_pt / 72.0) * 914400.0) as i64;

    for &page_index in &page_indices {
        let zpdf::InterpretedPage {
            stats: interpretation_stats,
            display_list,
            fonts: font_cache,
            images: image_cache,
            ..
        } = zpdf::interpret_page_with_cache(
            &doc,
            page_index,
            zpdf::PageInterpretOptions::default(),
            &mut icc_cache,
        )?;
        interpretation_stats.diagnostics.ensure_complete()?;

        // Convert display list to PowerPoint slide
        let options = zpdf_pptx_export::ConversionOptions::default();
        let slide = zpdf_pptx_export::display_list_to_slide(
            &display_list,
            page_index,
            &font_cache,
            &image_cache,
            &options,
        )?;

        out.write_line_ignore_broken_pipe(format_args!(
            "  Converted page {} ({} elements)",
            page_index + 1,
            slide.elements.len()
        ))
        .map_err(zpdf::Error::Io)?;
        pptx_slides.push(slide);
    }

    // Create PowerPoint presentation
    let presentation = zpdf_pptx_export::PptxPresentation {
        slides: pptx_slides,
        width_emu,
        height_emu,
    };

    // Write to file atomically
    let writer = zpdf_pptx_export::PptxWriter::new(presentation);
    let pptx_bytes = writer.write_to_bytes()?;
    output::write_atomic_bytes_checked(out_ref, &pptx_bytes, allow_overwrite)
        .map_err(zpdf::Error::Io)?;

    out.write_line_ignore_broken_pipe(format_args!(
        "Exported {} page(s) → {}",
        page_indices.len(),
        out_path
    ))
    .map_err(zpdf::Error::Io)?;
    out.write_line_ignore_broken_pipe(format_args!(
        "Note: Complex paths, patterns, and advanced PDF features may not be fully preserved."
    ))
    .map_err(zpdf::Error::Io)?;
    Ok(())
}

fn cmd_export_svg(args: &[String]) -> zpdf::Result<()> {
    let (args, password) = extract_password(args);
    if args.is_empty() {
        statusln!("Usage: zpdf export-svg <file.pdf> [-o <output.svg>] [-p <page>|--pages <list>|--all] [--no-background] [--force] [--password <pw>]");
        statusln!("  Exports each selected page as a standalone SVG. With multiple pages,");
        statusln!("  output files are numbered <name>-p<N>.svg.");
        process::exit(1);
    }

    let pdf_path = &args[0];
    let mut output: Option<String> = None;
    let mut pages_spec: Option<String> = None;
    let mut all = false;
    let mut background = true;
    let mut force = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = args.get(i + 1).cloned();
                i += 2;
            }
            "-p" | "--pages" => {
                pages_spec = args.get(i + 1).cloned();
                i += 2;
            }
            "--all" => {
                all = true;
                i += 1;
            }
            "--no-background" => {
                background = false;
                i += 1;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            other => {
                statusln!("Unknown flag: {other}");
                process::exit(1);
            }
        }
    }

    let doc = open_document(pdf_path, password.as_deref())?;
    let total_pages = doc.page_count();

    let page_indices: Vec<usize> = if let Some(spec) = pages_spec {
        parse_page_list(&spec).unwrap_or_else(|error| {
            statusln!("invalid page list: {error}");
            process::exit(1);
        })
    } else if all {
        (0..total_pages).collect()
    } else {
        vec![0]
    };
    for &idx in &page_indices {
        if idx >= total_pages {
            statusln!(
                "page {} is out of range; document has {total_pages} pages",
                idx + 1
            );
            process::exit(1);
        }
    }

    // Single page → one file (default `<stem>.svg`); multiple pages → numbered
    // `<base>-p<N>.svg`, where `<base>` is `-o` minus its `.svg` extension.
    let stem = Path::new(pdf_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output")
        .to_string();
    let single_is_derived = output.is_none();
    let single_out = output.clone().unwrap_or_else(|| format!("{stem}.svg"));
    let multi_base = output
        .as_deref()
        .map(|o| o.strip_suffix(".svg").unwrap_or(o).to_string())
        .unwrap_or(stem);

    let planned: Vec<(usize, PathBuf, bool)> = page_indices
        .iter()
        .map(|&page_index| {
            if page_indices.len() == 1 {
                (page_index, PathBuf::from(&single_out), single_is_derived)
            } else {
                (
                    page_index,
                    PathBuf::from(format!("{multi_base}-p{}.svg", page_index + 1)),
                    true,
                )
            }
        })
        .collect();

    for (_, out_path, is_derived) in &planned {
        if output::paths_refer_to_same_file(Path::new(pdf_path), out_path) {
            statusln!("Output path must differ from input");
            process::exit(1);
        }
        if *is_derived && !force {
            output::check_derived_overwrite(out_path, false).map_err(zpdf::Error::Io)?;
        }
    }

    let options = zpdf_svg_export::SvgOptions {
        background: background.then(zpdf::display_list::Color::white),
        ..Default::default()
    };

    let mut icc_cache = zpdf::IccCache::new();
    let mut written_this_run: HashSet<PathBuf> = HashSet::new();
    for (page_index, out_path, is_derived) in &planned {
        let zpdf::InterpretedPage {
            stats: interpretation_stats,
            display_list,
            fonts: font_cache,
            images: image_cache,
            ..
        } = zpdf::interpret_page_with_cache(
            &doc,
            *page_index,
            zpdf::PageInterpretOptions::default(),
            &mut icc_cache,
        )?;
        interpretation_stats.diagnostics.ensure_complete()?;

        let svg = zpdf_svg_export::display_list_to_svg(
            &display_list,
            &font_cache,
            &image_cache,
            &options,
        );

        let allow_overwrite = !is_derived || force || written_this_run.contains(out_path);
        output::write_atomic_bytes_checked(out_path, svg.as_bytes(), allow_overwrite)
            .map_err(zpdf::Error::Io)?;
        written_this_run.insert(out_path.clone());
        statusln!(
            "  Page {} → {} ({} bytes)",
            page_index + 1,
            out_path.display(),
            svg.len()
        );
    }

    statusln!("Exported {} page(s) as SVG", page_indices.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        collect_attachments, create_unique, extract_password, parse_page_list, sanitize_filename,
    };
    use std::io::Write;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn password_flag_takes_a_separate_or_inline_value() {
        let (rest, pw) = extract_password(&strings(&["in.pdf", "--password", "s3cret", "-o", "x"]));
        assert_eq!(
            (rest, pw.as_deref()),
            (strings(&["in.pdf", "-o", "x"]), Some("s3cret"))
        );
        // The `=` form carries passwords that start with '-' (and empty ones).
        let (rest, pw) = extract_password(&strings(&["in.pdf", "--password=-dash", "-o", "x"]));
        assert_eq!(
            (rest, pw.as_deref()),
            (strings(&["in.pdf", "-o", "x"]), Some("-dash"))
        );
        let (_, pw) = extract_password(&strings(&["--password="]));
        assert_eq!(pw.as_deref(), Some(""));
        let (rest, pw) = extract_password(&strings(&["a.pdf", "b.pdf"]));
        assert_eq!((rest, pw), (strings(&["a.pdf", "b.pdf"]), None));
    }

    #[test]
    fn page_list_parsing_is_checked_and_bounded() {
        assert_eq!(parse_page_list("1,3-5,8").unwrap(), vec![0, 2, 3, 4, 7]);
        assert!(parse_page_list("0").is_err());
        assert!(parse_page_list("5-3").is_err());
        assert!(parse_page_list("1-1000001").is_err());
        assert!(parse_page_list("x").is_err());
    }

    #[test]
    fn sanitize_strips_traversal_and_absolute_paths() {
        assert_eq!(
            sanitize_filename("../../etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_filename("..\\..\\Windows\\system32\\evil.dll").as_deref(),
            Some("evil.dll")
        );
        assert_eq!(
            sanitize_filename("/abs/path/file.bin").as_deref(),
            Some("file.bin")
        );
        assert_eq!(
            sanitize_filename("C:\\Users\\me\\x.txt").as_deref(),
            Some("x.txt")
        );
        // A name that traverses then names a file still collapses to the base.
        assert_eq!(
            sanitize_filename("a/../../../../root/.bashrc").as_deref(),
            Some(".bashrc")
        );
    }

    #[test]
    fn sanitize_rejects_dot_segments_and_empties() {
        assert_eq!(sanitize_filename(""), None);
        assert_eq!(sanitize_filename("."), None);
        assert_eq!(sanitize_filename(".."), None);
        assert_eq!(sanitize_filename("   "), None);
        assert_eq!(sanitize_filename("foo/"), None); // trailing separator → empty base
        assert_eq!(sanitize_filename("..."), None); // only dots
        assert_eq!(sanitize_filename(". . ."), None); // dots + spaces
    }

    #[test]
    fn sanitize_replaces_dangerous_chars() {
        // Windows alternate-data-stream colon, wildcards, control chars → '_'.
        assert_eq!(
            sanitize_filename("file:stream").as_deref(),
            Some("file_stream")
        );
        assert_eq!(
            sanitize_filename("a<b>c|d?e*f").as_deref(),
            Some("a_b_c_d_e_f")
        );
        assert_eq!(sanitize_filename("tab\tname").as_deref(), Some("tab_name"));
        // No output path separators can survive sanitization.
        let s = sanitize_filename("x/y\\z").unwrap();
        assert!(!s.contains('/') && !s.contains('\\'));
    }

    #[test]
    fn sanitize_guards_windows_reserved_names() {
        assert_eq!(sanitize_filename("NUL").as_deref(), Some("_NUL"));
        assert_eq!(sanitize_filename("con.txt").as_deref(), Some("_con.txt"));
        assert_eq!(sanitize_filename("COM1").as_deref(), Some("_COM1"));
        assert_eq!(sanitize_filename("LPT9.dat").as_deref(), Some("_LPT9.dat"));
        // Not reserved: a longer stem that merely starts with the prefix.
        assert_eq!(
            sanitize_filename("complete.txt").as_deref(),
            Some("complete.txt")
        );
        assert_eq!(sanitize_filename("COM10").as_deref(), Some("COM10"));
    }

    #[test]
    fn sanitize_strips_trailing_dots_and_spaces() {
        // Windows silently drops trailing dots/spaces at create time, so two
        // names differing only there must collapse to one (else they collide on
        // disk while unique_name thinks they differ).
        assert_eq!(sanitize_filename("evil.txt.").as_deref(), Some("evil.txt"));
        assert_eq!(
            sanitize_filename("report.pdf .").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(sanitize_filename("name   ").as_deref(), Some("name"));
        assert_eq!(sanitize_filename("config.").as_deref(), Some("config"));
        // The reserved-name guard still fires after trimming.
        assert_eq!(sanitize_filename("NUL.").as_deref(), Some("_NUL"));
    }

    /// Build a PDF from numbered object bodies (object i+1), with a correct xref
    /// and `/Root` = object 1 — mirrors zpdf-document's test helper.
    fn build(objs: &[&str]) -> Vec<u8> {
        let mut buf = Vec::from(&b"%PDF-1.7\n"[..]);
        let mut offsets = Vec::new();
        for (i, body) in objs.iter().enumerate() {
            offsets.push(buf.len());
            buf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = buf.len();
        buf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in &offsets {
            buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        buf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        buf
    }

    #[test]
    fn collect_attachments_dedups_shared_stream_and_merges_relationship() {
        // A name-tree filespec WITHOUT /AFRelationship and a catalog-/AF filespec
        // WITH one both point at the same /EF stream (obj4): one merged entry.
        let doc = zpdf::PdfDocument::open(build(&[
            "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 5 0 R >> /AF [6 0 R] >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            "<< /Type /EmbeddedFile /Length 1 >>\nstream\nx\nendstream",
            "<< /Names [ (a.bin) 7 0 R ] >>",
            "<< /Type /Filespec /F (a.bin) /AFRelationship /Data /EF << /F 4 0 R >> >>",
            "<< /Type /Filespec /F (a.bin) /EF << /F 4 0 R >> >>",
        ]))
        .expect("open");
        let all = collect_attachments(&doc);
        assert_eq!(all.len(), 1, "shared stream collapses to one entry");
        assert_eq!(all[0].relationship.as_deref(), Some("Data"));
    }

    #[test]
    fn collect_attachments_includes_page_level_af() {
        let doc = zpdf::PdfDocument::open(build(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /AF [4 0 R] >>",
            "<< /Type /Filespec /F (p.bin) /AFRelationship /Supplement /EF << /F 5 0 R >> >>",
            "<< /Type /EmbeddedFile /Length 0 >>\nstream\n\nendstream",
        ]))
        .expect("open");
        let all = collect_attachments(&doc);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "p.bin");
        assert_eq!(all[0].relationship.as_deref(), Some("Supplement"));
    }

    #[test]
    fn create_unique_never_overwrites_existing() {
        let dir = std::env::temp_dir().join(format!("zpdf_cu_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ds = dir.to_str().unwrap();
        std::fs::write(dir.join("a.txt"), b"OLD").unwrap();

        // The pre-existing a.txt is preserved; the new content lands beside it.
        let (p1, mut f1) = create_unique(ds, "a.txt").unwrap();
        f1.write_all(b"new1").unwrap();
        assert_eq!(p1.file_name().unwrap(), "a (1).txt");
        let (p2, mut f2) = create_unique(ds, "a.txt").unwrap();
        f2.write_all(b"new2").unwrap();
        assert_eq!(p2.file_name().unwrap(), "a (2).txt");
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"OLD");

        // Extensionless collisions disambiguate too.
        let (p3, _f3) = create_unique(ds, "data").unwrap();
        assert_eq!(p3.file_name().unwrap(), "data");
        let (p4, _f4) = create_unique(ds, "data").unwrap();
        assert_eq!(p4.file_name().unwrap(), "data (1)");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
